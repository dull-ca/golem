//! The read model a poll returns (ADR 0033 §2): the attempt's per-glyph
//! progress plus its event slice, assembled from two tiers of durability. The
//! per-glyph `state` and `rounds` are folded from the attempt's `wal_step`
//! rows, which survive a restart; `events` and `next_retry_in_ms` come from the
//! in-memory ring (`progress.rs`), which does not. `project` is a pure function
//! of what it is handed — the caller (`Foreman::progress_projection`) reads both
//! tiers and passes them in.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::journal::{
    AttemptPhase, GlyphOp, ReconcileAttempt, Revision, StepFailureClass, WalAction, WalStep,
    WalStepState,
};
use crate::progress::ProgressEvent;
use crate::report::{
    FailClassReport, FailPhase, GlyphAction, GlyphFailure, GlyphLine, GlyphOutcome,
    ReconcileReport, UnitOutcome, UnitReport,
};

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseView {
    Planning,
    Enacting,
    Settling,
    Settled,
    RolledBack,
}

// NOTE: the client vocabulary collapses the storage phases: a committed attempt
// reads as `settled`, and both the in-progress rollback and its terminal state
// read as `rolled_back` (ADR 0033 §2). `Settling` exists in the view but is
// never produced — there is no `AttemptPhase::Settling`; commit goes straight to
// `Committed`.
pub fn phase_view(phase: AttemptPhase) -> PhaseView {
    match phase {
        AttemptPhase::Planning => PhaseView::Planning,
        AttemptPhase::Enacting => PhaseView::Enacting,
        AttemptPhase::RollingBack => PhaseView::RolledBack,
        AttemptPhase::Committed => PhaseView::Settled,
        AttemptPhase::RolledBack => PhaseView::RolledBack,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GlyphState {
    Pending,
    InProgress,
    Applied,
    Unchanged,
    Failed,
    RolledBack,
    Credited,
}

/// The dedup facts a poll layers onto a glyph's WAL-folded state (ADR 0034 §1).
/// They cannot be folded from the WAL: a credited op's bracket is byte-identical
/// to an idempotent re-observation, so `enact_credited` is indistinguishable at
/// rest. The foreman tracks them in memory per attempt and hands them to the
/// projection, exactly as it does the retry countdown.
#[derive(Debug, Clone, Default)]
pub struct CreditFacts {
    /// This op's `(key, cid)` is declared by more than one unit and this unit is
    /// not the source-order first declarer — the row renders as a shared duplicate.
    pub shared: bool,
    /// The first declarer's `unit_path`, so the row can name whose work it shares.
    pub owner: Option<Vec<String>>,
    /// This op's terminal came from `enact_credited` — a shared duplicate settled
    /// by another unit's success, not by real work of its own.
    pub credited: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct GlyphProgress {
    pub glyph_key: String,
    pub action: String,
    pub state: GlyphState,
    pub rounds: u32,
    pub next_retry_in_ms: Option<u64>,
    #[serde(default)]
    pub shared: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnitProgress {
    pub unit_path: Vec<String>,
    pub glyphs: Vec<GlyphProgress>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReconcileProgress {
    pub reconcile_id: u64,
    pub phase: PhaseView,
    pub units: Vec<UnitProgress>,
    pub events: Vec<ProgressEvent>,
    pub cursor: u64,
    pub report: Option<ReconcileReport>,
}

fn action_tag(step: &WalStep) -> &'static str {
    match step.action {
        WalAction::Restart => "restart",
        WalAction::Reload => "reload",
        WalAction::Converge => "start",
        WalAction::Apply | WalAction::Reverse | WalAction::Rollback => match step.op {
            GlyphOp::Install { .. } => "install",
            GlyphOp::Replace { .. } => "replace",
            GlyphOp::Remove { .. } => "remove",
            GlyphOp::Noop { .. } => "noop",
        },
    }
}

fn fold_state(rows: &[&WalStep]) -> (GlyphState, u32) {
    let mut rounds = 0u32;
    let mut last_terminal: Option<WalStepState> = None;
    let mut saw_intended_without_terminal = false;
    let mut i = 0;
    while i < rows.len() {
        match rows[i].state {
            WalStepState::Intended => {
                let mut j = i + 1;
                let mut terminal = None;
                while j < rows.len() {
                    match rows[j].state {
                        WalStepState::Done | WalStepState::Failed | WalStepState::Reversed => {
                            terminal = Some(rows[j].state);
                            break;
                        }
                        _ => j += 1,
                    }
                }
                match terminal {
                    Some(WalStepState::Failed) => {
                        rounds += 1;
                        last_terminal = Some(WalStepState::Failed);
                        i = j + 1;
                    }
                    Some(t) => {
                        last_terminal = Some(t);
                        i = j + 1;
                    }
                    None => {
                        saw_intended_without_terminal = true;
                        i += 1;
                    }
                }
            }
            WalStepState::Reversed => {
                last_terminal = Some(WalStepState::Reversed);
                i += 1;
            }
            _ => i += 1,
        }
    }
    let state = if saw_intended_without_terminal {
        GlyphState::InProgress
    } else {
        match last_terminal {
            Some(WalStepState::Done) => GlyphState::Applied,
            Some(WalStepState::Failed) => GlyphState::Failed,
            Some(WalStepState::Reversed) => GlyphState::RolledBack,
            _ => GlyphState::Pending,
        }
    };
    (
        state,
        rounds.max(if matches!(state, GlyphState::Failed) {
            1
        } else {
            0
        }),
    )
}

/// One unit's rows grouped for folding: its `unit_path` and, per glyph key in
/// first-appearance order, that glyph's `wal_step` rows in seq order.
type GroupedUnit<'a> = (Vec<String>, Vec<(String, Vec<&'a WalStep>)>);

/// Group one attempt's `wal_step` rows into ordered units, each an
/// ordered list of `(glyph_key, its rows in seq order)`. First-appearance order
/// is preserved for both units and keys so the projection and the rebuilt report
/// present glyphs in enact order. Shared by [`project`] and [`rebuild_report`] so
/// the live view and the reattach-rebuilt report fold the same rows the same way.
///
/// Restart and reload rows are no longer skipped: the coalesced end-of-apply set
/// is visible as its own synthetic `<reloads>` group, so the live apply tree and
/// `golemctl plan` end on the same line (ADR 0036). Those rows carry a
/// `GlyphOp::Noop` over a synthetic `SystemdService` glyph, so their verb comes
/// from the row's [`WalAction`] rather than its op ([`action_tag`],
/// [`glyph_action`]) — a fired reload reads `reload`/`applied`, never
/// `noop`/`unchanged`.
fn group_units<'a>(attempt: &ReconcileAttempt, steps: &'a [WalStep]) -> Vec<GroupedUnit<'a>> {
    let mut order: Vec<Vec<String>> = Vec::new();
    let mut by_unit: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
    let mut rows_by_key: BTreeMap<(Vec<String>, String), Vec<&WalStep>> = BTreeMap::new();
    for step in steps
        .iter()
        .filter(|s| s.reconcile_id == attempt.reconcile_id && s.action != WalAction::Rollback)
    {
        let unit = step.unit_path.clone();
        if !order.contains(&unit) {
            order.push(unit.clone());
        }
        let presented_key = presented_key(step);
        let keys = by_unit.entry(unit.clone()).or_default();
        if !keys.contains(&presented_key) {
            keys.push(presented_key.clone());
        }
        rows_by_key
            .entry((unit, presented_key))
            .or_default()
            .push(step);
    }
    order
        .into_iter()
        .map(|unit| {
            let glyphs = by_unit[&unit]
                .iter()
                .map(|key| {
                    let rows = rows_by_key[&(unit.clone(), key.clone())].clone();
                    (key.clone(), rows)
                })
                .collect();
            (unit, glyphs)
        })
        .collect()
}

fn presented_key(step: &WalStep) -> String {
    match step.action {
        WalAction::Converge => step.op.key(),
        _ => step.glyph_key.clone(),
    }
}

pub fn project(
    attempt: &ReconcileAttempt,
    steps: &[WalStep],
    events: Vec<ProgressEvent>,
    report: Option<ReconcileReport>,
    retries: &BTreeMap<String, u64>,
    credit: &BTreeMap<(Vec<String>, String), CreditFacts>,
) -> ReconcileProgress {
    let mut units = Vec::new();
    for (unit, keyed) in group_units(attempt, steps) {
        let mut glyphs = Vec::new();
        for (key, rows) in &keyed {
            let folded = fold_glyph(rows);
            let (state, rounds) = (folded.state, folded.rounds);
            let action = folded
                .action_row
                .map(|s| action_tag(s).to_string())
                .unwrap_or_else(|| "install".into());
            let state = if action == "noop" && matches!(state, GlyphState::Applied) {
                GlyphState::Unchanged
            } else {
                state
            };
            let facts = credit.get(&(unit.clone(), key.clone())).cloned();
            // A credited terminal is byte-identical to an idempotent re-observe in
            // the WAL, so the fold reads `Applied`; the in-memory credit fact is
            // what distinguishes it, promoting the settled state to `Credited`.
            let state = match &facts {
                Some(f) if f.credited && matches!(state, GlyphState::Applied) => {
                    GlyphState::Credited
                }
                _ => state,
            };
            glyphs.push(GlyphProgress {
                glyph_key: key.clone(),
                action,
                state,
                rounds,
                next_retry_in_ms: retries.get(key).copied(),
                shared: facts.as_ref().map(|f| f.shared).unwrap_or(false),
                owner: facts.and_then(|f| f.owner),
            });
        }
        units.push(UnitProgress {
            unit_path: unit.clone(),
            glyphs,
        });
    }
    let cursor = events.iter().map(|e| e.seq).max().unwrap_or(0);
    ReconcileProgress {
        reconcile_id: attempt.reconcile_id,
        phase: phase_view(attempt.phase),
        units,
        events,
        cursor,
        report,
    }
}

/// Reconstruct a settled attempt's [`ReconcileReport`] from durable state alone —
/// its `wal_step` rows folded per glyph, plus the `revision` the caller resolved
/// (`wal::revision_for_attempt`). This is the reattach path (ADR 0033 §2): after a
/// daemon restart the in-memory report cache is empty, but a poll of an
/// already-settled id must still carry a report, so it is rebuilt here rather than
/// omitted. What the WAL cannot reproduce is degraded honestly, not dropped: a
/// failure's `message` is empty, its `details` forensics are `None`, and its
/// `attempts` is the WAL-derived round count (the exact fatal-vs-exhausted class
/// and the reconciler's reason string lived only in the lost in-memory round
/// state). The per-glyph outcomes, unit paths, and the revision are exact.
pub fn rebuild_report(
    attempt: &ReconcileAttempt,
    steps: &[WalStep],
    revision: Revision,
) -> ReconcileReport {
    let mut units = Vec::new();
    for (unit_path, keyed) in group_units(attempt, steps) {
        let rollback_began = steps
            .iter()
            .filter(|row| row.reconcile_id == attempt.reconcile_id && row.unit_path == unit_path)
            .filter(|row| row.action == WalAction::Rollback || row.state == WalStepState::Reversed)
            .map(|row| row.seq)
            .min();
        let mut glyphs = Vec::new();
        let mut failures = Vec::new();
        for (key, rows) in &keyed {
            let folded = fold_glyph(rows);
            let (state, rounds) = (folded.state, folded.rounds);
            let action = folded
                .action_row
                .map(glyph_action)
                .unwrap_or(GlyphAction::Install);
            let (state, action) =
                if matches!(action, GlyphAction::Noop) && matches!(state, GlyphState::Applied) {
                    (GlyphState::Unchanged, action)
                } else {
                    (state, action)
                };
            let outcome = match state {
                GlyphState::Applied | GlyphState::Pending | GlyphState::InProgress => {
                    GlyphOutcome::Applied
                }
                GlyphState::Unchanged => GlyphOutcome::Unchanged,
                GlyphState::Failed => GlyphOutcome::Failed,
                GlyphState::RolledBack => GlyphOutcome::RolledBack,
                // The reattach fold has no in-memory credit facts, so a credited
                // op reads as `Applied` here; `Credited` never reaches this arm.
                GlyphState::Credited => GlyphOutcome::Credited,
            };
            let failed = match state {
                GlyphState::Failed => Some(RebuiltFailure::from_row(
                    folded.held.or_else(|| last_failed_row(rows)),
                    rounds,
                    rollback_began,
                )),
                _ => None,
            };
            let attempts = match (&failed, outcome) {
                (Some(failed), _) => failed.attempts,
                (None, GlyphOutcome::Unchanged) => 0,
                (None, _) => 1,
            };
            glyphs.push(GlyphLine {
                glyph_key: key.clone(),
                action,
                outcome,
                attempts,
                message: failed.as_ref().and_then(|failed| failed.message.clone()),
            });
            if let Some(failed) = failed {
                failures.push(GlyphFailure {
                    glyph_key: key.clone(),
                    unit_path: unit_path.clone(),
                    phase: failed.phase,
                    class: failed.class,
                    attempts: failed.attempts,
                    message: failed.message.unwrap_or_default(),
                    rolled_back: false,
                    details: None,
                });
            }
        }
        let rolled_back = rollback_began.is_some();
        let outcome = if failures.is_empty() {
            UnitOutcome::Settled
        } else if rolled_back {
            UnitOutcome::RolledBack
        } else {
            UnitOutcome::Partial
        };
        for f in &mut failures {
            f.rolled_back = rolled_back;
        }
        units.push(UnitReport {
            unit_path,
            outcome,
            glyphs,
            failures,
        });
    }
    ReconcileReport::roll_up(revision, units)
}

fn fail_phase(failing: &WalStep, rollback_began: Option<u64>) -> FailPhase {
    let failed_during_rollback = rollback_began.is_some_and(|began| failing.seq > began);
    if failed_during_rollback || matches!(failing.op, GlyphOp::Remove { .. }) {
        FailPhase::Reverse
    } else {
        FailPhase::Enact
    }
}

struct FoldedGlyph<'a> {
    state: GlyphState,
    rounds: u32,
    action_row: Option<&'a WalStep>,
    held: Option<&'a WalStep>,
}

fn fold_glyph<'a>(rows: &[&'a WalStep]) -> FoldedGlyph<'a> {
    let held = rows.iter().rev().copied().find(|row| is_held(row));
    let (state, rounds) = match held {
        Some(_) => (GlyphState::Failed, 1),
        None => fold_state(rows),
    };
    FoldedGlyph {
        state,
        rounds,
        action_row: held.or(rows.last().copied()),
        held,
    }
}

fn is_held(row: &WalStep) -> bool {
    row.failure
        .as_ref()
        .is_some_and(|failure| failure.class == StepFailureClass::Held)
}

fn last_failed_row<'a>(rows: &[&'a WalStep]) -> Option<&'a WalStep> {
    rows.iter()
        .rev()
        .copied()
        .find(|row| row.state == WalStepState::Failed)
}

struct RebuiltFailure {
    phase: FailPhase,
    class: FailClassReport,
    attempts: u32,
    message: Option<String>,
}

impl RebuiltFailure {
    fn from_row(last_failed: Option<&WalStep>, rounds: u32, rollback_began: Option<u64>) -> Self {
        let phase = last_failed.map_or(FailPhase::Enact, |row| fail_phase(row, rollback_began));
        match last_failed.and_then(|row| row.failure.as_ref()) {
            Some(failure) => {
                let (class, attempts) = match failure.class {
                    StepFailureClass::Fatal => (FailClassReport::Fatal, 1),
                    StepFailureClass::Transient => {
                        (FailClassReport::RetriesExhausted, failure.round)
                    }
                    StepFailureClass::Held => (FailClassReport::Retryable, failure.round),
                };
                RebuiltFailure {
                    phase,
                    class,
                    attempts,
                    message: Some(failure.reason.clone()),
                }
            }
            None => RebuiltFailure {
                phase,
                class: FailClassReport::RetriesExhausted,
                attempts: rounds.max(1),
                message: None,
            },
        }
    }
}

fn glyph_action(step: &WalStep) -> GlyphAction {
    match step.action {
        WalAction::Restart => GlyphAction::Restart,
        WalAction::Reload => GlyphAction::Reload,
        WalAction::Converge => GlyphAction::Start,
        WalAction::Apply | WalAction::Reverse | WalAction::Rollback => match step.op {
            GlyphOp::Install { .. } => GlyphAction::Install,
            GlyphOp::Replace { .. } => GlyphAction::Replace,
            GlyphOp::Remove { .. } => GlyphAction::Remove,
            GlyphOp::Noop { .. } => GlyphAction::Noop,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{GlyphOp, ReconcileAttempt, WalAction, WalStep, WalStepState};
    use chrono::Utc;
    use scroll_format::Glyph;
    use std::collections::BTreeMap;

    fn apt_op(name: &str) -> GlyphOp {
        let glyph = Glyph::AptPackage { name: name.into() };
        GlyphOp::Install {
            cid: scroll_format::content_id_of_glyph(&glyph),
            glyph,
        }
    }

    fn step(seq: u64, ord: u64, key: &str, state: WalStepState, unit: &[&str]) -> WalStep {
        WalStep {
            seq,
            reconcile_id: 1,
            step_ord: ord,
            glyph_key: key.into(),
            action: WalAction::Apply,
            state,
            op: apt_op(key.trim_start_matches("apt:")),
            inverse: None,
            changed: None,
            unit_path: unit.iter().map(|s| s.to_string()).collect(),
            failure: None,
            at: Utc::now(),
        }
    }

    fn attempt(phase: AttemptPhase) -> ReconcileAttempt {
        ReconcileAttempt {
            reconcile_id: 1,
            started_at: Utc::now(),
            scroll_content_id: None,
            phase,
            settled_at: None,
        }
    }

    #[test]
    fn a_done_glyph_projects_applied_and_a_bare_intended_is_in_progress() {
        let steps = vec![
            step(1, 0, "apt:nginx", WalStepState::Intended, &["scaly", "a"]),
            step(2, 0, "apt:nginx", WalStepState::Done, &["scaly", "a"]),
            step(3, 1, "apt:pg", WalStepState::Intended, &["scaly", "a"]),
        ];
        let p = project(
            &attempt(AttemptPhase::Enacting),
            &steps,
            vec![],
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        assert!(matches!(p.phase, PhaseView::Enacting));
        assert_eq!(p.units.len(), 1);
        assert_eq!(p.units[0].unit_path, vec!["scaly", "a"]);
        let nginx = p.units[0]
            .glyphs
            .iter()
            .find(|g| g.glyph_key == "apt:nginx")
            .unwrap();
        assert!(matches!(nginx.state, GlyphState::Applied));
        let pg = p.units[0]
            .glyphs
            .iter()
            .find(|g| g.glyph_key == "apt:pg")
            .unwrap();
        assert!(matches!(pg.state, GlyphState::InProgress));
        assert!(p.report.is_none());
    }

    #[test]
    fn committed_phase_serializes_as_settled() {
        let v = serde_json::to_value(phase_view(AttemptPhase::Committed)).unwrap();
        assert_eq!(v, "settled");
    }

    fn reload_step(seq: u64, unit: &str, state: WalStepState) -> WalStep {
        let glyph = Glyph::SystemdService { unit: unit.into() };
        let cid = scroll_format::content_id_of_glyph(&glyph);
        WalStep {
            seq,
            reconcile_id: 1,
            step_ord: 9,
            glyph_key: format!("reload:{unit}"),
            action: WalAction::Reload,
            state,
            op: GlyphOp::Noop { cid, glyph },
            inverse: None,
            changed: Some(false),
            unit_path: vec!["h1".into(), "<reloads>".into()],
            failure: None,
            at: Utc::now(),
        }
    }

    fn revision() -> Revision {
        Revision {
            id: 2,
            created_at: Utc::now(),
            kind: crate::journal::RevisionKind::Reconcile,
            scroll_content_id: None,
            outcomes: vec![],
        }
    }

    #[test]
    fn a_fired_reload_reads_reload_applied_in_both_the_projection_and_the_rebuilt_report() {
        let steps = vec![
            reload_step(1, "nginx.service", WalStepState::Intended),
            reload_step(2, "nginx.service", WalStepState::Done),
        ];
        let settled = attempt(AttemptPhase::Committed);

        let p = project(
            &settled,
            &steps,
            vec![],
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        let row = &p.units[0].glyphs[0];
        assert_eq!(row.action, "reload");
        assert!(
            matches!(row.state, GlyphState::Applied),
            "a reload that ran is not an unchanged noop, {:?}",
            row.state
        );

        let report = rebuild_report(&settled, &steps, revision());
        let line = &report.units[0].glyphs[0];
        assert_eq!(line.action, GlyphAction::Reload);
        assert_eq!(line.outcome, GlyphOutcome::Applied);
    }

    #[test]
    fn a_failed_reload_reads_failed_in_both_the_projection_and_the_rebuilt_report() {
        let steps = vec![
            reload_step(1, "nginx.service", WalStepState::Intended),
            reload_step(2, "nginx.service", WalStepState::Failed),
        ];
        let settled = attempt(AttemptPhase::Committed);

        let p = project(
            &settled,
            &steps,
            vec![],
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        assert!(matches!(p.units[0].glyphs[0].state, GlyphState::Failed));

        let report = rebuild_report(&settled, &steps, revision());
        assert_eq!(report.units[0].glyphs[0].outcome, GlyphOutcome::Failed);
        assert_eq!(report.units[0].outcome, UnitOutcome::Partial);
    }

    #[test]
    fn a_journal_from_before_the_rollback_marker_rebuilds_a_reversed_unit_as_rolled_back() {
        let steps = vec![
            step(1, 0, "apt:nginx", WalStepState::Intended, &["h1"]),
            step(2, 0, "apt:nginx", WalStepState::Done, &["h1"]),
            step(3, 1, "apt:pg", WalStepState::Intended, &["h1"]),
            step(4, 1, "apt:pg", WalStepState::Failed, &["h1"]),
            step(5, 0, "apt:nginx", WalStepState::Reversed, &["h1"]),
        ];

        let report = rebuild_report(&attempt(AttemptPhase::Committed), &steps, revision());

        let unit = &report.units[0];
        assert_eq!(unit.outcome, UnitOutcome::RolledBack);
        assert!(unit.failures[0].rolled_back);
    }

    #[test]
    fn repeated_intended_failed_brackets_count_rounds() {
        let steps = vec![
            step(1, 0, "apt:x", WalStepState::Intended, &["scaly"]),
            step(2, 0, "apt:x", WalStepState::Failed, &["scaly"]),
            step(3, 0, "apt:x", WalStepState::Intended, &["scaly"]),
            step(4, 0, "apt:x", WalStepState::Failed, &["scaly"]),
        ];
        let p = project(
            &attempt(AttemptPhase::Enacting),
            &steps,
            vec![],
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        let g = &p.units[0].glyphs[0];
        assert!(matches!(g.state, GlyphState::Failed));
        assert_eq!(g.rounds, 2);
    }
}
