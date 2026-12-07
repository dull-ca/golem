//! The write path: turn a manifest into host changes, durably and reversibly
//! (ADR 0020). The foreman selects this host's scroll, diffs it against the
//! currently-applied set (`wal::applied_outcomes`, folded from the WAL), and
//! enacts the resulting ops through the [`Reconciler`] port — writing a
//! write-ahead log around every side effect.
//!
//! **The bracketing invariant.** Every side effect is framed by two durable
//! writes: an `Intended` [`WalStep`] row is committed
//! *before* `Reconciler::apply`/`reverse` is called, and a `Done`/`Failed` row
//! *after* it returns (see `Foreman::enact_apply`/`Foreman::enact_reverse`).
//! A crash can therefore land the daemon in "an effect was intended but its
//! outcome was never recorded" — but never in "an effect happened and golem has
//! no trace of it." That gap is what recovery closes; it is why the intent row
//! comes first.
//!
//! **Recovery.** On construction, and again under the write lock before each
//! reconcile, [`Foreman::recover`] settles any interrupted attempt before a new
//! manifest is allowed in (ingest is gated on the latest attempt being settled,
//! so a fresh manifest can never clobber an in-progress reversal). Recovery:
//! `Foreman::redrive_intended` re-drives every `Intended`-without-terminal step
//! idempotently (reconcilers observe host state first, so re-running converges
//! whether or not the interrupted call took effect), then
//! `Foreman::rollback_attempt` reverses the attempt's still-applied steps in
//! reverse order. Both are resumable: a step already `Reversed` is never reversed
//! again, so a rollback continues from wherever the log shows it stopped.
//!
//! Recovery and the reconcile write path share one `write` mutex, so only one
//! attempt is ever in flight and recovery never races an incoming manifest.

use anyhow::Result;
use scroll_format::{
    from_bytes, AddressedScroll, ContentId, Contents, Entry, Glyph, LeafUnit, Policy, Scroll,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use crate::account_ids::{AccountIds, IdAssignment, NoUsersd};
use crate::config::{EnactConfig, OnExhaustConfig, RetryConfig};
use crate::file_diff::{self, FileDiffs, OnHost};
use crate::image_tags::{
    resolve_scroll, resolve_scroll_reusing, NoRegistry, Pick, PlanroomPushes, PushedPick,
    TagLister, TagListings,
};
use crate::journal::{
    AppliedState, AttemptPhase, GlyphOp, Inverse, Outcome, ReconcileAttempt, Revision, StepFailure,
    StepFailureClass, WalAction, WalStep, WalStepState,
};
use crate::observe::Observations;
use crate::plan_report::{
    PlanReport, PlanSummary, PlannedOp, PlannedPick, PredictedReload, Reality, ReloadKind,
    UnresolvedUnit,
};
use crate::planroom::PlanRoom;
pub use crate::poll_clock::POLL_TICK;
use crate::poll_clock::{DueUnits, PollClock};
use crate::progress::{EventKind, EventLevel, ProgressRegistry};
use crate::pushes::{
    units_with_recorded_pushes, vet_push, AppliedScroll, PushRejected, UnusableHookWarnings,
};
use crate::reconcile::plan;
use crate::reconciler::{EnactError, Reconciler};
use crate::report::{
    FailClassReport, FailPhase, GlyphAction, GlyphFailure, GlyphLine, GlyphOutcome, ImagePick,
    ReconcileReport, UnitOutcome, UnitReport,
};
use crate::secrets::Keyring;
use crate::wal::applied_outcomes;
use usersd_wire::DeclarationResult;

/// The retryability of one failed enact call, tracked in memory across a unit's
/// retry rounds. The WAL records the `Failed` bracket (crash-recovery truth) but
/// not the class — the class is a live-loop concern, so the round loop keeps it
/// alongside each op's ordinal (ADR 0029 §1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum RetryClass {
    Fatal,
    Retryable,
}

/// The classified result of one bracketed reconciler call: `Ok` on success,
/// `Failed` carrying why it failed and its retryability. A reconciler failure is
/// never a `Result::Err` — it lives here and in the WAL `Failed` row — so a
/// failing op no longer aborts the loop (only genuine planroom I/O bails).
#[derive(Debug, Clone)]
pub(crate) enum StepClass {
    Ok,
    /// A shared duplicate settled by [`Foreman::enact_credited`] — another unit's
    /// success put its `(key, cid)` on the host, so this op did no real work. A
    /// distinct terminal class so the report and projection can render it as
    /// satisfied-by-sharing (`≡`) rather than real work (`✓`) (ADR 0034 §1).
    Credited,
    Started,
    Failed(RetryClass, String),
}

/// The terminal classification of a still-failing op after the round loop ends:
/// `Fatal` never retried, `RetriesExhausted` a retryable that hit a limit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FailClass {
    Fatal,
    RetriesExhausted,
}

/// Which side of the bracket failed — an `apply` or a `reverse`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Phase {
    Enact,
    Reverse,
}

/// One glyph that a leaf unit could not settle, collected after best-effort and
/// retries drained. Mapped into a wire [`GlyphFailure`] by `unit_report_from`.
#[derive(Debug, Clone)]
pub(crate) struct UnitFailure {
    pub glyph_key: String,
    pub unit_path: Vec<String>,
    pub phase: Phase,
    pub class: FailClass,
    pub attempts: u32,
    pub message: String,
    pub rolled_back: bool,
    pub details: Option<String>,
}

struct DeclarationClaims {
    results: std::collections::BTreeMap<String, DeclarationResult>,
    written: Mutex<std::collections::BTreeMap<String, Inverse>>,
}

impl DeclarationClaims {
    fn result_of<'o>(&self, op: &'o GlyphOp) -> Option<(&'o str, &DeclarationResult)> {
        let (GlyphOp::Install { glyph, .. } | GlyphOp::Replace { glyph, .. }) = op else {
            return None;
        };
        self.result_for(glyph)
    }

    fn unchanged_failure_of(&self, op: &GlyphOp) -> Option<&str> {
        let GlyphOp::Noop { glyph, .. } = op else {
            return None;
        };
        match self.result_for(glyph) {
            Some((_, DeclarationResult::Failed { reason })) => Some(reason),
            _ => None,
        }
    }

    fn result_for<'g>(&self, glyph: &'g Glyph) -> Option<(&'g str, &DeclarationResult)> {
        let Glyph::Filesystem {
            path,
            entry: Entry::File { .. },
        } = glyph
        else {
            return None;
        };
        self.results.get(path).map(|result| (path.as_str(), result))
    }

    fn claim(&self, path: &str) -> Option<Inverse> {
        self.written.lock().unwrap().remove(path)
    }
}

/// A leaf unit's fate: the failures it could not settle, whether its
/// `on_exhaust = rollback` undid this attempt's applied glyphs, and the rolled-up
/// unit outcome.
pub(crate) struct UnitResult {
    pub unit_path: Vec<String>,
    pub glyphs: Vec<GlyphLine>,
    pub failures: Vec<UnitFailure>,
    pub outcome: UnitOutcome,
}

fn step_failure(e: &EnactError, round: u32) -> StepFailure {
    StepFailure {
        class: match e {
            EnactError::Fatal(_) => StepFailureClass::Fatal,
            EnactError::Retryable(_) => StepFailureClass::Transient,
        },
        round,
        reason: e.reason().to_string(),
    }
}

fn restored_restart_failure_message(unit: &str, reason: &str) -> String {
    format!("could not restart {unit} onto the restored config: {reason}")
}

fn classify(e: EnactError) -> StepClass {
    match e {
        EnactError::Fatal(m) => StepClass::Failed(RetryClass::Fatal, m),
        EnactError::Retryable(m) => StepClass::Failed(RetryClass::Retryable, m),
    }
}

/// The per-round delay before re-driving a unit's still-failing ops:
/// `min(max_delay_ms, base_delay_ms × backoff_multiplier^(round-1))`, then
/// perturbed by ± `jitter_fraction` (uniform, via `fastrand`) to de-synchronize
/// retries across a fleet (ADR 0029 §3).
pub(crate) fn round_delay(retry: &RetryConfig, round: u32) -> Duration {
    let exp = retry.backoff_multiplier.powi((round - 1) as i32);
    let raw = (retry.base_delay_ms as f64 * exp).min(retry.max_delay_ms as f64);
    let jitter = if retry.jitter_fraction > 0.0 {
        let span = raw * retry.jitter_fraction;
        raw + (fastrand::f64() * 2.0 - 1.0) * span
    } else {
        raw
    };
    Duration::from_millis(jitter.max(0.0) as u64)
}

pub struct Foreman {
    host: String,
    planroom: Box<dyn PlanRoom>,
    reconciler: Box<dyn Reconciler>,
    /// Fleet default (from `golemd.toml`); the per-scroll `policy` cascade
    /// overrides it per unit via `resolve_retry`.
    retry: RetryConfig,
    /// Host-wide enact width (from `golemd.toml [enact]`): the size of the worker
    /// pool `run_reconcile` drains the unit queue with. `workers = 1` reproduces
    /// fully-serial enact (ADR 0034 §3).
    enact: EnactConfig,
    write: RwLock<()>,
    progress: ProgressRegistry,
    reports: Mutex<std::collections::BTreeMap<u64, ReconcileReport>>,
    tags: Box<dyn TagLister>,
    ids: Box<dyn AccountIds>,
    poll_clock: Mutex<PollClock>,
    keyring: Keyring,
    unusable_hook_warnings: UnusableHookWarnings,
}

#[derive(Debug)]
pub struct SelectedScroll {
    pub content_id: ContentId,
    pub scroll: Scroll,
}

/// Whether [`Foreman::plan_manifest_scoped`] also probes the host or answers
/// from the journal alone (ADR 0058). An enum rather than a bool:
/// `plan_manifest_scoped(bytes, true)` is unreadable at the call site. Purely
/// golemd-internal — it never crosses the wire, unlike the `?against_host`
/// query parameter that selects it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanScope {
    JournalOnly,
    JournalAndHost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileScope {
    All,
    Units {
        units: Vec<Vec<String>>,
        listed_by_the_poll: TagListings,
    },
}

impl ReconcileScope {
    fn covers(&self, unit_path: &[String]) -> bool {
        match self {
            ReconcileScope::All => true,
            ReconcileScope::Units { units, .. } => units.iter().any(|unit| unit == unit_path),
        }
    }
}

const UNIT_DIRECTORIES: &[&str] = &["/etc/systemd/system", "/etc/containers/systemd"];

/// The synthetic terminal segment every vanished-removes group of entry removes
/// appends to its resolved unit path — the directory wave appends
/// [`DIRECTORY_REMOVES_SEGMENT`] instead — so the group's `unit_path` is one
/// segment longer than the
/// surviving ancestor it resolved to and therefore disjoint from that ancestor's
/// own path. Without it a group resolving to a present unit's path — a flat host
/// (`[host]`) or a glyph dropped from a still-present unit B (`[host, b]`) — would
/// share that unit's `unit_path`, and a removes-group rollback would reverse the
/// present unit's applied steps. Both those present units are leaves whose path
/// ends at the resolved node, so appending any segment makes the group disjoint.
/// The marker is chosen so a group reports legibly as `… / b / <removes>`; angle
/// brackets are unconventional in an authored scroll name, and Emet does not
/// reserve names, so this is a naming convention rather than an enforced literal.
const REMOVES_SEGMENT: &str = "<removes>";

/// The synthetic terminal segment the coalesced end-of-apply reload set reports
/// under, `[host, "<reloads>"]` — the same naming convention and the same
/// disjointness argument as [`REMOVES_SEGMENT`], so no present unit shares the
/// path and no rollback can reach these brackets. Both reload directions land
/// here so the live apply tree and `golemctl plan` show the same final line
/// (ADR 0036).
const RELOADS_SEGMENT: &str = "<reloads>";

/// The synthetic terminal segment the trailing directory-removes wave reports
/// under — the same naming convention and the same disjointness argument as
/// [`REMOVES_SEGMENT`]. A second marker rather than a reuse of that one because
/// both groups can resolve to the same surviving ancestor and must still be told
/// apart: the entry removes run in their per-ancestor groups, the directory wave
/// runs after every one of them ([`Foreman::plan_vanished_removes`]).
const DIRECTORY_REMOVES_SEGMENT: &str = "<directories>";

impl Foreman {
    pub fn new(host: String, planroom: Box<dyn PlanRoom>, reconciler: Box<dyn Reconciler>) -> Self {
        let foreman = Self {
            host,
            planroom,
            reconciler,
            retry: RetryConfig::default(),
            enact: EnactConfig::default(),
            write: RwLock::new(()),
            progress: ProgressRegistry::new(),
            reports: Mutex::new(std::collections::BTreeMap::new()),
            tags: Box::new(NoRegistry::because("no tag lister configured")),
            ids: Box::new(NoUsersd::because("no golem-usersd configured")),
            poll_clock: Mutex::new(PollClock::default()),
            keyring: Keyring::without_key(),
            unusable_hook_warnings: UnusableHookWarnings::default(),
        };
        if let Err(e) = foreman.recover() {
            warn!(?e, "startup recovery failed");
        }
        foreman.request_units_with_recorded_pushes();
        foreman
    }

    fn request_units_with_recorded_pushes(&self) {
        match self.planroom.applied_state() {
            Ok(Some(applied)) => self.request_units(units_with_recorded_pushes(
                &applied.scroll,
                &PlanroomPushes::over(self.planroom.as_ref()),
            )),
            Ok(None) => {}
            Err(e) => {
                warn!(error = %format!("{e:#}"), "recorded pushes not requested; the applied scroll is unreadable")
            }
        }
    }

    pub fn with_retry_config(mut self, cfg: RetryConfig) -> Self {
        self.retry = cfg;
        self
    }

    pub fn with_enact_config(mut self, cfg: EnactConfig) -> Self {
        self.enact = cfg;
        self
    }

    pub fn with_tag_lister(mut self, tags: Box<dyn TagLister>) -> Self {
        self.tags = tags;
        self
    }

    pub fn with_account_ids(mut self, ids: Box<dyn AccountIds>) -> Self {
        self.ids = ids;
        self
    }

    pub fn with_keyring(mut self, keyring: Keyring) -> Self {
        self.keyring = keyring;
        self
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn progress(&self) -> &ProgressRegistry {
        &self.progress
    }

    /// Acquire the single write lock exclusively, recovering the guard if a
    /// prior holder panicked and poisoned it. `write` is an `RwLock` rather
    /// than a plain `Mutex` so that [`try_activity_read_guard`](Self::try_activity_read_guard)'s
    /// readers never exclude one another — only a genuine writer, taken here,
    /// ever does. Holding a *write* guard is sound because the lock guards no
    /// in-memory invariant — every durable fact lives in the WAL, bracketed
    /// `Intended`→terminal (ADR 0020 §2). A panic mid-reconcile can only leave an
    /// unsettled attempt in the log, which the next `recover` re-drives and rolls
    /// back; there is no torn in-process structure a poisoned guard could expose.
    /// So poison must not wedge the daemon: the next apply takes the guard, runs
    /// its own recover-then-gate, and proceeds (ADR 0033, panic-guard).
    fn write_guard(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        self.write.write().unwrap_or_else(|p| p.into_inner())
    }

    /// `write_guard`'s non-blocking, read-only sibling: take a shared read
    /// guard on the write lock only if no writer holds it right now, for
    /// callers that must never queue behind a live apply (the host-probing
    /// half of `plan_manifest_scoped`, ADR 0058 refined further) — and, just
    /// as importantly, must never exclude *another* such reader either
    /// (finding 3 of the 2026-08-11 snapshot-recheck review). `try_read`
    /// distinguishes `WouldBlock` — a writer holds it right now — from
    /// `Poisoned` — the prior holder panicked. Poison is tolerated exactly as
    /// `write_guard` tolerates it, for the same reason: the lock guards no
    /// in-memory invariant, every durable fact lives in the WAL. Only genuine
    /// writer contention, `WouldBlock`, answers `None`.
    fn try_activity_read_guard(&self) -> Option<std::sync::RwLockReadGuard<'_, ()>> {
        match self.write.try_read() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Ingest and reconcile in one synchronous call — the in-process path for
    /// tests that exercise a whole reconcile without the async HTTP surface. The
    /// HTTP surface itself is 202-then-poll (ADR 0033 §1) and calls [`ingest`]
    /// and [`run_reconcile`] separately; this shim keeps the single-call shape.
    ///
    /// [`ingest`]: Foreman::ingest
    /// [`run_reconcile`]: Foreman::run_reconcile
    pub fn apply_manifest(&self, bytes: &[u8]) -> Result<ReconcileReport, ForemanError> {
        let (reconcile_id, selected) = self.ingest(bytes)?;
        self.run_reconcile(reconcile_id, selected)
    }

    /// The cheap, synchronous half of an apply (ADR 0033 §1): decode the
    /// manifest, select this host's scroll, gate on any in-flight attempt, then
    /// open the attempt and mark it `Enacting`. Returns the `reconcile_id` the
    /// client polls; [`run_reconcile`](Foreman::run_reconcile) does the enact
    /// under the same lock discipline. Its failures are the reasons a reconcile
    /// never started, so they surface synchronously on the `POST` (ADR 0033 §1).
    pub fn ingest(&self, bytes: &[u8]) -> Result<(u64, SelectedScroll), ForemanError> {
        let manifest = from_bytes(bytes).map_err(|e| ForemanError::ManifestUndecodable {
            detail: e.to_string(),
        })?;
        let selected = self.select(&manifest.scrolls);
        info!(
            host = %self.host,
            scroll = %selected.content_id,
            glyphs = selected.scroll.all_glyphs().len(),
            "manifest ingested"
        );
        let _w = self.write_guard();
        // NOTE: gate BEFORE recover, not after (a deliberate departure from a
        // recover-then-gate reading of ADR 0020 §3). recover_locked rolls back
        // any unsettled latest attempt, so recovering first would undo the very
        // in-flight attempt this gate exists to protect — its `run_reconcile`
        // has released nothing yet, only handed us back the id between the two
        // write-lock acquisitions — and the gate could never fire. Genuinely
        // stale attempts (a crash before this daemon started) are already rolled
        // back by the startup `recover()` in `Foreman::new`; anything unsettled
        // seen here is a live reconcile.
        if let Some(attempt) =
            self.planroom
                .latest_attempt()
                .map_err(|e| ForemanError::WalUnreadable {
                    detail: e.to_string(),
                })?
        {
            if !attempt.phase.is_settled() {
                return Err(ForemanError::ReconcileInProgress {
                    reconcile_id: attempt.reconcile_id,
                });
            }
        }
        self.recover_locked()
            .map_err(|e| ForemanError::WalUnreadable {
                detail: e.to_string(),
            })?;
        let attempt = self
            .planroom
            .open_attempt(Some(selected.content_id))
            .map_err(ForemanError::Internal)?;
        self.planroom
            .set_attempt_phase(attempt.reconcile_id, AttemptPhase::Enacting)
            .map_err(ForemanError::Internal)?;
        self.progress.open(attempt.reconcile_id);
        Ok((attempt.reconcile_id, selected))
    }

    /// The dry run behind `POST /plan` (ADR 0036): [`ingest`]'s pure prefix and
    /// none of its writes — no `open_attempt`, no `progress.open`, no in-progress
    /// gate, no write lock. The reads are unsynchronised but monotonic — the WAL
    /// and the revision log only ever gain rows — and `against_revision` is read
    /// *first*, before the steps it labels, so a reconcile committing underneath
    /// can only leave the label behind the diff, never ahead of it. A plan taken
    /// during a live reconcile is therefore stale rather than wrong, and a caller
    /// can tell.
    ///
    /// The order of `ops` is the promise: leaf units in source order, each unit's
    /// ops as [`run_reconcile`] would enact them, vanished-removes last. The
    /// per-unit `Remove` filter mirrors `run_reconcile`'s for the same reason
    /// `leaf_as_scroll` documents — a leaf diffed alone would call every glyph
    /// outside it a removal.
    ///
    /// [`ingest`]: Foreman::ingest
    /// [`run_reconcile`]: Foreman::run_reconcile
    pub fn plan_manifest(&self, bytes: &[u8]) -> Result<PlanReport, ForemanError> {
        self.plan_manifest_scoped(bytes, PlanScope::JournalOnly)
    }

    /// [`plan_manifest`](Foreman::plan_manifest)'s general form (ADR 0058).
    /// `JournalOnly` reproduces that method exactly, `observe` uncalled. With
    /// `JournalAndHost`, every op this plan names is probed once — one
    /// `Reconciler::observe` call over the whole placed set, not per-op — and
    /// each [`PlannedOp`] is stamped with its verdict before [`Reality`] folds
    /// the aggregate over the stamped set.
    pub fn plan_manifest_scoped(
        &self,
        bytes: &[u8],
        scope: PlanScope,
    ) -> Result<PlanReport, ForemanError> {
        self.plan_manifest_showing(bytes, scope, FileDiffs::Omitted)
    }

    pub fn plan_manifest_showing(
        &self,
        bytes: &[u8],
        scope: PlanScope,
        diffs: FileDiffs,
    ) -> Result<PlanReport, ForemanError> {
        let manifest = from_bytes(bytes).map_err(|e| ForemanError::ManifestUndecodable {
            detail: e.to_string(),
        })?;
        let desired = self.select(&manifest.scrolls);
        // `JournalAndHost` snapshots write activity *before* reading the
        // journal at all, not merely before `observe` — a write that settles
        // entirely between an unguarded journal read and the first snapshot
        // would leave the planned-op column reflecting the pre-write journal
        // and the observed column reflecting the post-write host, and two
        // snapshots taken only afterward, both already past that write,
        // would never notice (finding 4 of the 2026-08-11 snapshot-recheck
        // review). `JournalOnly` takes no snapshot and no lock at all,
        // exactly as before.
        let reads_the_host = scope == PlanScope::JournalAndHost || diffs == FileDiffs::Shown;
        let host_snapshot = if reads_the_host {
            Some(self.write_activity_snapshot()?)
        } else {
            None
        };
        let against_revision =
            self.planroom
                .latest_revision_id()
                .map_err(|e| ForemanError::WalUnreadable {
                    detail: e.to_string(),
                })?;
        let steps = self
            .planroom
            .wal_steps()
            .map_err(|e| ForemanError::WalUnreadable {
                detail: e.to_string(),
            })?;
        let prior = applied_outcomes(&steps);
        let resolved = resolve_scroll(
            &desired.scroll,
            self.tags.as_ref(),
            &PlanroomPushes::over(self.planroom.as_ref()),
            self.ids.as_ref(),
            IdAssignment::LookUpOnly,
        );
        let held = &resolved.failures;
        let units = resolved.scroll.leaf_units();
        let mut placed: Vec<(Vec<String>, GlyphOp)> = Vec::new();
        let mut restarts_after: Vec<(usize, PlannedOp)> = Vec::new();
        for unit in units.iter().filter(|unit| !held.contains_key(&unit.path)) {
            let ops = unit_diff(&prior, unit);
            for restart in declared_restarts(&ops) {
                restarts_after.push((
                    placed.len() + restart.runs_after(),
                    PlannedOp::restart_of(&unit.path, &restart.unit),
                ));
            }
            placed.extend(ops.into_iter().map(|op| (unit.path.clone(), op)));
        }
        for group in self
            .plan_vanished_removes(&prior, &resolved.scroll, &units, held)
            .map_err(ForemanError::Internal)?
        {
            for op in group.ops {
                placed.push((group.unit_path.clone(), op));
            }
        }
        // NOTE: `JournalOnly` never calls `observe` — no host read, no key
        // built, no write lock touched — so this scope's response is exactly
        // what golemd returned before `--against-host` existed (ADR 0058),
        // and it never gates on a live apply either.
        let hand_edit_probes: Vec<GlyphOp> = match diffs {
            FileDiffs::Omitted => Vec::new(),
            FileDiffs::Shown => placed
                .iter()
                .filter(|(_, op)| file_diff::is_diffable(op))
                .filter_map(|(_, op)| file_diff::last_applied_file(&prior, op))
                .map(file_diff::hand_edit_probe)
                .collect(),
        };
        let (observations, live_files) = match host_snapshot {
            None => (None, Observations::default()),
            Some(before) => self.observe_against_host(before, || {
                let observations = (scope == PlanScope::JournalAndHost).then(|| {
                    let all_ops: Vec<GlyphOp> = placed.iter().map(|(_, op)| op.clone()).collect();
                    self.reconciler.observe(&all_ops)
                });
                let live_files = if hand_edit_probes.is_empty() {
                    Observations::default()
                } else {
                    self.reconciler.observe(&hand_edit_probes)
                };
                (observations, live_files)
            })?,
        };
        let planned: Vec<PlannedOp> = placed
            .iter()
            .enumerate()
            .flat_map(|(index, (unit_path, op))| {
                let planned_op = PlannedOp::of(unit_path, op);
                let planned_op = match &observations {
                    Some(observations) => planned_op
                        .observed_as(observations.get(&op.key()))
                        .detailed_as(observations.detail(&op.key()))
                        .started_if_declared_service_is_down(op),
                    None => planned_op,
                };
                let planned_op = match diffs {
                    FileDiffs::Shown if file_diff::is_diffable(op) => {
                        let last_applied = file_diff::last_applied_file(&prior, op);
                        let on_host =
                            last_applied.map(|glyph| OnHost::from(live_files.get(&glyph.key())));
                        planned_op.diffed_as(file_diff::file_diff(last_applied, op, on_host))
                    }
                    _ => planned_op,
                };
                std::iter::once(planned_op).chain(
                    restarts_after
                        .iter()
                        .filter(move |(after, _)| *after == index)
                        .map(|(_, restart)| restart.clone()),
                )
            })
            .collect();
        let reality = observations
            .as_ref()
            .map(|_| Reality::over(&planned).unless_any_unit_is_unresolved(held));
        Ok(PlanReport {
            host: self.host.clone(),
            scroll_content_id: desired.content_id.to_string(),
            against_revision,
            summary: PlanSummary::over(&planned),
            ops: planned,
            reloads: predicted_reloads(&resolved.scroll, &placed),
            reality,
            picks: resolved.picks.iter().map(planned_pick).collect(),
            unresolved: held
                .iter()
                .map(|(unit_path, reason)| UnresolvedUnit {
                    unit_path: unit_path.clone(),
                    reason: reason.clone(),
                })
                .collect(),
        })
    }

    /// A point-in-time read of whatever a host probe needs to know about
    /// concurrent writes, without ever waiting for one. `try_activity_read_guard`
    /// never blocks, so this call never does either: no guard at all means a
    /// writer holds the lock right now, a live reconcile in progress, and
    /// answers `HostBusy(LockHeld)` directly. A free lock is not by itself
    /// proof nothing is running — `ingest` opens and marks an attempt
    /// `Enacting` under one write-lock acquisition, then releases it, and
    /// `run_reconcile` re-acquires the lock separately (the NOTE above
    /// `ingest`'s gate explains why) — so an unsettled latest attempt also
    /// answers `HostBusy`, as `AttemptUnsettled`, lock or no lock. Otherwise
    /// the guard is dropped immediately and the settled attempt's
    /// `(reconcile_id, phase)` is returned — `None` if there has never been
    /// one — so two snapshots taken around a probe can be compared for
    /// equality.
    ///
    /// That comparison is sound because `reconcile_id` is monotonic and never
    /// reused — `PlanRoom::open_attempt` only ever inserts a fresh row, never
    /// reopens one — and no write to the host can happen except under a newly
    /// opened attempt. So `(reconcile_id, phase)` disagreeing between two
    /// reads is not merely evidence a write may have happened; it is the only
    /// way one could have.
    fn write_activity_snapshot(&self) -> Result<Option<(u64, AttemptPhase)>, ForemanError> {
        let guard = self
            .try_activity_read_guard()
            .ok_or(ForemanError::HostBusy(HostBusyReason::LockHeld))?;
        let latest = self
            .planroom
            .latest_attempt()
            .map_err(|e| ForemanError::WalUnreadable {
                detail: e.to_string(),
            })?;
        if let Some(attempt) = &latest {
            if !attempt.phase.is_settled() {
                return Err(ForemanError::HostBusy(HostBusyReason::AttemptUnsettled {
                    reconcile_id: attempt.reconcile_id,
                }));
            }
        }
        drop(guard);
        Ok(latest.map(|a| (a.reconcile_id, a.phase)))
    }

    /// The host-probing half of `plan_manifest_scoped`'s `JournalAndHost` arm:
    /// find out whether an apply overlapped the probe, without ever letting
    /// the probe block one. `observe` shells out roughly `1 + 2N`
    /// subprocesses with no timeout (`SystemCommandRunner::run`), so holding
    /// the write lock across it — this method's first version — could wedge
    /// the whole daemon on a stalled mount or a hung systemd: every later
    /// `POST /manifest` would block forever inside `write_guard`, `recover()`
    /// included, and golemctl sets no client timeout to notice with. A read
    /// must not be able to block a write.
    ///
    /// `before` is the [`write_activity_snapshot`](Self::write_activity_snapshot)
    /// the caller already took — hoisted above every journal read this plan's
    /// diff is built from, not just above this call, so nothing can settle in
    /// the gap between an unguarded journal read and the first snapshot
    /// (finding 4 of the 2026-08-11 snapshot-recheck review). This method
    /// calls `observe` with no lock held at all, then takes the second
    /// snapshot itself. Either snapshot alone answering `HostBusy` means
    /// golem was writing to this host at that instant; the two snapshots
    /// disagreeing — the reconcile id moved, or its phase changed — means an
    /// apply started and finished entirely inside the read's window,
    /// invisible to either snapshot in isolation. Only a probe bracketed by
    /// two identical, settled snapshots is a trustworthy read.
    ///
    /// This also means two concurrent `--against-host` plans never exclude
    /// each other: neither ever holds a *write* guard across `observe` —
    /// only a read guard, and only for the instant it takes to read the
    /// latest attempt — so two probes' snapshots freely interleave instead
    /// of queuing behind one another.
    fn observe_against_host<T>(
        &self,
        before: Option<(u64, AttemptPhase)>,
        probe: impl FnOnce() -> T,
    ) -> Result<T, ForemanError> {
        let probed = probe();
        let after = self.write_activity_snapshot()?;
        if before != after {
            return Err(ForemanError::HostBusy(HostBusyReason::ActivityMoved));
        }
        Ok(probed)
    }

    fn select(&self, scrolls: &[AddressedScroll]) -> SelectedScroll {
        match scrolls.iter().find(|a| a.scroll.name == self.host) {
            Some(a) => SelectedScroll {
                content_id: a.content_id,
                scroll: a.scroll.clone(),
            },
            None => SelectedScroll {
                content_id: scroll_format::content_id(&empty_scroll(&self.host)),
                scroll: empty_scroll(&self.host),
            },
        }
    }

    /// Plan and enact one already-ingested attempt under the write lock. Diffs
    /// the desired scroll against the WAL-folded applied set and enacts each unit
    /// best-effort. On success runs config propagation and settles; on a unit's
    /// exhausted retries it rolls back that unit's applied steps and reports the
    /// failure, leaving the node at its last committed state. The attempt was
    /// opened and marked `Enacting` by [`Foreman::ingest`]; that open, unsettled
    /// attempt is what gates a concurrent ingest between the two lock
    /// acquisitions (ADR 0020 §3).
    ///
    /// Four phases in fixed order (ADR 0034 §3): the serial batch pre-pass
    /// ([`Reconciler::prepare`], apt front-loaded into one invocation); the
    /// **parallel unit phase** below; the serial cross-unit removes; then settle.
    /// The unit phase drains `units` on a bounded worker pool of `self.enact.workers`
    /// threads — an `AtomicU64` hands each worker the next index, and each runs one
    /// unit's whole `enact_unit` (its round loop, its `on_exhaust`) before taking
    /// another. Reports land in per-index slots so `unit_reports` stays in source
    /// order however the workers interleave; the first `Err` any worker raises is
    /// captured and returned after the pool joins.
    ///
    /// The one ordering guarantee that survives parallelism: **within** a unit,
    /// glyphs still enact in source order. **Between** units there is deliberately
    /// none — the authored model promises no cross-unit ordering (ADR 0034 §3, §4),
    /// so the executor is free to run them at once. `workers = 1` collapses this to
    /// the fully-serial walk, the safe fallback.
    pub fn run_reconcile(
        &self,
        reconcile_id: u64,
        desired: SelectedScroll,
    ) -> Result<ReconcileReport, ForemanError> {
        self.run_reconcile_scoped(reconcile_id, desired, ReconcileScope::All)
    }

    pub(crate) fn run_reconcile_scoped(
        &self,
        reconcile_id: u64,
        desired: SelectedScroll,
        mut scope: ReconcileScope,
    ) -> Result<ReconcileReport, ForemanError> {
        let _w = self.write_guard();
        let steps = self
            .planroom
            .wal_steps()
            .map_err(|e| ForemanError::WalUnreadable {
                detail: e.to_string(),
            })?;
        let prior = applied_outcomes(&steps);
        let resolved = match &mut scope {
            ReconcileScope::All => {
                self.poll_clock().forget_held_retries();
                resolve_scroll(
                    &desired.scroll,
                    self.tags.as_ref(),
                    &PlanroomPushes::over(self.planroom.as_ref()),
                    self.ids.as_ref(),
                    IdAssignment::AssignNew,
                )
            }
            ReconcileScope::Units {
                units,
                listed_by_the_poll,
            } => resolve_scroll_reusing(
                &scroll_pruned_to_units(&desired.scroll, |path| {
                    units.iter().any(|unit| unit == path)
                }),
                self.tags.as_ref(),
                &PlanroomPushes::over(self.planroom.as_ref()),
                self.ids.as_ref(),
                IdAssignment::AssignNew,
                listed_by_the_poll,
            ),
        };
        // NOTE: `retry_clock` is a Mutex, not a Cell, so the attempt-wide retry
        // budget survives units running concurrently (ADR 0034 §3). The clock is
        // started lazily on the first unit that actually retries and shared across
        // all units, bounding the whole reconcile — not each unit (ADR 0029 §3).
        let retry_clock: Mutex<Option<Instant>> = Mutex::new(None);
        let held = &resolved.failures;
        let units: Vec<LeafUnit<'_>> = resolved
            .scroll
            .leaf_units()
            .into_iter()
            .filter(|unit| scope.covers(&unit.path))
            .collect();
        let mut unit_reports = Vec::new();
        // NOTE: `next_ord` is an AtomicU64 so each worker reserves its unit's
        // disjoint `step_ord` block from its own thread (ADR 0034 §3);
        // `enact_unit`'s `fetch_add(ops.len())` keeps per-unit ords disjoint
        // whatever order the reservations interleave.
        let next_ord = AtomicU64::new(0);
        let unit_ops: Vec<Vec<GlyphOp>> = units
            .iter()
            .map(|unit| {
                if held.contains_key(&unit.path) {
                    Vec::new()
                } else {
                    unit_diff(&prior, unit)
                }
            })
            .collect();
        // NOTE: `enact_or_credit` reads three attempt-scoped sets, each covering a
        // different slice of an op's lifecycle (ADR 0034 §1–2):
        //   - `shared`: a per-op immutable mask, computed once. `true` marks an op
        //     whose `(key, cid)` pair is declared by more than one unit — a
        //     crediting *candidate*. Read-only, so no lock ([`shared_pairs`]).
        //   - `batch_installed`: apt names the pre-pass actually installed this
        //     attempt. A unit *removes* a name to claim it (drain-once); once empty
        //     for a name, later declarers apply for real.
        //   - `succeeded`: shared `(key, cid)` pairs a real apply (or a claim) has
        //     put on the host. A pair is *inserted* on first success; later shared
        //     declarers of it credit instead of re-applying.
        // The two mutable sets are `Mutex`, not `Cell`, so the worker pool (ADR
        // 0034 §3) reads and mutates them across concurrent unit threads; the Mutex
        // makes claim-once and credit-after-success both first-writer-wins.
        let shared = shared_pairs(&unit_ops);
        let unit_paths: Vec<&[String]> = units.iter().map(|u| u.path.as_slice()).collect();
        for (unit_idx, op_owners) in shared_owners(&unit_ops, &unit_paths)
            .into_iter()
            .enumerate()
        {
            for (op_idx, owner) in op_owners.into_iter().enumerate() {
                if let Some(owner) = owner {
                    self.progress.mark_shared(
                        reconcile_id,
                        unit_paths[unit_idx],
                        &unit_ops[unit_idx][op_idx].key(),
                        &owner,
                    );
                }
            }
        }
        let enacting_ops: Vec<GlyphOp> = unit_ops.iter().flatten().cloned().collect();
        // NOTE: the first unit declaring a batch-installed package claims the real
        // `Inverse::RemoveAptPackage` its per-unit `apply_apt` can no longer observe
        // — the batch already made the package present, so every per-unit apply sees
        // `changed = false`/`Inverse::Nothing` (ADR 0034 §2). `HostReconciler::prepare`
        // reports any batch/fallback failure at warn level and still returns `Ok`
        // with whatever `batch_installed` dpkg truth shows, so a partially
        // successful fallback is never discarded; the `Err` arm below is reached
        // only by a caught reconciler panic, for which the set starts empty and the
        // per-unit applies classify the failure as before.
        let prepared = match self.reconciler.prepare(&enacting_ops) {
            Ok(outcome) => outcome,
            Err(e) => {
                warn!(
                    error = %format!("{e:?}"),
                    "prepare pre-pass reported a failure; per-unit enact will classify"
                );
                crate::reconciler::PrepareOutcome::default()
            }
        };
        let batch_installed: Mutex<std::collections::HashSet<String>> =
            Mutex::new(prepared.batch_installed);
        let declarations = DeclarationClaims {
            results: prepared.declarations,
            written: Mutex::new(prepared.declarations_written),
        };
        let succeeded: Mutex<std::collections::HashSet<(String, ContentId)>> =
            Mutex::new(std::collections::HashSet::new());
        let converge_claimed: Mutex<std::collections::HashSet<String>> =
            Mutex::new(std::collections::HashSet::new());
        let results: Mutex<Vec<Option<UnitReport>>> =
            Mutex::new((0..units.len()).map(|_| None).collect());
        let queue = AtomicU64::new(0);
        let workers = self.enact.workers.max(1);
        let enact_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    let idx = queue.fetch_add(1, Ordering::SeqCst) as usize;
                    if idx >= units.len() {
                        break;
                    }
                    let unit = &units[idx];
                    if let Some(reason) = held.get(&unit.path) {
                        match self.hold_unit(
                            reconcile_id,
                            &next_ord,
                            &prior,
                            unit,
                            reason,
                            &converge_claimed,
                        ) {
                            Ok(report) => results.lock().unwrap()[idx] = Some(report),
                            Err(e) => *enact_err.lock().unwrap() = Some(e),
                        }
                        continue;
                    }
                    let effective = resolve_retry(&self.retry, &unit.policy_chain);
                    match self.enact_unit(
                        reconcile_id,
                        &next_ord,
                        &unit_ops[idx],
                        &shared[idx],
                        &succeeded,
                        &batch_installed,
                        &declarations,
                        &converge_claimed,
                        &prior,
                        &unit.path,
                        &effective,
                        &retry_clock,
                    ) {
                        Ok(result) => {
                            results.lock().unwrap()[idx] = Some(unit_report_from(result));
                        }
                        Err(e) => {
                            *enact_err.lock().unwrap() = Some(e);
                        }
                    }
                });
            }
        });
        if let Some(e) = enact_err.into_inner().unwrap() {
            return Err(ForemanError::Internal(e));
        }
        unit_reports.extend(results.into_inner().unwrap().into_iter().flatten());

        let vanished_removes = match scope {
            ReconcileScope::All => self
                .plan_vanished_removes(&prior, &resolved.scroll, &units, held)
                .map_err(ForemanError::Internal)?,
            ReconcileScope::Units { .. } => Vec::new(),
        };
        let removed: Vec<Glyph> = enacting_ops
            .iter()
            .chain(vanished_removes.iter().flat_map(|group| group.ops.iter()))
            .filter(|op| matches!(op, GlyphOp::Remove { .. }))
            .map(|op| op.glyph().clone())
            .collect();
        for group in vanished_removes {
            let effective = resolve_retry(&self.retry, &group.policy_chain);
            let shared = vec![false; group.ops.len()];
            let result = self
                .enact_unit(
                    reconcile_id,
                    &next_ord,
                    &group.ops,
                    &shared,
                    &succeeded,
                    &batch_installed,
                    &declarations,
                    &converge_claimed,
                    &prior,
                    &group.unit_path,
                    &effective,
                    &retry_clock,
                )
                .map_err(ForemanError::Internal)?;
            unit_reports.push(unit_report_from(result));
        }
        if !removed.is_empty() {
            self.reconciler.resync_user_declarations(&removed);
        }

        if let Some(reloads) = self
            .propagate_config(reconcile_id, &resolved.scroll)
            .map_err(ForemanError::Internal)?
        {
            unit_reports.push(reloads);
        }
        let kept_cache = match &scope {
            ReconcileScope::All => None,
            ReconcileScope::Units { .. } => self
                .planroom
                .applied_state()
                .map_err(ForemanError::Internal)?
                .map(|cached| SelectedScroll {
                    content_id: cached.scroll_content_id,
                    scroll: cached.scroll,
                }),
        };
        let revision = self
            .settle(reconcile_id, kept_cache.as_ref().unwrap_or(&desired))
            .map_err(ForemanError::Internal)?;
        self.mark_pushes_deployed(&resolved.picks, &unit_reports);
        let report = ReconcileReport::roll_up(revision, unit_reports).with_picks(
            resolved
                .picks
                .iter()
                .filter(|pick| scope.covers(&pick.unit_path))
                .map(image_pick)
                .collect(),
        );
        log_settled(&report);
        self.reports
            .lock()
            .unwrap()
            .insert(reconcile_id, report.clone());
        Ok(report)
    }

    /// The detached-run wrapper the async HTTP path spawns (ADR 0033 §1): run the
    /// reconcile and contain any panic so it cannot wedge the daemon. Reconciler
    /// panics are already caught at the port ([`PanicCatching`]) and never reach
    /// here — this is the outer guard for a panic anywhere else on the run (a
    /// `.expect` in settle, say) that would otherwise unwind while `run_reconcile`
    /// holds the write lock. [`std::panic::catch_unwind`] catches it, an ERROR
    /// event is pushed to the poll ring so a watching client sees the fault, and
    /// [`Foreman::recover`] rolls the still-`Enacting` attempt back to its last
    /// committed set exactly as crash recovery does (ADR 0020 §3), leaving the
    /// attempt terminally `RolledBack` and the next apply free to proceed. The
    /// write lock is poison-tolerant (`Foreman::write_guard`), so `recover`
    /// takes it cleanly even after a panicking holder poisoned it.
    ///
    /// [`PanicCatching`]: crate::reconciler::PanicCatching
    pub fn run_reconcile_guarded(&self, reconcile_id: u64, desired: SelectedScroll) {
        if let Some(Err(e)) =
            self.run_reconcile_contained(reconcile_id, desired, ReconcileScope::All)
        {
            error!(reconcile_id, error = %e, "reconcile run failed");
        }
    }

    fn run_reconcile_contained(
        &self,
        reconcile_id: u64,
        desired: SelectedScroll,
        scope: ReconcileScope,
    ) -> Option<Result<ReconcileReport, ForemanError>> {
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_reconcile_scoped(reconcile_id, desired, scope)
        }));
        match run {
            Ok(result) => Some(result),
            Err(_) => {
                error!(reconcile_id, "reconcile run panicked; recovering");
                self.progress.record(
                    reconcile_id,
                    EventLevel::Error,
                    std::slice::from_ref(&self.host),
                    "",
                    "reconcile panicked; rolling back",
                );
                if let Err(e) = self.recover() {
                    error!(reconcile_id, error = %e, "recovery after panic failed");
                }
                None
            }
        }
    }

    fn mark_pushes_deployed(&self, picks: &[Pick], unit_reports: &[UnitReport]) {
        let settled = |unit_path: &[String]| {
            unit_reports.iter().any(|report| {
                report.unit_path == unit_path && report.outcome == UnitOutcome::Settled
            })
        };
        for pick in picks.iter().filter(|pick| settled(&pick.unit_path)) {
            if let Some(PushedPick {
                hook,
                recorded: Some(version),
                used_recorded: true,
            }) = &pick.pushed
            {
                if let Err(e) =
                    self.planroom
                        .mark_push_deployed(hook, &pick.image, version, &pick.tag)
                {
                    warn!(hook, image = %pick.image, version, tag = %pick.tag, error = %format!("{e:#}"), "deployed push not recorded; if the registry stops listing this tag, its unit is held");
                }
            }
        }
    }

    pub fn request_units(&self, units: Vec<Vec<String>>) {
        self.poll_clock().request(units);
    }

    pub fn accept_push(
        &self,
        hook: &str,
        presented_token: &str,
        version: &str,
    ) -> Result<Vec<Vec<String>>, PushRejected> {
        let applied = self.planroom.applied_state().map_err(|e| {
            warn!(hook, error = %format!("{e:#}"), "push refused; the applied scroll is unreadable");
            PushRejected::Unrecorded
        })?;
        let units = vet_push(
            applied.as_ref().map(|state| AppliedScroll {
                scroll: &state.scroll,
                content_id: state.scroll_content_id,
            }),
            &self.keyring,
            self.tags.as_ref(),
            &self.unusable_hook_warnings,
            hook,
            presented_token,
            version,
        )?;
        self.planroom
            .record_push(hook, version, chrono::Utc::now())
            .map_err(|e| {
                warn!(hook, error = %format!("{e:#}"), "push refused; it could not be recorded");
                PushRejected::Unrecorded
            })?;
        self.request_units(units.clone());
        Ok(units)
    }

    pub fn poll_tick(&self, clock: &dyn Fn() -> Instant) -> Result<Option<u64>, ForemanError> {
        let now = clock();
        let Some(cached) =
            self.planroom
                .applied_state()
                .map_err(|e| ForemanError::WalUnreadable {
                    detail: e.to_string(),
                })?
        else {
            return Ok(None);
        };
        let due = self.poll_clock().take_due(&cached.scroll.leaf_units(), now);
        if due.is_empty() {
            return Ok(None);
        }
        let planned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.poll_finds_work(&cached.scroll, &due)
        }))
        .unwrap_or_else(|_| {
            Err(ForemanError::Internal(anyhow::anyhow!(
                "poll plan panicked; no attempt was opened"
            )))
        });
        let (opened, picks, held_units, listed_by_the_poll) = match planned {
            Ok(PollFinding {
                work: None,
                held_units,
                ..
            }) => {
                let mut poll_clock = self.poll_clock();
                poll_clock.mark_polled(&due, now);
                poll_clock.return_held_requests(&due, &held_units);
                return Ok(None);
            }
            Ok(PollFinding {
                work: Some(picks),
                held_units,
                listings,
            }) => (
                self.open_poll_attempt(cached.scroll_content_id),
                picks,
                held_units,
                listings,
            ),
            Err(ForemanError::HostBusy(_)) => {
                (Ok(None), Vec::new(), Vec::new(), TagListings::default())
            }
            Err(e) => (Err(e), Vec::new(), Vec::new(), TagListings::default()),
        };
        let reconcile_id = match opened {
            Ok(Some(reconcile_id)) => reconcile_id,
            Ok(None) => {
                self.poll_clock().return_unpolled(due);
                return Ok(None);
            }
            Err(e) => {
                self.poll_clock().return_unpolled(due);
                return Err(e);
            }
        };
        info!(
            reconcile_id,
            units = due.units.len(),
            "poll reconcile opened"
        );
        for pick in &picks {
            info!(
                reconcile_id,
                unit = ?pick.unit_path,
                image = %pick.image,
                range = %pick.range,
                tag = %pick.tag,
                hook = pick.pushed.as_ref().map(|pushed| pushed.hook.as_str()),
                recorded_push = pick.pushed.as_ref().and_then(|pushed| pushed.recorded.as_deref()),
                used_recorded_push = pick.pushed.as_ref().map(|pushed| pushed.used_recorded),
                "poll picked image tag"
            );
        }
        let selected = SelectedScroll {
            content_id: cached.scroll_content_id,
            scroll: cached.scroll,
        };
        let scope = ReconcileScope::Units {
            units: due.units.iter().cloned().collect(),
            listed_by_the_poll,
        };
        let settled = self.run_reconcile_contained(reconcile_id, selected, scope);
        let mut poll_clock = self.poll_clock();
        poll_clock.mark_polled(&due, clock());
        poll_clock.return_held_requests(&due, &held_units);
        drop(poll_clock);
        match settled {
            Some(result) => result.map(|_| Some(reconcile_id)),
            None => Err(ForemanError::Internal(anyhow::anyhow!(
                "poll reconcile {reconcile_id} panicked and was rolled back"
            ))),
        }
    }

    fn poll_clock(&self) -> std::sync::MutexGuard<'_, PollClock> {
        self.poll_clock.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn poll_finds_work(
        &self,
        cached: &Scroll,
        due: &DueUnits,
    ) -> Result<PollFinding, ForemanError> {
        let before = self.write_activity_snapshot()?;
        let steps = self
            .planroom
            .wal_steps()
            .map_err(|e| ForemanError::WalUnreadable {
                detail: e.to_string(),
            })?;
        let prior = applied_outcomes(&steps);
        let due_scroll = scroll_pruned_to_units(cached, |path| due.units.contains(path));
        let mut listings = TagListings::default();
        let resolved = resolve_scroll_reusing(
            &due_scroll,
            self.tags.as_ref(),
            &PlanroomPushes::over(self.planroom.as_ref()),
            self.ids.as_ref(),
            IdAssignment::LookUpOnly,
            &mut listings,
        );
        let held = &resolved.failures;
        let units = resolved.scroll.leaf_units();
        let placed: Vec<(&Vec<String>, GlyphOp)> = units
            .iter()
            .flat_map(|unit| {
                unit_diff(&prior, unit)
                    .into_iter()
                    .map(move |op| (&unit.path, op))
            })
            .collect();
        let ops: Vec<GlyphOp> = placed.iter().map(|(_, op)| op.clone()).collect();
        let observations = self.observe_against_host(before, || self.reconciler.observe(&ops))?;
        let has_work = !resolved.awaiting_an_id.is_empty()
            || placed.iter().any(|(unit_path, op)| {
                let action = PlannedOp::of(unit_path, op)
                    .observed_as(observations.get(&op.key()))
                    .started_if_declared_service_is_down(op)
                    .action;
                if held.contains_key(*unit_path) {
                    action == GlyphAction::Start
                } else {
                    action != GlyphAction::Noop
                }
            });
        let held_units = held
            .keys()
            .filter(|unit_path| {
                !resolved.awaiting_a_new_push.contains(*unit_path)
                    && !resolved.awaiting_an_id.contains(*unit_path)
            })
            .cloned()
            .collect();
        if !has_work {
            for (unit_path, reason) in held {
                warn!(unit = ?unit_path, reason = %reason, "poll skipped a held unit; host value unresolved");
            }
            return Ok(PollFinding {
                work: None,
                held_units,
                listings,
            });
        }
        Ok(PollFinding {
            work: Some(resolved.picks),
            held_units,
            listings,
        })
    }

    fn open_poll_attempt(&self, planned_against: ContentId) -> Result<Option<u64>, ForemanError> {
        let _w = self.write_guard();
        let latest = self
            .planroom
            .latest_attempt()
            .map_err(|e| ForemanError::WalUnreadable {
                detail: e.to_string(),
            })?;
        if latest.is_some_and(|attempt| !attempt.phase.is_settled()) {
            return Ok(None);
        }
        let cached = self
            .planroom
            .applied_state()
            .map_err(|e| ForemanError::WalUnreadable {
                detail: e.to_string(),
            })?;
        if cached.map(|c| c.scroll_content_id) != Some(planned_against) {
            return Ok(None);
        }
        let attempt = self
            .planroom
            .open_attempt(Some(planned_against))
            .map_err(ForemanError::Internal)?;
        self.planroom
            .set_attempt_phase(attempt.reconcile_id, AttemptPhase::Enacting)
            .map_err(ForemanError::Internal)?;
        self.progress.open(attempt.reconcile_id);
        Ok(Some(attempt.reconcile_id))
    }

    /// The `Remove` ops for glyphs that belong to no present leaf unit — a unit
    /// that vanished between manifests (ADR 0031 §4). The whole-scroll diff over
    /// `all_glyphs` yields these removes; each is grouped under the longest prefix
    /// of its recorded `unit_path` that still exists as a node in the new scroll
    /// tree — the nearest surviving ancestor — whose policy chain the group
    /// inherits. An empty recorded path (an old host-root placeholder row) falls
    /// back to the host root. The group's own `unit_path` is that resolved path
    /// plus a [`REMOVES_SEGMENT`] terminal, keeping it disjoint from every present
    /// unit's path so a removes-group rollback never reverses a present unit's
    /// steps; policy resolution still runs on the un-suffixed resolved path.
    ///
    /// Directory removes are the exception. Every `Remove` of a directory entry,
    /// whichever unit declared it, is diverted out of the per-ancestor groups into
    /// one whole-reconcile wave under [`DIRECTORY_REMOVES_SEGMENT`], appended last
    /// and sorted by path descending so a child directory is reversed before the
    /// parent that contains it. A directory only `rmdir`s once every entry beneath
    /// it is gone, and those entries belong to whichever units happened to declare
    /// them — two ingress units each dropping a file into one shared
    /// `/etc/nftables.d`, say. Per-ancestor groups enact in their own order and
    /// cannot express "after all of them", so the only place a directory is
    /// reliably empty is behind the whole reconcile's content removes (ADR 0031
    /// §4, refined by the 2026-07-31 addendum).
    ///
    /// Emptiness is still not guaranteed, and deliberately is not enforced:
    /// `reconcilers::remove_directory` treats `ENOTEMPTY` as a stop, not a
    /// failure, so a directory still holding a file golem never recorded is left
    /// standing and the teardown settles.
    ///
    /// The wave takes one `unit_path` for the whole set, resolved as the longest
    /// prefix its members' surviving ancestors share. A wave confined to a single
    /// vanished subtree therefore keeps that subtree's policy chain; one spanning
    /// subtrees falls back toward the host root, which is the only path both
    /// members answer to.
    fn plan_vanished_removes<'a>(
        &self,
        prior: &[Outcome],
        desired: &'a Scroll,
        units: &[LeafUnit<'_>],
        held: &std::collections::BTreeMap<Vec<String>, String>,
    ) -> Result<Vec<RemoveGroup<'a>>> {
        let removes: Vec<GlyphOp> = plan(prior, desired)
            .into_iter()
            .filter(|o| matches!(o, GlyphOp::Remove { .. }))
            .collect();
        if removes.is_empty() {
            return Ok(Vec::new());
        }
        let recorded = self.recorded_unit_paths()?;
        let nodes = node_paths(desired, units);
        let mut groups: Vec<RemoveGroup> = Vec::new();
        let mut directories: Vec<GlyphOp> = Vec::new();
        let mut directories_resolved: Option<Vec<String>> = None;
        for op in removes {
            let recorded_path = recorded.get(&op.key()).cloned().unwrap_or_default();
            if held.contains_key(&recorded_path) {
                continue;
            }
            let resolved =
                surviving_prefix(&recorded_path, &nodes).unwrap_or_else(|| vec![self.host.clone()]);
            if removed_directory_path(&op).is_some() {
                directories_resolved = Some(match directories_resolved {
                    Some(shared) => common_prefix(&shared, &resolved),
                    None => resolved,
                });
                directories.push(op);
                continue;
            }
            let mut unit_path = resolved.clone();
            unit_path.push(REMOVES_SEGMENT.to_string());
            match groups.iter_mut().find(|g| g.unit_path == unit_path) {
                Some(g) => g.ops.push(op),
                None => {
                    let policy_chain = policy_chain_for_path(desired, &resolved);
                    groups.push(RemoveGroup {
                        unit_path,
                        ops: vec![op],
                        policy_chain,
                    });
                }
            }
        }
        if let Some(resolved) = directories_resolved {
            directories.sort_by(|a, b| removed_directory_path(b).cmp(&removed_directory_path(a)));
            let policy_chain = policy_chain_for_path(desired, &resolved);
            let mut unit_path = resolved;
            unit_path.push(DIRECTORY_REMOVES_SEGMENT.to_string());
            groups.push(RemoveGroup {
                unit_path,
                ops: directories,
                policy_chain,
            });
        }
        Ok(groups)
    }

    /// Each applied glyph key mapped to the `unit_path` its most recent WAL step
    /// recorded (ADR 0031 §4) — the source the vanished-removes pass groups by.
    fn recorded_unit_paths(&self) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
        let steps = self.planroom.wal_steps()?;
        let mut latest: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for step in &steps {
            latest.insert(step.glyph_key.clone(), step.unit_path.clone());
        }
        Ok(latest)
    }

    /// Enact one leaf unit best-effort (ADR 0029 §1), returning its
    /// [`UnitResult`]. Round 1 runs every op once; between rounds the still-failing
    /// retryable ops are re-driven after [`round_delay`], stopping when nothing
    /// remains, `max_attempts` rounds are reached, or the `max_elapsed_ms`
    /// wall-time budget is spent — whichever trips first. The budget is measured
    /// against `retry_clock`, a single lazily-started clock shared across every
    /// unit that begins at the attempt's first retry decision — the first time any
    /// unit is about to sleep between rounds — so first-pass enacts never consume
    /// the budget and `max_elapsed_ms` bounds only the whole reconcile's retrying.
    /// A unit reached after the budget is already spent gets only its opening
    /// round; a unit that settles in round one leaves the clock untouched for a
    /// later unit (ADR 0029 §3, addendum). A `Failed` op never aborts the
    /// loop; its class is tracked in memory (the WAL records the bracket for crash
    /// recovery, not the class). Once the loop gives up, each still-failing op is
    /// diagnosed **once** — `Reconciler::diagnose` captures host forensics onto the
    /// failure — before the unit's `on_exhaust` (`rollback` | `keep`) settles its
    /// fate, scoped to this unit's `unit_path` so a sibling unit is never touched
    /// and so the evidence is captured before a rollback removes it (ADR 0029 §4,
    /// §2).
    #[allow(clippy::too_many_arguments)]
    fn enact_unit(
        &self,
        reconcile_id: u64,
        next_ord: &AtomicU64,
        ops: &[GlyphOp],
        shared: &[bool],
        succeeded: &Mutex<std::collections::HashSet<(String, ContentId)>>,
        batch_installed: &Mutex<std::collections::HashSet<String>>,
        declarations: &DeclarationClaims,
        converge_claimed: &Mutex<std::collections::HashSet<String>>,
        prior: &[Outcome],
        unit_path: &[String],
        retry: &RetryConfig,
        retry_clock: &Mutex<Option<Instant>>,
    ) -> Result<UnitResult> {
        // NOTE: `step_ord` is unique across ALL units of an attempt — one atomic
        // `fetch_add(ops.len())` reserves this unit a disjoint `[base_ord, base_ord
        // + ops.len())` block, so blocks never overlap however concurrent units
        // interleave their reservations (ADR 0034 §3). The WAL grouping predicates
        // (`has_terminal`/`next_reversible`/`reversed_after`, `wal::cancelled_dones`)
        // key on `(step_ord, action)` and depend on it.
        let mut restarts = declared_restarts(ops);
        let restart_count = restarts.len();
        let base_ord = next_ord.fetch_add((ops.len() + 2 * restart_count) as u64, Ordering::SeqCst);
        let restart_ord = |k: usize| base_ord + (ops.len() + k) as u64;
        let restored_ord = |k: usize| base_ord + (ops.len() + restart_count + k) as u64;
        let schedule = unit_schedule(ops.len(), &restarts);
        let mut classes: Vec<StepClass> = vec![StepClass::Ok; ops.len()];
        for step in &schedule {
            match *step {
                UnitStep::Glyph(offset) => {
                    classes[offset] = self.enact_or_credit(
                        reconcile_id,
                        base_ord + offset as u64,
                        &ops[offset],
                        shared[offset],
                        succeeded,
                        batch_installed,
                        declarations,
                        converge_claimed,
                        prior,
                        unit_path,
                        1,
                    )?;
                }
                UnitStep::Restart(k) => {
                    restarts[k].class = self.enact_declared_restart(
                        reconcile_id,
                        restart_ord(k),
                        &restarts[k].unit,
                        &classes[restarts[k].service_offset],
                        unit_path,
                        1,
                    )?;
                }
            }
        }
        let mut round = 1u32;
        loop {
            let remaining = remaining_ops(ops, &classes);
            let remaining_restarts = remaining_restarts(&restarts, &remaining);
            if remaining.is_empty() && remaining_restarts.is_empty() {
                break;
            }
            if round + 1 > retry.max_attempts {
                break;
            }
            {
                let clock = retry_clock.lock().unwrap();
                if clock.is_some_and(|c| c.elapsed().as_millis() as u64 >= retry.max_elapsed_ms) {
                    break;
                }
            }
            {
                let mut clock = retry_clock.lock().unwrap();
                if clock.is_none() {
                    *clock = Some(Instant::now());
                }
            }
            let delay = round_delay(retry, round);
            for offset in &remaining {
                self.progress
                    .set_retry(reconcile_id, &ops[*offset as usize].key(), delay);
            }
            for k in &remaining_restarts {
                self.progress
                    .set_retry(reconcile_id, &restart_key(&restarts[*k].unit), delay);
            }
            std::thread::sleep(delay);
            round += 1;
            for step in &schedule {
                match *step {
                    UnitStep::Glyph(offset) if remaining.contains(&(offset as u64)) => {
                        let op = &ops[offset];
                        self.progress.clear_retry(reconcile_id, &op.key());
                        classes[offset] = self.enact_or_credit(
                            reconcile_id,
                            base_ord + offset as u64,
                            op,
                            shared[offset],
                            succeeded,
                            batch_installed,
                            declarations,
                            converge_claimed,
                            prior,
                            unit_path,
                            round,
                        )?;
                    }
                    UnitStep::Restart(k) if remaining_restarts.contains(&k) => {
                        self.progress
                            .clear_retry(reconcile_id, &restart_key(&restarts[k].unit));
                        restarts[k].class = self.enact_declared_restart(
                            reconcile_id,
                            restart_ord(k),
                            &restarts[k].unit,
                            &classes[restarts[k].service_offset],
                            unit_path,
                            round,
                        )?;
                    }
                    _ => {}
                }
            }
        }
        let mut failures = unit_failures(ops, &classes, unit_path, round);
        failures.extend(restart_failures(&restarts, unit_path, round));
        for f in &mut failures {
            error!(
                glyph_key = %f.glyph_key,
                round,
                class = failclass_tag(f.class),
                reason = %f.message,
                "enact failed; giving up"
            );
            if let Some(op) = ops.iter().find(|o| o.key() == f.glyph_key) {
                f.details = self.reconciler.diagnose(op.glyph());
            } else if let Some(restart) = restarts
                .iter()
                .find(|r| restart_key(&r.unit) == f.glyph_key)
            {
                f.details = self.reconciler.diagnose(&Glyph::SystemdService {
                    unit: restart.unit.clone(),
                });
            }
        }
        let has_failures = !failures.is_empty();
        let rolled_back = has_failures && retry.on_exhaust == OnExhaustConfig::Rollback;
        let mut restored = Vec::new();
        if rolled_back {
            self.journal_rollback_decision(
                reconcile_id,
                base_ord,
                rollback_cause(ops, &restarts, &failures),
                unit_path,
            )?;
            self.rollback_unit(reconcile_id, unit_path)?;
            let steps: Vec<WalStep> = self
                .planroom
                .wal_steps_for(reconcile_id)?
                .into_iter()
                .filter(|s| s.unit_path == unit_path)
                .collect();
            restored = self.restart_onto_restored_config(reconcile_id, &steps, |_, unit| {
                restored_ord(
                    restarts
                        .iter()
                        .position(|restart| restart.unit == unit)
                        .expect("a unit restored after rollback is one this leaf restarted"),
                )
            })?;
        }
        failures.extend(
            restored
                .iter()
                .filter_map(|restart| restart.failure_in(unit_path)),
        );
        let outcome = if !has_failures {
            UnitOutcome::Settled
        } else if rolled_back {
            UnitOutcome::RolledBack
        } else {
            UnitOutcome::Partial
        };
        let mut op_lines = glyph_lines(ops, &classes, rolled_back, round).into_iter();
        let glyphs = schedule
            .iter()
            .filter_map(|step| match *step {
                UnitStep::Glyph(_) => op_lines.next(),
                UnitStep::Restart(k) => restarts[k]
                    .class
                    .as_ref()
                    .map(|class| restart_line(&restarts[k].unit, class, round)),
            })
            .chain(restored.iter().map(RestoredRestart::line))
            .collect();
        Ok(UnitResult {
            unit_path: unit_path.to_vec(),
            glyphs,
            failures: failures
                .into_iter()
                .map(|mut f| {
                    f.rolled_back = rolled_back;
                    f
                })
                .collect(),
            outcome,
        })
    }

    fn enact_declared_restart(
        &self,
        reconcile_id: u64,
        ord: u64,
        unit: &str,
        service: &StepClass,
        unit_path: &[String],
        round: u32,
    ) -> Result<Option<StepClass>> {
        if matches!(service, StepClass::Failed(..)) {
            return Ok(None);
        }
        let steps = self.planroom.wal_steps_for(reconcile_id)?;
        let cancelled = crate::wal::cancelled_dones(&steps);
        let config_changed = steps.iter().any(|step| {
            step.unit_path == unit_path
                && step.action == WalAction::Apply
                && step.state == WalStepState::Done
                && step.changed == Some(true)
                && !cancelled.contains(&step.seq)
                && configured_unit(&step.op).as_deref() == Some(unit)
        });
        if !config_changed {
            return Ok(None);
        }
        let key = restart_key(unit);
        info!(unit = %unit, "restart onto changed config");
        self.progress.record(
            reconcile_id,
            EventLevel::Info,
            unit_path,
            &key,
            &format!("restart {unit}"),
        );
        let class = match self.journaled_restart(reconcile_id, ord, &key, unit, unit_path, |e| {
            step_failure(e, round)
        })? {
            Ok(()) => StepClass::Ok,
            Err(e) => {
                let class = classify(e);
                log_step_failure(&key, round, &class);
                self.record_failure(reconcile_id, unit_path, &key, &class);
                class
            }
        };
        Ok(Some(class))
    }

    fn journaled_restart(
        &self,
        reconcile_id: u64,
        ord: u64,
        key: &str,
        unit: &str,
        unit_path: &[String],
        failure_of: impl Fn(&EnactError) -> StepFailure,
    ) -> Result<crate::reconciler::EnactResult<()>> {
        let op = restart_op(unit);
        self.planroom.append_wal_step(
            reconcile_id,
            ord,
            key,
            WalAction::Restart,
            WalStepState::Intended,
            &op,
            Some(&Inverse::Nothing),
            None,
            unit_path,
        )?;
        let restarted = self.reconciler.restart_unit(unit);
        let state = match restarted {
            Ok(()) => WalStepState::Done,
            Err(_) => WalStepState::Failed,
        };
        self.planroom.append_wal_step_with_failure(
            reconcile_id,
            ord,
            key,
            WalAction::Restart,
            state,
            &op,
            Some(&Inverse::Nothing),
            Some(false),
            unit_path,
            restarted.as_ref().err().map(failure_of).as_ref(),
        )?;
        Ok(restarted)
    }

    fn restart_onto_restored_config(
        &self,
        reconcile_id: u64,
        steps: &[WalStep],
        ord_of: impl Fn(usize, &str) -> u64,
    ) -> Result<Vec<RestoredRestart>> {
        let mut restored = Vec::new();
        for (n, (unit_path, unit)) in restarts_onto_restored_config(steps).into_iter().enumerate() {
            let key = restored_restart_key(&unit);
            let restarted = self.journaled_restart(
                reconcile_id,
                ord_of(n, &unit),
                &key,
                &unit,
                &unit_path,
                |e| StepFailure {
                    class: StepFailureClass::Fatal,
                    round: 1,
                    reason: restored_restart_failure_message(&unit, e.reason()),
                },
            )?;
            let failure = match restarted {
                Ok(()) => {
                    info!(unit = %unit, "restart onto restored config");
                    self.progress.record(
                        reconcile_id,
                        EventLevel::Info,
                        &unit_path,
                        &key,
                        &format!("restart {unit} onto restored config"),
                    );
                    None
                }
                Err(EnactError::Fatal(reason)) | Err(EnactError::Retryable(reason)) => {
                    let message = restored_restart_failure_message(&unit, &reason);
                    error!(unit = %unit, reason = %reason, "restart onto restored config failed");
                    self.progress.record(
                        reconcile_id,
                        EventLevel::Error,
                        &unit_path,
                        &key,
                        &message,
                    );
                    Some(message)
                }
            };
            restored.push(RestoredRestart { unit, failure });
        }
        Ok(restored)
    }

    /// Route one op down exactly one of four branches, tried in this order — the
    /// order is the correctness argument, each earlier arm foreclosing a bug the
    /// later arms would otherwise cause (ADR 0034 §1–2):
    ///
    /// 1. **`Noop` → [`enact_one`] passthrough.** A `Noop` never participates in
    ///    crediting or claiming: it takes none of the arms below, so it can neither
    ///    be credited by a sibling nor seed `succeeded`. This arm comes first
    ///    because crediting a `Noop` would write a phantom `Done` shadowing the real
    ///    prior inverse still on record for that key — `enact_one`'s `Noop` arm
    ///    writes no WAL step precisely to keep that prior the latest (ADR 0020
    ///    inverse-loss).
    /// 2. **Shared pair already in `succeeded` → [`enact_credited`].** A sibling
    ///    already ran a real `apply` that put this `(key, cid)` on the host, so this
    ///    op writes the credited bracket (no host effect). Gating on `succeeded`
    ///    — not merely on being a shared candidate — is what makes a failed
    ///    first-declarer harmless: the pair never entered the set, so this arm is
    ///    skipped and the op falls through to a real apply rather than crediting a
    ///    phantom the host lacks (pre-dedup semantics, safe by reconciler
    ///    idempotence).
    /// 3. **Apt `Install` whose name is still in `batch_installed` →
    ///    [`enact_claimed`].** The batch pre-pass already made this package present,
    ///    so no per-unit `apply_apt` can observe the install (each would see
    ///    `changed = false`/`Inverse::Nothing`) and no unit would hold the real
    ///    inverse. The FIRST unit to reach the package `remove`s the name under the
    ///    mutex so only one claimer wins, and records the real
    ///    `Inverse::RemoveAptPackage` bracket without re-running apt. This arm must
    ///    precede the real-apply arm: reaching #4 for a batch-installed package
    ///    would record `Inverse::Nothing`, leaving no unit able to reverse the
    ///    batch install (the untracked-batch-install bug).
    /// 4. **Otherwise → real [`enact_one`], seeding `succeeded` on `Ok`.** The op
    ///    runs its reconciler `apply`; on an `Ok` class a shared op records its pair
    ///    so later declarers credit at arm #2. Arms #3 and #4 both seed `succeeded`
    ///    when shared, so a claim seeds the set exactly as a real apply would.
    ///
    /// A non-shared op is never credited (#2 and the seeding in #3/#4 are gated on
    /// `shared`). The `succeeded` mutex makes crediting first-success-wins under the
    /// worker pool (ADR 0034 §3); it only suppresses a *redundant*
    /// apply after a success, never coordinates two racing real applies (idempotent
    /// by construction). A later observer of a package whose name was already
    /// claimed (removed from `batch_installed`) falls through to arm #4 and honestly
    /// observes the package installed.
    #[allow(clippy::too_many_arguments)]
    fn enact_or_credit(
        &self,
        reconcile_id: u64,
        ord: u64,
        op: &GlyphOp,
        shared: bool,
        succeeded: &Mutex<std::collections::HashSet<(String, ContentId)>>,
        batch_installed: &Mutex<std::collections::HashSet<String>>,
        declarations: &DeclarationClaims,
        converge_claimed: &Mutex<std::collections::HashSet<String>>,
        prior: &[Outcome],
        unit_path: &[String],
        round: u32,
    ) -> Result<StepClass> {
        if let GlyphOp::Noop {
            glyph: Glyph::SystemdService { unit },
            ..
        } = op
        {
            let is_first_declarer =
                round > 1 || converge_claimed.lock().unwrap().insert(unit.clone());
            if !is_first_declarer {
                debug!(key = %op.key(), "noop; another unit converges this service");
                return Ok(StepClass::Ok);
            }
        }
        if let Some(reason) = declarations.unchanged_failure_of(op) {
            return self.fail_declaration(
                reconcile_id,
                ord,
                op,
                Inverse::Nothing,
                reason,
                unit_path,
                round,
            );
        }
        if matches!(op, GlyphOp::Noop { .. }) {
            return self.enact_one(reconcile_id, ord, op, prior, unit_path, round);
        }
        let pair = (op.key(), enacted_cid_of(op));
        if shared && succeeded.lock().unwrap().contains(&pair) {
            // NOTE: marked before the WAL write, not after. `enact_credited`'s
            // `Done` row folds as plain `Applied` until this fact exists, so a
            // poll landing between the two durable writes would misread a
            // credited op as real work (ADR 0034 §1).
            self.progress
                .mark_credited(reconcile_id, unit_path, &op.key());
            let class = self.enact_credited(reconcile_id, ord, op, unit_path)?;
            return Ok(class);
        }
        if let GlyphOp::Install {
            glyph: glyph @ Glyph::AptPackage { name },
            ..
        } = op
        {
            if batch_installed.lock().unwrap().remove(name) {
                let inverse = crate::reconciler::inverse_of(glyph);
                let class = self.enact_claimed(reconcile_id, ord, op, &inverse, unit_path)?;
                if shared && matches!(class, StepClass::Ok) {
                    succeeded.lock().unwrap().insert(pair);
                }
                return Ok(class);
            }
        }
        if let Some((path, result)) = declarations.result_of(op) {
            let claimed = declarations.claim(path);
            let class = match (result, claimed) {
                (DeclarationResult::Failed { reason }, claimed) => self.fail_declaration(
                    reconcile_id,
                    ord,
                    op,
                    claimed.unwrap_or(Inverse::Nothing),
                    reason,
                    unit_path,
                    round,
                )?,
                (_, Some(inverse)) => {
                    self.enact_claimed(reconcile_id, ord, op, &inverse, unit_path)?
                }
                (_, None) => self.enact_one(reconcile_id, ord, op, prior, unit_path, round)?,
            };
            if shared && matches!(class, StepClass::Ok) {
                succeeded.lock().unwrap().insert(pair);
            }
            return Ok(class);
        }
        let class = self.enact_one(reconcile_id, ord, op, prior, unit_path, round)?;
        if shared && matches!(class, StepClass::Ok) {
            succeeded.lock().unwrap().insert(pair);
        }
        Ok(class)
    }

    /// Record a shared op's bracket without touching the host — another unit
    /// already ran a real `apply` that succeeded for this `(key, cid)` this attempt
    /// ([`enact_or_credit`] gates on the success set). The bracket is byte-identical
    /// to the idempotent re-observation it replaces: `Intended` then `Done`,
    /// `changed = false`, `Inverse::Nothing`, under this unit's own `step_ord` and
    /// `unit_path`, no reconciler call. So a unit-scoped rollback of a crediting
    /// unit reverses `Inverse::Nothing` — zero host effect — and the applied-set
    /// fold is unchanged: only the enacting unit holds the real inverse and can undo
    /// the host change (ADR 0034 §1).
    fn enact_credited(
        &self,
        reconcile_id: u64,
        ord: u64,
        op: &GlyphOp,
        unit_path: &[String],
    ) -> Result<StepClass> {
        self.planroom.append_wal_step(
            reconcile_id,
            ord,
            &op.key(),
            WalAction::Apply,
            WalStepState::Intended,
            op,
            Some(&Inverse::Nothing),
            None,
            unit_path,
        )?;
        self.planroom.append_wal_step(
            reconcile_id,
            ord,
            &op.key(),
            WalAction::Apply,
            WalStepState::Done,
            op,
            Some(&Inverse::Nothing),
            Some(false),
            unit_path,
        )?;
        Ok(StepClass::Credited)
    }

    /// Record the bracket for an apt `Install` the batch pre-pass already
    /// installed this attempt, without re-running apt (ADR 0034 §2). The claim is
    /// as trustworthy as a real apply's receipt because it rests on the same dpkg
    /// probe `apply_apt` uses: `HostReconciler::prepare` confirmed the package
    /// absent before the batch and present after, the exact
    /// absent-before/present-after check a per-unit `apply_apt` runs to decide it
    /// changed the host. On that confirmed truth the bracket carries the real
    /// [`Inverse::RemoveAptPackage`] (from [`inverse_of`]) and `changed = true`,
    /// exactly the receipt a per-unit `apply_apt` would have captured had it done
    /// the install itself. Only the first unit to reach the package claims it
    /// ([`enact_or_credit`] removes the name from `batch_installed` under the
    /// mutex); the enacting bracket is what a unit-scoped rollback reverses to
    /// remove the batch-installed package, closing the gap where a successful batch
    /// left every per-unit apply observing `changed = false`/`Inverse::Nothing`
    /// and no unit holding the real inverse.
    ///
    /// [`inverse_of`]: crate::reconciler::inverse_of
    fn enact_claimed(
        &self,
        reconcile_id: u64,
        ord: u64,
        op: &GlyphOp,
        inverse: &Inverse,
        unit_path: &[String],
    ) -> Result<StepClass> {
        self.planroom.append_wal_step(
            reconcile_id,
            ord,
            &op.key(),
            WalAction::Apply,
            WalStepState::Intended,
            op,
            Some(inverse),
            None,
            unit_path,
        )?;
        self.planroom.append_wal_step(
            reconcile_id,
            ord,
            &op.key(),
            WalAction::Apply,
            WalStepState::Done,
            op,
            Some(inverse),
            Some(true),
            unit_path,
        )?;
        Ok(StepClass::Ok)
    }

    #[allow(clippy::too_many_arguments)]
    fn fail_declaration(
        &self,
        reconcile_id: u64,
        ord: u64,
        op: &GlyphOp,
        written: Inverse,
        reason: &str,
        unit_path: &[String],
        round: u32,
    ) -> Result<StepClass> {
        self.planroom.append_wal_step(
            reconcile_id,
            ord,
            &op.key(),
            WalAction::Apply,
            WalStepState::Intended,
            op,
            Some(&written),
            None,
            unit_path,
        )?;
        let unwritten = Outcome {
            op: op.clone(),
            cid: enacted_cid_of(op),
            inverse: written.clone(),
            changed: true,
        };
        let reason = match self.reconciler.reverse(&unwritten) {
            Ok(()) => reason.to_string(),
            Err(e) => format!(
                "{reason}; golemd also could not take the declaration back: {}",
                e.reason()
            ),
        };
        let refused = EnactError::Fatal(reason);
        self.planroom.append_wal_step_with_failure(
            reconcile_id,
            ord,
            &op.key(),
            WalAction::Apply,
            WalStepState::Failed,
            op,
            None,
            None,
            unit_path,
            Some(&step_failure(&refused, round)),
        )?;
        if written != Inverse::Nothing {
            self.reconciler
                .resync_user_declarations(std::slice::from_ref(op.glyph()));
        }
        let class = classify(refused);
        log_step_failure(&op.key(), round, &class);
        self.record_failure(reconcile_id, unit_path, &op.key(), &class);
        Ok(class)
    }

    /// Enact one op once and return its classified [`StepClass`]. `Noop` touches
    /// nothing and writes no step (so the prior `Done` and inverse stay the latest
    /// for that key — ADR 0020 subsumes `preserve_prior_inverses`). A `Replace`
    /// that [`replaces_in_place`] is a single `Apply` whose captured inverse
    /// restores the old — no window where the resource is absent; every other
    /// `Replace` and every `Remove` reverses the prior outcome first. A reconciler
    /// failure is returned as a `Failed` class (never `Err`); only planroom I/O
    /// bails with `?`.
    fn enact_one(
        &self,
        reconcile_id: u64,
        ord: u64,
        op: &GlyphOp,
        prior: &[Outcome],
        unit_path: &[String],
        round: u32,
    ) -> Result<StepClass> {
        match op {
            GlyphOp::Noop {
                glyph: Glyph::SystemdService { unit },
                ..
            } => self.enact_converge(reconcile_id, ord, op, unit, unit_path, round),
            GlyphOp::Noop { .. } => {
                debug!(key = %op.key(), "noop");
                Ok(StepClass::Ok)
            }
            GlyphOp::Install { cid, glyph } => {
                info!(key = %op.key(), "install");
                self.enact_apply(reconcile_id, ord, op, glyph, *cid, None, unit_path, round)
            }
            GlyphOp::Replace {
                old_cid,
                new_cid,
                glyph,
            } => {
                info!(key = %op.key(), "replace");
                if replaces_in_place(glyph) {
                    self.enact_apply(
                        reconcile_id,
                        ord,
                        op,
                        glyph,
                        *new_cid,
                        None,
                        unit_path,
                        round,
                    )
                } else {
                    let prior_outcome = self.prior_outcome(prior, &op.key(), *old_cid, glyph);
                    let reversed = self.enact_reverse(
                        reconcile_id,
                        ord,
                        op,
                        &prior_outcome,
                        unit_path,
                        round,
                    )?;
                    if let StepClass::Failed(..) = reversed {
                        return Ok(reversed);
                    }
                    self.enact_apply(
                        reconcile_id,
                        ord,
                        op,
                        glyph,
                        *new_cid,
                        None,
                        unit_path,
                        round,
                    )
                }
            }
            GlyphOp::Remove { cid, glyph } => {
                info!(key = %op.key(), "remove");
                let prior_outcome = self.prior_outcome(prior, &op.key(), *cid, glyph);
                self.enact_reverse(reconcile_id, ord, op, &prior_outcome, unit_path, round)
            }
        }
    }

    /// One bracketed `apply`: append `Intended`, call the reconciler **once**,
    /// then append `Done` with the captured inverse and `changed`, or `Failed`.
    /// The `Intended` write is committed before the reconciler runs, so a crash
    /// across the call leaves a recoverable trace (ADR 0020 §2). A reconciler
    /// failure returns its [`StepClass`] and logs immediately at the `Failed` arm
    /// (glyph key + reason only, never contents/secrets — ADR 0029 §2); it never
    /// aborts the loop. Only a planroom write bails with `?`.
    #[allow(clippy::too_many_arguments)]
    fn enact_apply(
        &self,
        reconcile_id: u64,
        ord: u64,
        op: &GlyphOp,
        glyph: &Glyph,
        cid: ContentId,
        intended_inverse: Option<&Inverse>,
        unit_path: &[String],
        round: u32,
    ) -> Result<StepClass> {
        self.planroom.append_wal_step(
            reconcile_id,
            ord,
            &op.key(),
            WalAction::Apply,
            WalStepState::Intended,
            op,
            intended_inverse,
            None,
            unit_path,
        )?;
        self.progress.record(
            reconcile_id,
            EventLevel::Info,
            unit_path,
            &op.key(),
            &format!("{} {}", action_tag_for(op), op.key()),
        );
        // NOTE: enact_apply is the one place holding this op's full progress
        // context (reconcile_id, unit_path, glyph key), so the cmd sink is built
        // here and captures it — each line records against the exact glyph that
        // produced it. Context rides the closure per call; the reconciler seam
        // stays glyph-only, with no reconcile-scoped state threaded through it.
        let key = op.key();
        let mut sink = |level: EventLevel, line: &str| {
            self.progress
                .record_kind(reconcile_id, level, EventKind::Cmd, unit_path, &key, line);
        };
        match self.reconciler.apply_streaming(glyph, cid, &mut sink) {
            Ok(outcome) => {
                self.planroom.append_wal_step(
                    reconcile_id,
                    ord,
                    &op.key(),
                    WalAction::Apply,
                    WalStepState::Done,
                    op,
                    Some(&outcome.inverse),
                    Some(outcome.changed),
                    unit_path,
                )?;
                Ok(StepClass::Ok)
            }
            Err(e) => {
                self.planroom.append_wal_step_with_failure(
                    reconcile_id,
                    ord,
                    &op.key(),
                    WalAction::Apply,
                    WalStepState::Failed,
                    op,
                    None,
                    None,
                    unit_path,
                    Some(&step_failure(&e, round)),
                )?;
                let class = classify(e);
                log_step_failure(&op.key(), round, &class);
                self.record_failure(reconcile_id, unit_path, &op.key(), &class);
                Ok(class)
            }
        }
    }

    fn enact_converge(
        &self,
        reconcile_id: u64,
        ord: u64,
        op: &GlyphOp,
        unit: &str,
        unit_path: &[String],
        round: u32,
    ) -> Result<StepClass> {
        let key = format!("converge:{unit}");
        let service_key = op.key();
        let mut sink = |level: EventLevel, line: &str| {
            self.progress.record_kind(
                reconcile_id,
                level,
                EventKind::Cmd,
                unit_path,
                &service_key,
                line,
            );
        };
        let converged = self.reconciler.converge_service(unit, &mut sink);
        if let Ok(false) = converged {
            debug!(key = %op.key(), "noop");
            return Ok(StepClass::Ok);
        }
        self.planroom.append_wal_step(
            reconcile_id,
            ord,
            &key,
            WalAction::Converge,
            WalStepState::Intended,
            op,
            Some(&Inverse::Nothing),
            None,
            unit_path,
        )?;
        let failure = converged.as_ref().err().map(|e| step_failure(e, round));
        let (state, class) = match converged {
            Ok(_) => {
                info!(key = %op.key(), "start");
                self.progress.record(
                    reconcile_id,
                    EventLevel::Info,
                    unit_path,
                    &service_key,
                    &format!("start {service_key}"),
                );
                (WalStepState::Done, StepClass::Started)
            }
            Err(e) => {
                let class = classify(e);
                log_step_failure(&service_key, round, &class);
                self.record_failure(reconcile_id, unit_path, &service_key, &class);
                (WalStepState::Failed, class)
            }
        };
        self.planroom.append_wal_step_with_failure(
            reconcile_id,
            ord,
            &key,
            WalAction::Converge,
            state,
            op,
            Some(&Inverse::Nothing),
            Some(false),
            unit_path,
            failure.as_ref(),
        )?;
        Ok(class)
    }

    /// One bracketed `reverse`: append `Intended` carrying the prior outcome's
    /// inverse (the state to restore), reverse **once**, then append
    /// `Done`/`Failed`. Same intent-before ordering, single call, and immediate
    /// Failed-arm logging as [`Foreman::enact_apply`].
    #[allow(clippy::too_many_arguments)]
    fn enact_reverse(
        &self,
        reconcile_id: u64,
        ord: u64,
        op: &GlyphOp,
        prior_outcome: &Outcome,
        unit_path: &[String],
        round: u32,
    ) -> Result<StepClass> {
        self.planroom.append_wal_step(
            reconcile_id,
            ord,
            &op.key(),
            WalAction::Reverse,
            WalStepState::Intended,
            op,
            Some(&prior_outcome.inverse),
            None,
            unit_path,
        )?;
        match self.reconciler.reverse(prior_outcome) {
            Ok(()) => {
                self.planroom.append_wal_step(
                    reconcile_id,
                    ord,
                    &op.key(),
                    WalAction::Reverse,
                    WalStepState::Done,
                    op,
                    Some(&prior_outcome.inverse),
                    Some(true),
                    unit_path,
                )?;
                Ok(StepClass::Ok)
            }
            Err(e) => {
                self.planroom.append_wal_step_with_failure(
                    reconcile_id,
                    ord,
                    &op.key(),
                    WalAction::Reverse,
                    WalStepState::Failed,
                    op,
                    None,
                    None,
                    unit_path,
                    Some(&step_failure(&e, round)),
                )?;
                let class = classify(e);
                log_step_failure(&op.key(), round, &class);
                self.record_failure(reconcile_id, unit_path, &op.key(), &class);
                Ok(class)
            }
        }
    }

    // NOTE: the reason string a failed op carries lives only in memory (ADR 0029
    // §1) — the WAL records that an op `Failed`, never why. This hands it to the
    // poll's event ring, mapping the retry class to a level a client renders: a
    // retryable failure is a `warn` (another round follows), a fatal one an
    // `error` (ADR 0033 §2).
    fn hold_unit(
        &self,
        reconcile_id: u64,
        next_ord: &AtomicU64,
        prior: &[Outcome],
        unit: &LeafUnit<'_>,
        reason: &str,
        converge_claimed: &Mutex<std::collections::HashSet<String>>,
    ) -> Result<UnitReport> {
        let ops = unit_diff(prior, unit);
        let base_ord = next_ord.fetch_add(ops.len() as u64, Ordering::SeqCst);
        for (offset, op) in ops.iter().enumerate() {
            let key = op.key();
            let held = StepFailure {
                class: StepFailureClass::Held,
                round: 1,
                reason: reason.to_string(),
            };
            for (state, failure) in [
                (WalStepState::Intended, None),
                (WalStepState::Failed, Some(&held)),
            ] {
                self.planroom.append_wal_step_with_failure(
                    reconcile_id,
                    base_ord + offset as u64,
                    &key,
                    WalAction::Apply,
                    state,
                    op,
                    None,
                    None,
                    &unit.path,
                    failure,
                )?;
            }
            warn!(glyph_key = %key, reason = %reason, "unit held; host value unresolved");
            self.progress
                .record(reconcile_id, EventLevel::Warn, &unit.path, &key, reason);
            if let GlyphOp::Noop {
                glyph: Glyph::SystemdService { unit: service },
                ..
            } = op
            {
                if converge_claimed.lock().unwrap().insert(service.clone()) {
                    self.enact_converge(
                        reconcile_id,
                        base_ord + offset as u64,
                        op,
                        service,
                        &unit.path,
                        1,
                    )?;
                }
            }
        }
        Ok(UnitReport {
            unit_path: unit.path.clone(),
            outcome: UnitOutcome::Partial,
            glyphs: ops
                .iter()
                .map(|op| GlyphLine {
                    glyph_key: op.key(),
                    action: glyph_action_of(op),
                    outcome: GlyphOutcome::Failed,
                    attempts: 1,
                    message: Some(reason.to_string()),
                })
                .collect(),
            failures: ops
                .iter()
                .map(|op| GlyphFailure {
                    glyph_key: op.key(),
                    unit_path: unit.path.clone(),
                    phase: FailPhase::Enact,
                    class: FailClassReport::Retryable,
                    attempts: 1,
                    message: reason.to_string(),
                    rolled_back: false,
                    details: None,
                })
                .collect(),
        })
    }

    fn record_failure(
        &self,
        reconcile_id: u64,
        unit_path: &[String],
        glyph_key: &str,
        class: &StepClass,
    ) {
        let (level, reason) = match class {
            StepClass::Failed(RetryClass::Retryable, m) => (EventLevel::Warn, m.clone()),
            StepClass::Failed(RetryClass::Fatal, m) => (EventLevel::Error, m.clone()),
            StepClass::Ok | StepClass::Credited | StepClass::Started => {
                (EventLevel::Info, String::new())
            }
        };
        self.progress
            .record(reconcile_id, level, unit_path, glyph_key, &reason);
    }

    /// The outcome whose inverse a `Reverse`/`Remove` step will consume. Normally
    /// the recorded applied outcome for this key; if none is found (the applied
    /// set does not know this glyph) it falls back to a synthesized inverse from
    /// the glyph itself, so a reverse always has something to restore.
    fn prior_outcome(
        &self,
        prior: &[Outcome],
        key: &str,
        cid: ContentId,
        glyph: &Glyph,
    ) -> Outcome {
        prior
            .iter()
            .find(|o| o.op.key() == key)
            .cloned()
            .unwrap_or(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: crate::reconciler::inverse_of(glyph),
                changed: true,
            })
    }

    /// After a successful enact, restart units whose backing files this attempt
    /// changed (ADR 0020 §5). A unit-directory `file` that was `Replace`d keeps
    /// the `systemdService` unit a `Noop` — the unit resource did not change, but
    /// its input did — so the running unit would otherwise never pick up the new
    /// config. Collect the distinct units mapped from this attempt's changed
    /// files ([`unit_for_config_file`]) and `restart_unit` each, appended as its
    /// own WAL steps under [`WalAction::Restart`] (keyed `restart:<unit>`, inverse
    /// `Nothing` — a restart of a running unit has no separate reversal; the
    /// unit's lifecycle stays owned by its `systemdService` step). The `Restart`
    /// action keeps these brackets out of the applied-state fold
    /// (`wal::applied_outcomes` folds only `Apply` steps) so a restart never
    /// registers its unit as applied — a service that failed to enact must still
    /// diff as an attempt next reconcile, never masked to `Noop` — and out of
    /// rollback ([`next_reversible`]); a crash mid-propagation re-runs the
    /// idempotent restart ([`Foreman::redrive_intended`]) rather than
    /// reversing it. Scoped to files golem itself wrote under unit directories, so
    /// it never restarts units for host-managed config golem did not touch. A
    /// changed file whose `Done` a later `Reversed` cancelled — a unit that applied
    /// its config then rolled back under `on_exhaust = rollback` — is excluded via
    /// [`crate::wal::cancelled_dones`], the same pairing the applied-set fold uses,
    /// so a rolled-back unit's service is never spuriously restarted (ADR 0029 §4).
    ///
    /// ADR 0036 adds a second, authored source over the same rows: the `notifies`
    /// union at a step's `unit_path` ([`notified_units`]), enacted as a
    /// reload-or-restart rather than a restart. [`merge_reloads`] folds the
    /// two into one coalesced set — restart wins where both name a unit — and both
    /// are journaled under [`RELOADS_SEGMENT`].
    ///
    /// The two sets treat a cancelled `Done` differently, deliberately. The
    /// structural pass drops it: a unit file rolled back was never really written,
    /// so nothing wants restarting. The notify pass keeps it: the rollback *did*
    /// rewrite the file, back to its prior contents, and the service still has to
    /// pick that up (ADR 0036 Consequences).
    ///
    /// Whichever source named it, a unit this attempt *removed* ([`removed_units`])
    /// is subtracted from the coalesced set before anything is journaled: there is
    /// no unit left to poke, so the step would only ever report `Unit not found`
    /// and turn a clean teardown `partial`. The subtraction is an `Info` progress
    /// event rather than a silent drop, and [`predicted_reloads`] applies the same
    /// rule so a plan and its apply still render the same reload lines.
    ///
    /// Returns the `<reloads>` [`UnitReport`] the enacted set earns — the same
    /// group `projection::rebuild_report` folds back out of these rows — so a
    /// failed reload reaches the operator instead of being swallowed, and the live
    /// report and the reattach-rebuilt one carry the same units.
    fn propagate_config(&self, reconcile_id: u64, desired: &Scroll) -> Result<Option<UnitReport>> {
        let steps = self.planroom.wal_steps_for(reconcile_id)?;
        let cancelled = crate::wal::cancelled_dones(&steps);
        let notifies_by_path = desired.notifies_by_path();
        let handled_in_unit = declared_services_by_leaf(desired);
        let mut structural: Vec<(String, String)> = Vec::new();
        let mut notified: Vec<(String, String)> = Vec::new();
        for step in &steps {
            if step.state != WalStepState::Done || step.changed != Some(true) {
                continue;
            }
            if !cancelled.contains(&step.seq) {
                if let Some(unit) = changed_file_path(&step.op)
                    .and_then(|path| unit_for_config_file(&path))
                    .filter(|unit| {
                        !handled_in_unit.contains(&(step.unit_path.clone(), unit.clone()))
                    })
                {
                    structural.push((unit, step.glyph_key.clone()));
                }
            }
            for unit in notified_units(&notifies_by_path, &step.unit_path) {
                notified.push((unit, step.glyph_key.clone()));
            }
        }
        let gone = removed_units(&steps, &cancelled);
        let (reloads, skipped): (Vec<_>, Vec<_>) = merge_reloads(structural, notified)
            .into_iter()
            .partition(|reload| !gone.contains(&reload.unit));
        let unit_path = [self.host.clone(), RELOADS_SEGMENT.to_string()];
        for reload in &skipped {
            info!(
                unit = %reload.unit,
                kind = ?reload.kind,
                "reload step skipped; this reconcile removed the unit"
            );
            self.progress.record(
                reconcile_id,
                EventLevel::Info,
                &unit_path,
                &reload.unit,
                &format!("skip {}: removed by this reconcile", reload.unit),
            );
        }
        if reloads.is_empty() {
            return Ok(None);
        }
        let ord = steps
            .iter()
            .map(|s| s.step_ord)
            .max()
            .map(|m| m + 1)
            .unwrap_or(0);
        let mut lines: Vec<GlyphLine> = Vec::new();
        let mut failures: Vec<GlyphFailure> = Vec::new();
        for (n, reload) in reloads.into_iter().enumerate() {
            let (action, key) = match reload.kind {
                ReloadKind::Restart => (WalAction::Restart, restart_key(&reload.unit)),
                ReloadKind::ReloadOrRestart => {
                    (WalAction::Reload, format!("reload:{}", reload.unit))
                }
            };
            let glyph = Glyph::SystemdService {
                unit: reload.unit.clone(),
            };
            let cid = scroll_format::content_id_of_glyph(&glyph);
            let op = GlyphOp::Noop { cid, glyph };
            let step_ord = ord + n as u64;
            self.planroom.append_wal_step(
                reconcile_id,
                step_ord,
                &key,
                action,
                WalStepState::Intended,
                &op,
                Some(&Inverse::Nothing),
                None,
                &unit_path,
            )?;
            let enacted = match reload.kind {
                ReloadKind::Restart => self.reconciler.restart_unit(&reload.unit),
                ReloadKind::ReloadOrRestart => self.reconciler.try_reload_or_restart(&reload.unit),
            };
            let reason = match &enacted {
                Ok(()) => None,
                Err(EnactError::Fatal(m)) | Err(EnactError::Retryable(m)) => Some(m.clone()),
            };
            let state = match &enacted {
                Ok(()) => WalStepState::Done,
                Err(_) => WalStepState::Failed,
            };
            self.planroom.append_wal_step_with_failure(
                reconcile_id,
                step_ord,
                &key,
                action,
                state,
                &op,
                Some(&Inverse::Nothing),
                Some(false),
                &unit_path,
                reason
                    .as_ref()
                    .map(|reason| StepFailure {
                        class: StepFailureClass::Fatal,
                        round: 1,
                        reason: reason.clone(),
                    })
                    .as_ref(),
            )?;
            lines.push(GlyphLine {
                glyph_key: key.clone(),
                action: reload_glyph_action(reload.kind),
                outcome: match reason {
                    None => GlyphOutcome::Applied,
                    Some(_) => GlyphOutcome::Failed,
                },
                attempts: 1,
                message: reason.clone(),
            });
            if let Some(reason) = reason {
                warn!(
                    unit = %reload.unit,
                    kind = ?reload.kind,
                    reason = %reason,
                    "reload step failed; the unit is still running its previous configuration"
                );
                failures.push(GlyphFailure {
                    glyph_key: key,
                    unit_path: unit_path.to_vec(),
                    phase: FailPhase::Enact,
                    class: FailClassReport::Fatal,
                    attempts: 1,
                    message: reason,
                    rolled_back: false,
                    details: None,
                });
            }
        }
        Ok(Some(UnitReport {
            unit_path: unit_path.to_vec(),
            outcome: if failures.is_empty() {
                UnitOutcome::Settled
            } else {
                UnitOutcome::Partial
            },
            glyphs: lines,
            failures,
        }))
    }

    /// Close a successful attempt: mark it `Committed`, refresh the applied-state
    /// cache from the WAL fold, and read back the `Reconcile` revision that
    /// committing this attempt now projects. Nothing is appended — marking the
    /// attempt `Committed` *is* what makes the revision exist
    /// (`wal::projected_revisions`), so its outcomes are the same fold as the
    /// cache. History and the applied set agree because both come from the one log.
    fn settle(&self, reconcile_id: u64, desired: &SelectedScroll) -> Result<Revision> {
        self.planroom
            .set_attempt_phase(reconcile_id, AttemptPhase::Committed)?;
        let outcomes = applied_outcomes(&self.planroom.wal_steps()?);
        self.planroom.put_applied_state(&AppliedState {
            scroll_content_id: desired.content_id,
            scroll: desired.scroll.clone(),
            outcomes,
        })?;
        let revision = self
            .planroom
            .revision(
                self.planroom
                    .latest_revision_id()?
                    .expect("a committed attempt projects a revision"),
            )
            .map(|rev| rev.expect("the latest revision id resolves"))?;
        Ok(revision)
    }

    /// Rewrite the `applied_state` cache row from the current WAL fold, reusing
    /// the last cached scroll for the fields the WAL does not carry. Called after
    /// a rollback and after recovery so the cache tracks the authoritative log;
    /// does nothing when there is neither a prior cache nor any applied outcome.
    fn cache_applied_state(&self) -> Result<()> {
        let outcomes = applied_outcomes(&self.planroom.wal_steps()?);
        let prior = self.planroom.applied_state()?;
        if prior.is_none() && outcomes.is_empty() {
            return Ok(());
        }
        let scroll = prior
            .map(|a| a.scroll)
            .unwrap_or_else(|| empty_scroll(&self.host));
        self.planroom.put_applied_state(&AppliedState {
            scroll_content_id: scroll_format::content_id(&scroll),
            scroll,
            outcomes,
        })
    }

    /// Undo every still-applied step of an attempt, latest first, marking each
    /// `Reversed`. Resumable and idempotent: it re-reads the WAL each iteration
    /// and [`next_reversible`] only returns a `Done` step not already `Reversed`,
    /// so a rollback interrupted by a crash continues from where the log stopped
    /// and never reverses a step twice (ADR 0020 §3). Each step is undone by
    /// [`Foreman::reverse_target`].
    fn rollback_attempt(&self, reconcile_id: u64) -> Result<()> {
        self.planroom
            .set_attempt_phase(reconcile_id, AttemptPhase::RollingBack)?;
        let mut reversed = Vec::new();
        loop {
            let steps = self.planroom.wal_steps_for(reconcile_id)?;
            let Some(target) = next_reversible(&steps) else {
                break;
            };
            self.reverse_target(reconcile_id, target)?;
            reversed.push(target.op.glyph().clone());
        }
        self.resync_after_rollback(&reversed);
        Ok(())
    }

    /// Undo one still-applied step and mark it `Reversed`. Reversing an `Apply`
    /// runs `reverse`; reversing a `Reverse` re-`apply`s, restoring the old
    /// version. [`next_reversible`] never yields a [`WalAction::Restart`] step, so
    /// that arm is unreachable — a restart has no reversal. A failed undo is
    /// logged and the step is still marked `Reversed`; the reconcilers are
    /// idempotent, so a re-drive on the next recovery converges (ADR 0020 §3).
    fn reverse_target(&self, reconcile_id: u64, target: &WalStep) -> Result<()> {
        let cid = applied_cid_of(&target.op, target.action);
        let outcome = Outcome {
            op: target.op.clone(),
            cid,
            inverse: target.inverse.clone().unwrap_or(Inverse::Nothing),
            changed: target.changed.unwrap_or(false),
        };
        let undone = match target.action {
            WalAction::Apply => self.reconciler.reverse(&outcome),
            WalAction::Reverse => self.reconciler.apply(target.op.glyph(), cid).map(|_| ()),
            WalAction::Restart | WalAction::Reload | WalAction::Converge | WalAction::Rollback => {
                unreachable!("a Restart, Reload, Converge, or Rollback step is never reversible")
            }
        };
        if let Err(e) = undone {
            warn!(glyph_key = %target.glyph_key, phase = "reverse", ?e, "rollback step failed");
        }
        self.planroom.append_wal_step(
            reconcile_id,
            target.step_ord,
            &target.glyph_key,
            target.action,
            WalStepState::Reversed,
            &target.op,
            target.inverse.as_ref(),
            target.changed,
            &target.unit_path,
        )?;
        Ok(())
    }

    fn journal_rollback_decision(
        &self,
        reconcile_id: u64,
        ord: u64,
        cause: GlyphOp,
        unit_path: &[String],
    ) -> Result<()> {
        self.planroom.append_wal_step(
            reconcile_id,
            ord,
            &rollback_key(unit_path),
            WalAction::Rollback,
            WalStepState::Done,
            &cause,
            Some(&Inverse::Nothing),
            Some(false),
            unit_path,
        )?;
        Ok(())
    }

    /// [`Foreman::rollback_attempt`] restricted to one leaf unit's steps (ADR 0029
    /// §4). The LIFO reversal is identical; the `next_reversible` search runs over
    /// only the steps whose `unit_path` equals this unit's, so a sibling unit's
    /// applied glyphs are never in the set and stay committed. This is the
    /// deliberate per-unit `on_exhaust = rollback`; whole-attempt crash recovery
    /// still uses the unscoped [`Foreman::rollback_attempt`].
    ///
    /// The `unit_path` filter is also the isolation boundary under parallel enact
    /// (ADR 0034 §3): with sibling units enacting concurrently, the WAL this reads
    /// may hold a sibling's in-flight brackets — interleaved by `seq`, not grouped.
    /// Scoping the search to this unit's path is what keeps a rolling-back unit from
    /// reversing a sibling's still-committing steps.
    fn rollback_unit(&self, reconcile_id: u64, unit_path: &[String]) -> Result<()> {
        let mut reversed = Vec::new();
        loop {
            let steps = self.planroom.wal_steps_for(reconcile_id)?;
            let scoped: Vec<WalStep> = steps
                .into_iter()
                .filter(|s| s.unit_path == unit_path)
                .collect();
            let Some(target) = next_reversible(&scoped).cloned() else {
                break;
            };
            self.reverse_target(reconcile_id, &target)?;
            reversed.push(target.op.glyph().clone());
        }
        self.resync_after_rollback(&reversed);
        Ok(())
    }

    fn resync_after_rollback(&self, reversed: &[Glyph]) {
        if !reversed.is_empty() {
            self.reconciler.resync_user_declarations(reversed);
        }
    }

    /// Settle any interrupted attempt, under the write lock. Called once at
    /// startup (from [`Foreman::new`]) and again by [`Foreman::run_reconcile`] before
    /// each manifest, so recovery is always a precondition of ingest.
    pub fn recover(&self) -> Result<()> {
        let _w = self.write_guard();
        self.recover_locked()
    }

    /// The recovery algorithm (ADR 0020 §3), assuming the write lock is held. A
    /// settled latest attempt needs nothing but a cache refresh. An unsettled one
    /// died mid-flight: re-drive its incomplete `Intended` steps
    /// ([`Foreman::redrive_intended`]), roll the attempt back
    /// ([`Foreman::rollback_attempt`]) so the node returns to its last committed
    /// applied set, mark it `RolledBack`, and rebuild the cache. A rollback
    /// already in progress resumes rather than restarts, because
    /// `rollback_attempt` skips already-`Reversed` steps.
    fn recover_locked(&self) -> Result<()> {
        let Some(attempt) = self.planroom.latest_attempt()? else {
            return Ok(());
        };
        if attempt.phase.is_settled() {
            return self.cache_applied_state();
        }
        self.redrive_intended(&attempt)?;
        self.rollback_attempt(attempt.reconcile_id)?;
        let steps = self.planroom.wal_steps_for(attempt.reconcile_id)?;
        let next_ord = steps.iter().map(|s| s.step_ord + 1).max().unwrap_or(0);
        self.restart_onto_restored_config(attempt.reconcile_id, &steps, |n, _| {
            next_ord + n as u64
        })?;
        self.planroom
            .set_attempt_phase(attempt.reconcile_id, AttemptPhase::RolledBack)?;
        self.cache_applied_state()
    }

    /// Resolve every `Intended` step of an interrupted attempt that has no
    /// terminal row — the steps golem crashed across, where the side effect may
    /// or may not have happened. Re-run each idempotently (`apply` re-`apply`s and
    /// re-captures the inverse; `reverse` re-reverses; a [`WalAction::Restart`]
    /// re-runs the idempotent restart) and record the result as the step's
    /// `Done`/`Failed`, so rollback afterward sees a consistent log. Safe because
    /// every reconciler observes host state first, so re-running converges whether
    /// or not the interrupted call took effect (ADR 0020 §3).
    fn redrive_intended(&self, attempt: &ReconcileAttempt) -> Result<()> {
        let steps = self.planroom.wal_steps_for(attempt.reconcile_id)?;
        for step in &steps {
            if step.state != WalStepState::Intended || has_terminal(&steps, step) {
                continue;
            }
            let redriven = match step.action {
                WalAction::Apply => {
                    let cid = applied_cid_of(&step.op, WalAction::Apply);
                    self.reconciler.apply(step.op.glyph(), cid).map(Some)
                }
                WalAction::Reverse => {
                    let outcome = Outcome {
                        op: step.op.clone(),
                        cid: applied_cid_of(&step.op, WalAction::Reverse),
                        inverse: step.inverse.clone().unwrap_or(Inverse::Nothing),
                        changed: step.changed.unwrap_or(true),
                    };
                    self.reconciler.reverse(&outcome).map(|_| None)
                }
                WalAction::Restart if is_in_unit_restart(step) => Err(EnactError::Fatal(
                    "interrupted; recovery rolls the unit back instead".to_string(),
                )),
                WalAction::Restart => match step.op.glyph() {
                    Glyph::SystemdService { unit } => {
                        self.reconciler.restart_unit(unit).map(|_| None)
                    }
                    _ => Ok(None),
                },
                WalAction::Reload => match step.op.glyph() {
                    Glyph::SystemdService { unit } => {
                        self.reconciler.try_reload_or_restart(unit).map(|_| None)
                    }
                    _ => Ok(None),
                },
                WalAction::Rollback => Ok(None),
                WalAction::Converge => match step.op.glyph() {
                    Glyph::SystemdService { unit } => {
                        let mut discard = |_: EventLevel, _: &str| {};
                        self.reconciler
                            .converge_service(unit, &mut discard)
                            .map(|_| None)
                    }
                    _ => Ok(None),
                },
            };
            match redriven {
                Ok(outcome) => {
                    let (inverse, changed) = match step.action {
                        WalAction::Apply => {
                            let o = outcome.expect("apply returns an outcome");
                            match &step.inverse {
                                Some(claimed) if !o.changed && *claimed != Inverse::Nothing => {
                                    (claimed.clone(), true)
                                }
                                _ => (o.inverse, o.changed),
                            }
                        }
                        WalAction::Reverse => {
                            (step.inverse.clone().unwrap_or(Inverse::Nothing), true)
                        }
                        WalAction::Restart
                        | WalAction::Reload
                        | WalAction::Converge
                        | WalAction::Rollback => (Inverse::Nothing, false),
                    };
                    self.planroom.append_wal_step(
                        attempt.reconcile_id,
                        step.step_ord,
                        &step.glyph_key,
                        step.action,
                        WalStepState::Done,
                        &step.op,
                        Some(&inverse),
                        Some(changed),
                        &step.unit_path,
                    )?;
                }
                Err(e) => {
                    self.planroom.append_wal_step_with_failure(
                        attempt.reconcile_id,
                        step.step_ord,
                        &step.glyph_key,
                        step.action,
                        WalStepState::Failed,
                        &step.op,
                        None,
                        None,
                        &step.unit_path,
                        Some(&step_failure(&e, 1)),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// The currently-applied state, with `outcomes` always the live WAL fold —
    /// the cache row supplies only the scroll and its content id. So a caller sees
    /// the authoritative applied set even if the cache row lags. `None` only when
    /// nothing has ever been applied and no cache exists.
    pub fn applied_state(&self) -> Result<Option<AppliedState>> {
        let outcomes = applied_outcomes(&self.planroom.wal_steps()?);
        match self.planroom.applied_state()? {
            Some(cached) => Ok(Some(AppliedState { outcomes, ..cached })),
            None if outcomes.is_empty() => Ok(None),
            None => Ok(Some(AppliedState {
                scroll_content_id: scroll_format::content_id(&empty_scroll(&self.host)),
                scroll: empty_scroll(&self.host),
                outcomes,
            })),
        }
    }

    pub fn revisions(&self) -> Result<Vec<Revision>> {
        self.planroom.revisions()
    }

    pub fn revision(&self, id: u64) -> Result<Option<Revision>> {
        self.planroom.revision(id)
    }

    pub fn latest_revision_id(&self) -> Result<Option<u64>> {
        self.planroom.latest_revision_id()
    }

    pub fn latest_reconcile_id(&self) -> Result<Option<u64>> {
        Ok(self.planroom.latest_attempt()?.map(|a| a.reconcile_id))
    }

    /// The read model for one poll (ADR 0033 §2). Assembles the projection from
    /// the durable WAL rows (`wal_steps_for`) and the best-effort in-memory ring
    /// (events + retry countdowns), attaching the cached `ReconcileReport` only
    /// once the attempt has settled. Takes **no** write lock: every read here is
    /// a `PlanRoom` query on its own short-lived connection mutex, so a poll
    /// never blocks on — nor delays — the running reconcile, and observes each
    /// WAL bracket as soon as it commits (ADR 0033 §2, concurrency stance).
    pub fn progress_projection(
        &self,
        reconcile_id: u64,
        after: u64,
    ) -> Result<Option<crate::projection::ReconcileProgress>> {
        let Some(attempt) = self
            .planroom
            .attempts()?
            .into_iter()
            .find(|a| a.reconcile_id == reconcile_id)
        else {
            return Ok(None);
        };
        let steps = self.planroom.wal_steps_for(reconcile_id)?;
        let events = self.progress.events_after(reconcile_id, after);
        let retries = self.progress.retries(reconcile_id);
        let credit = self.progress.credit(reconcile_id);
        let report = if attempt.phase.is_settled() {
            let cached = self.reports.lock().unwrap().get(&reconcile_id).cloned();
            match cached {
                Some(report) => Some(report),
                None => self.rebuild_report(&attempt)?,
            }
        } else {
            None
        };
        let mut proj =
            crate::projection::project(&attempt, &steps, events, report, &retries, &credit);
        proj.cursor = proj.cursor.max(after);
        Ok(Some(proj))
    }

    /// Rebuild a settled attempt's report from durable state when the in-memory
    /// cache has lost it — the reattach path after a daemon restart (ADR 0033 §2,
    /// "report present once settled"). A committed attempt's report is folded from
    /// its WAL rows plus the revision it projected (`revision_for_attempt`); the
    /// degraded fields (empty failure messages, no forensics `details`,
    /// WAL-derived round counts) are documented at `projection::rebuild_report`.
    /// The rebuilt report is cached so a second poll hits the cache. A
    /// `RolledBack` attempt (a whole-attempt recovery rollback) never produced a
    /// report and projects no revision, so there is nothing durable to rebuild —
    /// it degrades to `None`.
    fn rebuild_report(&self, attempt: &ReconcileAttempt) -> Result<Option<ReconcileReport>> {
        let attempts = self.planroom.attempts()?;
        let steps = self.planroom.wal_steps()?;
        let Some(revision) =
            crate::wal::revision_for_attempt(&attempts, &steps, attempt.reconcile_id)
        else {
            return Ok(None);
        };
        let report = crate::projection::rebuild_report(attempt, &steps, revision);
        self.reports
            .lock()
            .unwrap()
            .insert(attempt.reconcile_id, report.clone());
        Ok(Some(report))
    }
}

/// Why a host-probing plan (`?against_host=true`) could not be trusted as a
/// snapshot — the three ways [`write_activity_snapshot`](Foreman::write_activity_snapshot)
/// and [`observe_against_host`](Foreman::observe_against_host) can refuse a
/// read, each true of something different and each worded to say only that
/// (2026-08-11 snapshot-recheck review, finding 5). None of the three proves
/// a specific apply is running *right now* except `LockHeld`; `message()`
/// never claims more than each variant actually knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostBusyReason {
    /// `try_activity_read_guard` found the write lock held by a writer. The
    /// one case where "golem is writing to this host right now" is literally
    /// true — a writer holds the lock only for the duration of its own write.
    LockHeld,
    /// The lock was free, but the latest attempt in the journal has not
    /// settled. This is *not* proof a write is in flight: `run_reconcile` can
    /// return early (an internal failure, a panic outside the reconciler
    /// port) leaving the attempt terminally `Enacting` with no writer alive
    /// at all, and `ingest` gates on settlement before it will recover one —
    /// so this state can persist, reachable and permanent, until the daemon
    /// restarts. All this variant actually knows is what the journal shows:
    /// an unfinished write, not a current one.
    AttemptUnsettled { reconcile_id: u64 },
    /// Both snapshots individually found the lock free and the attempt
    /// settled, but the two disagreed — the reconcile id moved, or its phase
    /// changed — so an apply started and finished entirely inside the read's
    /// own window, invisible to either snapshot in isolation.
    ActivityMoved,
}

impl HostBusyReason {
    fn message(self) -> String {
        match self {
            HostBusyReason::LockHeld => {
                "golem is writing to this host right now, so the read could not be trusted as a snapshot. A journal-only `golemctl plan` (without `--against-host`) still works.".to_string()
            }
            HostBusyReason::AttemptUnsettled { reconcile_id } => {
                format!("golem's journal shows reconcile {reconcile_id} has not settled, so the read could not be trusted as a snapshot. If nothing is actively enacting it, only restarting golemd on this host will clear it — a journal-only `golemctl plan` (without `--against-host`) still works meanwhile.")
            }
            HostBusyReason::ActivityMoved => {
                "golem wrote to this host while the read was in progress, so the read could not be trusted as a snapshot. A journal-only `golemctl plan` (without `--against-host`) still works.".to_string()
            }
        }
    }
}

/// A typed write-path failure the HTTP surface maps to a structured
/// `{ kind, message }` body (ADR 0029 §5). `WalUnreadable` and
/// `ManifestUndecodable` carry actionable messages instead of leaking a raw
/// rusqlite/postcard internal; `Internal` wraps anything else.
#[derive(Debug)]
pub enum ForemanError {
    WalUnreadable {
        detail: String,
    },
    ManifestUndecodable {
        detail: String,
    },
    ReconcileInProgress {
        reconcile_id: u64,
    },
    /// A host-probing plan (`?against_host=true`) could not be trusted as a
    /// snapshot, for one of [`HostBusyReason`]'s three reasons. Distinct from
    /// `ReconcileInProgress`, whose advice — poll the running attempt instead
    /// of re-applying — answers a different question than the one a plan
    /// asked. Maps to the same `409` (ADR 0058 refined further); `kind()`
    /// stays `"host-busy"` regardless of which reason fired, so the wire
    /// contract does not move — only `message()` varies by reason.
    HostBusy(HostBusyReason),
    Internal(anyhow::Error),
}

impl ForemanError {
    pub fn kind(&self) -> &'static str {
        match self {
            ForemanError::WalUnreadable { .. } => "wal-unreadable",
            ForemanError::ManifestUndecodable { .. } => "manifest-undecodable",
            ForemanError::ReconcileInProgress { .. } => "reconcile-in-progress",
            ForemanError::HostBusy(_) => "host-busy",
            ForemanError::Internal(_) => "internal",
        }
    }

    pub fn message(&self) -> String {
        match self {
            ForemanError::WalUnreadable { .. } => {
                "golemd couldn't read its write-ahead log; it may be from an incompatible golemd version. Run `fleet reset` on this host to start from a clean state.".to_string()
            }
            ForemanError::ManifestUndecodable { detail } => {
                format!("golemd couldn't decode the manifest: {detail}")
            }
            ForemanError::ReconcileInProgress { reconcile_id } => {
                format!("a reconcile ({reconcile_id}) is already running on this host; poll it instead of re-applying")
            }
            ForemanError::HostBusy(reason) => reason.message(),
            ForemanError::Internal(e) => format!("{e:#}"),
        }
    }
}

impl std::fmt::Display for ForemanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ForemanError {}

struct PollFinding {
    work: Option<Vec<Pick>>,
    held_units: Vec<Vec<String>>,
    listings: TagListings,
}

/// The `Remove` ops of one or more vanished units that share a surviving-ancestor
/// `unit_path`, enacted together as one unit under that ancestor's `policy_chain`
/// (ADR 0031 §4). The chain borrows from the desired scroll for the duration of
/// the reconcile.
struct RemoveGroup<'a> {
    unit_path: Vec<String>,
    ops: Vec<GlyphOp>,
    policy_chain: Vec<&'a scroll_format::Policy>,
}

/// A per-op mask over `unit_ops`, source order preserved: `true` marks an op
/// whose `(key, cid)` pair is declared by more than one op across the plan — a
/// crediting *candidate*, for `Install`/`Replace`/`Remove` ops. It does not
/// decide who enacts; that is settled at runtime against the attempt's success
/// set (ADR 0034 §1). The first candidate to reach its op runs the real `apply`
/// and, only on success, records the pair so later candidates for the same pair
/// credit (`enact_credited`) instead of re-running. A candidate whose earlier
/// sibling *failed* the real apply finds the pair absent and applies for real
/// itself — pre-dedup retry semantics, safe by reconciler idempotence. A pair
/// declared by exactly one op is never a candidate (mask `false`) and always
/// enacts. `Noop` pairs are counted here like any other but never read as
/// candidates: `enact_or_credit` routes every `Noop` straight to `enact_one`
/// before consulting this mask, so a duplicated `Noop` pair is `true` but inert.
/// Only `(key, cid)` identity is shared — the same key with a divergent cid is
/// NOT shared and remains silent last-wins on the host (ADR 0034 §1, a recorded
/// wart to surface, not resolve here).
fn shared_pairs(unit_ops: &[Vec<GlyphOp>]) -> Vec<Vec<bool>> {
    let mut counts: std::collections::HashMap<(String, ContentId), u32> =
        std::collections::HashMap::new();
    for ops in unit_ops {
        for op in ops {
            *counts.entry((op.key(), enacted_cid_of(op))).or_insert(0) += 1;
        }
    }
    unit_ops
        .iter()
        .map(|ops| {
            ops.iter()
                .map(|op| counts[&(op.key(), enacted_cid_of(op))] > 1)
                .collect()
        })
        .collect()
}

/// Per-op, source order preserved: `Some(owner_path)` when this op is a shared
/// *duplicate* — its `(key, cid)` is declared by an earlier op in the plan and
/// this op is NOT that first declarer — carrying the first declarer's `unit_path`
/// as `owner`; `None` for a first declarer or a singleton. This is the projection
/// view of dedup (ADR 0034 §1): the first declarer renders as real work, later
/// declarers as shared context crediting it. It complements [`shared_pairs`]
/// (which marks every candidate, first declarer included, for the crediting
/// decision) — here only the followers are named, and by whom. Ops are visited in
/// the same source order [`shared_pairs`] counts them, so "first" is the first
/// `(unit_idx, op_idx)` to reach a pair.
fn shared_owners(
    unit_ops: &[Vec<GlyphOp>],
    unit_paths: &[&[String]],
) -> Vec<Vec<Option<Vec<String>>>> {
    let mut first: std::collections::HashMap<(String, ContentId), Vec<String>> =
        std::collections::HashMap::new();
    unit_ops
        .iter()
        .enumerate()
        .map(|(unit_idx, ops)| {
            ops.iter()
                .map(|op| {
                    let pair = (op.key(), enacted_cid_of(op));
                    match first.get(&pair) {
                        Some(owner) => Some(owner.clone()),
                        None => {
                            first.insert(pair, unit_paths[unit_idx].to_vec());
                            None
                        }
                    }
                })
                .collect()
        })
        .collect()
}

fn unit_diff(prior: &[Outcome], unit: &LeafUnit<'_>) -> Vec<GlyphOp> {
    plan(prior, &leaf_as_scroll(unit))
        .into_iter()
        .filter(|o| !matches!(o, GlyphOp::Remove { .. }))
        .collect()
}

fn image_pick(pick: &Pick) -> ImagePick {
    ImagePick {
        unit_path: pick.unit_path.clone(),
        image: pick.image.clone(),
        range: pick.range.clone(),
        tag: pick.tag.clone(),
        pushed: pick.pushed.clone(),
    }
}

fn planned_pick(pick: &Pick) -> PlannedPick {
    PlannedPick {
        unit_path: pick.unit_path.clone(),
        image: pick.image.clone(),
        range: pick.range.clone(),
        tag: pick.tag.clone(),
    }
}

fn enacted_cid_of(op: &GlyphOp) -> ContentId {
    match op {
        GlyphOp::Install { cid, .. } | GlyphOp::Noop { cid, .. } | GlyphOp::Remove { cid, .. } => {
            *cid
        }
        GlyphOp::Replace { new_cid, .. } => *new_cid,
    }
}

/// A leaf unit flattened into a leaf `Scroll` so [`plan`] can diff its glyphs
/// against the whole prior applied set. The diff naturally yields Installs and
/// Replaces for this unit's glyphs; the caller filters out Removes (which the
/// whole-scroll vanished-removes pass owns — Resolution 1).
fn leaf_as_scroll(unit: &LeafUnit<'_>) -> Scroll {
    Scroll {
        name: unit.path.last().cloned().unwrap_or_default(),
        policy: None,
        notifies: unit.notifies.clone(),
        poll_secs: unit.poll_secs,
        contents: Contents::Glyphs(unit.glyphs.to_vec()),
    }
}

/// Every node path in the new scroll tree: each leaf unit's path plus all its
/// prefixes (so interior branch and root paths are included). The set the
/// vanished-removes pass matches a recorded path's longest surviving prefix
/// against (ADR 0031 §4).
fn node_paths(desired: &Scroll, units: &[LeafUnit<'_>]) -> Vec<Vec<String>> {
    let mut nodes: Vec<Vec<String>> = vec![vec![desired.name.clone()]];
    for unit in units {
        for len in 1..=unit.path.len() {
            let prefix = unit.path[..len].to_vec();
            if !nodes.contains(&prefix) {
                nodes.push(prefix);
            }
        }
    }
    nodes
}

/// The longest prefix of a recorded `unit_path` that still exists as a node in
/// the new tree — the nearest surviving ancestor (ADR 0031 §4). `None` when the
/// recorded path is empty (a Plan-1 host-root placeholder), so the caller falls
/// back to the host root.
fn surviving_prefix(recorded: &[String], nodes: &[Vec<String>]) -> Option<Vec<String>> {
    if recorded.is_empty() {
        return None;
    }
    for len in (1..=recorded.len()).rev() {
        let prefix = recorded[..len].to_vec();
        if nodes.contains(&prefix) {
            return Some(prefix);
        }
    }
    None
}

/// The path of a `Remove` of a filesystem `Directory` entry, or `None` for every
/// other op — the test [`Foreman::plan_vanished_removes`] diverts an op into the
/// trailing directory wave by, and the sort key that orders that wave deepest
/// first. Sorting the raw path descending is enough: a child path shares its
/// parent's prefix and is longer, so it always sorts ahead of it.
fn removed_directory_path(op: &GlyphOp) -> Option<&str> {
    match op {
        GlyphOp::Remove {
            glyph:
                Glyph::Filesystem {
                    path,
                    entry: Entry::Directory { .. },
                },
            ..
        } => Some(path),
        _ => None,
    }
}

/// The shared leading segments of two unit paths. Folded across the directory
/// wave's members, this is how one group answers for directories resolved to
/// different surviving ancestors: the result is the deepest node all of them sit
/// under, so the policy chain the wave inherits is one no member is outside of.
fn common_prefix(left: &[String], right: &[String]) -> Vec<String> {
    left.iter()
        .zip(right)
        .take_while(|(l, r)| l == r)
        .map(|(l, _)| l.clone())
        .collect()
}

/// The ancestor policies along a surviving node path, root-to-leaf — the policy
/// chain that resolves a vanished-removes group's `RetryConfig` (ADR 0031 §4).
fn policy_chain_for_path<'a>(desired: &'a Scroll, path: &[String]) -> Vec<&'a Policy> {
    let mut chain = Vec::new();
    let mut node = desired;
    if path.first().map(String::as_str) != Some(node.name.as_str()) {
        return chain;
    }
    if let Some(p) = &node.policy {
        chain.push(p);
    }
    for name in &path[1..] {
        let Contents::Groups(children) = &node.contents else {
            break;
        };
        let Some(next) = children.iter().find(|c| &c.name == name) else {
            break;
        };
        node = next;
        if let Some(p) = &node.policy {
            chain.push(p);
        }
    }
    chain
}

/// The ops still failing after a unit's round loop, mapped to [`UnitFailure`]s:
/// a `Fatal` op is class `Fatal`; a `Retryable` op that hit a limit is
/// `RetriesExhausted`. `attempts` is the number of rounds the unit ran.
fn unit_failures(
    ops: &[GlyphOp],
    classes: &[StepClass],
    unit_path: &[String],
    rounds: u32,
) -> Vec<UnitFailure> {
    let mut failures = Vec::new();
    for (ord, class) in classes.iter().enumerate() {
        let StepClass::Failed(retry_class, message) = class else {
            continue;
        };
        let (class, attempts) = match retry_class {
            RetryClass::Fatal => (FailClass::Fatal, 1),
            RetryClass::Retryable => (FailClass::RetriesExhausted, rounds),
        };
        failures.push(UnitFailure {
            glyph_key: ops[ord].key(),
            unit_path: unit_path.to_vec(),
            phase: phase_of(&ops[ord]),
            class,
            attempts,
            message: message.clone(),
            rolled_back: false,
            details: None,
        });
    }
    failures
}

fn glyph_action_of(op: &GlyphOp) -> GlyphAction {
    match op {
        GlyphOp::Install { .. } => GlyphAction::Install,
        GlyphOp::Replace { .. } => GlyphAction::Replace,
        GlyphOp::Remove { .. } => GlyphAction::Remove,
        GlyphOp::Noop { .. } => GlyphAction::Noop,
    }
}

fn action_tag_for(op: &GlyphOp) -> &'static str {
    match op {
        GlyphOp::Install { .. } => "install",
        GlyphOp::Replace { .. } => "replace",
        GlyphOp::Remove { .. } => "remove",
        GlyphOp::Noop { .. } => "noop",
    }
}

/// One [`GlyphLine`] per op in enact order (ADR 0029 addendum): a `Noop` is
/// `Unchanged` with zero attempts; a still-failing op is `Failed` carrying its
/// message and its exact round count; an op that applied but was undone by this
/// unit's `on_exhaust = rollback` is `RolledBack`; anything else that applied and
/// stayed is `Applied`.
///
// NOTE: the `Ok` arms report attempts = 1 unconditionally. A retryable that
// failed a round or two before it succeeded still reads 1, because the round
// count that survives here (`rounds`) is the unit's, not the op's — only the
// `Failed` arm's count is per-op exact.
fn glyph_lines(
    ops: &[GlyphOp],
    classes: &[StepClass],
    rolled_back: bool,
    rounds: u32,
) -> Vec<GlyphLine> {
    ops.iter()
        .zip(classes.iter())
        .map(|(op, class)| {
            let action = match (op, class) {
                (_, StepClass::Started) | (GlyphOp::Noop { .. }, StepClass::Failed(..)) => {
                    GlyphAction::Start
                }
                _ => glyph_action_of(op),
            };
            let (outcome, attempts, message) = match (class, action) {
                (StepClass::Failed(retry_class, msg), _) => {
                    let attempts = match retry_class {
                        RetryClass::Fatal => 1,
                        RetryClass::Retryable => rounds,
                    };
                    (GlyphOutcome::Failed, attempts, Some(msg.clone()))
                }
                (StepClass::Ok, GlyphAction::Noop) => (GlyphOutcome::Unchanged, 0, None),
                (StepClass::Ok, _) if rolled_back => (GlyphOutcome::RolledBack, 1, None),
                (StepClass::Ok, _) => (GlyphOutcome::Applied, 1, None),
                (StepClass::Credited, _) if rolled_back => (GlyphOutcome::RolledBack, 1, None),
                (StepClass::Credited, _) => (GlyphOutcome::Credited, 1, None),
                (StepClass::Started, _) => (GlyphOutcome::Applied, 1, None),
            };
            GlyphLine {
                glyph_key: op.key(),
                action,
                outcome,
                attempts,
                message,
            }
        })
        .collect()
}

/// Which side of the bracket a failed op runs on — a `Remove` fails in
/// `Reverse`, everything else in `Enact`. (A reverse-then-apply `Replace` whose
/// reverse leg failed is reported under `Enact`; the distinction the report cares
/// about is remove-teardown vs. forward enact.)
fn phase_of(op: &GlyphOp) -> Phase {
    match op {
        GlyphOp::Remove { .. } => Phase::Reverse,
        _ => Phase::Enact,
    }
}

/// The still-failing retryable ops eligible for the next round: those whose
/// in-memory class is `Failed(Retryable, _)`. A `Fatal` op is terminal and never
/// re-driven; an `Ok` op is done (ADR 0029 §1).
fn remaining_ops(ops: &[GlyphOp], classes: &[StepClass]) -> Vec<u64> {
    let mut remaining = Vec::new();
    for (ord, _op) in ops.iter().enumerate() {
        if let StepClass::Failed(RetryClass::Retryable, _) = classes[ord] {
            remaining.push(ord as u64);
        }
    }
    remaining
}

/// The `class` tag logged and reported for a terminal failure.
fn failclass_tag(class: FailClass) -> &'static str {
    match class {
        FailClass::Fatal => "fatal",
        FailClass::RetriesExhausted => "retries-exhausted",
    }
}

/// Log a `Failed` bracket the moment its row is written (ADR 0029 §2): a
/// retryable at `warn` (it may retry), a fatal at `error` (terminal). Only the
/// glyph key and the reconciler's reason are logged — never contents or secrets.
fn log_step_failure(glyph_key: &str, round: u32, class: &StepClass) {
    match class {
        StepClass::Failed(RetryClass::Retryable, msg) => {
            warn!(glyph_key, round, class = "retryable", reason = %msg, "enact failed; will retry");
        }
        StepClass::Failed(RetryClass::Fatal, msg) => {
            error!(glyph_key, round, class = "fatal", reason = %msg, "enact failed; not retryable");
        }
        StepClass::Ok | StepClass::Credited | StepClass::Started => {}
    }
}

fn top_outcome_tag(outcome: crate::report::TopOutcome) -> &'static str {
    match outcome {
        crate::report::TopOutcome::Settled => "settled",
        crate::report::TopOutcome::Partial => "partial",
        crate::report::TopOutcome::RolledBack => "rolled_back",
    }
}

/// The closing info line of an apply: the revision this attempt projected, its
/// outcome count, the rolled-up top outcome, and the per-unit fate counts.
fn log_settled(report: &ReconcileReport) {
    let mut settled = 0u32;
    let mut partial = 0u32;
    let mut rolled_back = 0u32;
    for unit in &report.units {
        match unit.outcome {
            UnitOutcome::Settled => settled += 1,
            UnitOutcome::Partial => partial += 1,
            UnitOutcome::RolledBack => rolled_back += 1,
        }
    }
    info!(
        revision = report.revision.id,
        outcomes = report.revision.outcomes.len(),
        outcome = top_outcome_tag(report.outcome),
        units_settled = settled,
        units_partial = partial,
        units_rolled_back = rolled_back,
        "revision recorded"
    );
}

/// Map a foreman-internal [`UnitResult`] onto the wire [`UnitReport`] (ADR 0029
/// §5). The internal outcome, phase, and class enums translate one-for-one.
fn unit_report_from(result: UnitResult) -> UnitReport {
    let failures = result
        .failures
        .into_iter()
        .map(|f| GlyphFailure {
            glyph_key: f.glyph_key,
            unit_path: f.unit_path,
            phase: match f.phase {
                Phase::Enact => FailPhase::Enact,
                Phase::Reverse => FailPhase::Reverse,
            },
            class: match f.class {
                FailClass::Fatal => FailClassReport::Fatal,
                FailClass::RetriesExhausted => FailClassReport::RetriesExhausted,
            },
            attempts: f.attempts,
            message: f.message,
            rolled_back: f.rolled_back,
            details: f.details,
        })
        .collect();
    UnitReport {
        unit_path: result.unit_path,
        outcome: result.outcome,
        glyphs: result.glyphs,
        failures,
    }
}

fn scroll_pruned_to_units(scroll: &Scroll, keeps: impl Fn(&[String]) -> bool) -> Scroll {
    fn pruned(
        node: &Scroll,
        path: &mut Vec<String>,
        keeps: &dyn Fn(&[String]) -> bool,
    ) -> Option<Scroll> {
        path.push(node.name.clone());
        let contents = match &node.contents {
            Contents::Glyphs(glyphs) => keeps(path).then(|| Contents::Glyphs(glyphs.clone())),
            Contents::Groups(children) => {
                let kept: Vec<Scroll> = children
                    .iter()
                    .filter_map(|child| pruned(child, path, keeps))
                    .collect();
                (!kept.is_empty()).then_some(Contents::Groups(kept))
            }
        };
        path.pop();
        contents.map(|contents| Scroll {
            name: node.name.clone(),
            policy: node.policy.clone(),
            notifies: node.notifies.clone(),
            poll_secs: node.poll_secs,
            contents,
        })
    }
    pruned(scroll, &mut Vec::new(), &keeps).unwrap_or_else(|| Scroll {
        name: scroll.name.clone(),
        policy: scroll.policy.clone(),
        notifies: scroll.notifies.clone(),
        poll_secs: scroll.poll_secs,
        contents: Contents::Groups(Vec::new()),
    })
}

// A leaf scroll (ADR 0031 §1) holding no glyphs — the desired state that diffs
// every currently-applied glyph to a `Remove`, used when this host has no scroll
// in the manifest.
fn empty_scroll(host: &str) -> Scroll {
    Scroll {
        name: host.to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: scroll_format::Contents::Glyphs(vec![]),
    }
}

/// Whether a `Replace` on this glyph can update in place — one `Apply` whose
/// captured inverse restores the prior version — instead of reverse-then-apply
/// (ADR 0020 §4). Only `Filesystem::File`: an atomic overwrite has no window
/// where the file is absent and stays exactly reversible. `aptPackage` and
/// `systemdService` have distinct reverse/re-apply effects (a package
/// remove/install, a unit stop/start) and must stay reverse-then-apply.
fn replaces_in_place(glyph: &Glyph) -> bool {
    matches!(
        glyph,
        Glyph::Filesystem {
            entry: Entry::File { .. },
            ..
        }
    )
}

fn applied_cid_of(op: &GlyphOp, action: WalAction) -> ContentId {
    match op {
        GlyphOp::Install { cid, .. } | GlyphOp::Noop { cid, .. } | GlyphOp::Remove { cid, .. } => {
            *cid
        }
        GlyphOp::Replace {
            new_cid, old_cid, ..
        } => match action {
            WalAction::Reverse => *old_cid,
            WalAction::Apply
            | WalAction::Restart
            | WalAction::Reload
            | WalAction::Converge
            | WalAction::Rollback => *new_cid,
        },
    }
}

/// Whether an `Intended` step has any later terminal row (`Done`/`Failed`/
/// `Reversed`) for the same step, matched by `step_ord`+`action`: a step's rows
/// share those, and `step_ord` is attempt-unique (see `enact_unit`) so the match
/// never crosses units. An `Intended` with no terminal successor is what
/// [`Foreman::redrive_intended`] must re-drive.
fn has_terminal(steps: &[WalStep], intended: &WalStep) -> bool {
    steps.iter().any(|s| {
        s.seq > intended.seq
            && s.step_ord == intended.step_ord
            && s.action == intended.action
            && matches!(
                s.state,
                WalStepState::Done | WalStepState::Failed | WalStepState::Reversed
            )
    })
}

/// The latest `Done` step of the attempt not yet `Reversed` — the next one a
/// rollback should undo. Scanning newest-first reverses in the opposite order to
/// application (LIFO), and skipping already-`Reversed` steps is what makes
/// [`Foreman::rollback_attempt`] resumable. [`WalAction::Restart`] and
/// [`WalAction::Reload`] steps are operational records with no reversal (the
/// unit's lifecycle is owned by its `systemdService` step), so a rollback never
/// picks one up. Stated as an `Apply | Reverse` allow-list rather than a deny-list
/// so a future non-fold action cannot become reversible by omission.
fn next_reversible(steps: &[WalStep]) -> Option<&WalStep> {
    steps.iter().rev().find(|s| {
        s.state == WalStepState::Done
            && matches!(s.action, WalAction::Apply | WalAction::Reverse)
            && !reversed_after(steps, s)
    })
}

fn reversed_after(steps: &[WalStep], done: &WalStep) -> bool {
    steps.iter().any(|s| {
        s.seq > done.seq
            && s.step_ord == done.step_ord
            && s.action == done.action
            && s.state == WalStepState::Reversed
    })
}

/// Fold the per-scroll policy cascade over the fleet default to get one leaf
/// unit's effective `RetryConfig`. Cascade order, NEAREST WINS: `golemd.toml`
/// default → ancestor branch policies root→leaf → the leaf's own policy. A field
/// unset at every scope stays at the config default (which itself falls back to
/// the built-in). `policy_chain` is root-most first, so left-to-right folding
/// lets the nearest (leaf) scope win. See ADR 0029 §3 and ADR 0031 §3.
pub(crate) fn resolve_retry(
    base: &RetryConfig,
    policy_chain: &[&scroll_format::Policy],
) -> RetryConfig {
    let mut cfg = *base;
    for policy in policy_chain {
        if let Some(v) = policy.base_delay_ms {
            cfg.base_delay_ms = v;
        }
        if let Some(v) = policy.backoff_multiplier {
            cfg.backoff_multiplier = v;
        }
        if let Some(v) = policy.max_delay_ms {
            cfg.max_delay_ms = v;
        }
        if let Some(v) = policy.jitter_fraction {
            cfg.jitter_fraction = v;
        }
        if let Some(v) = policy.max_attempts {
            cfg.max_attempts = v;
        }
        if let Some(v) = policy.max_elapsed_ms {
            cfg.max_elapsed_ms = v;
        }
        if let Some(v) = policy.on_exhaust {
            cfg.on_exhaust = match v {
                scroll_format::OnExhaust::Rollback => crate::config::OnExhaustConfig::Rollback,
                scroll_format::OnExhaust::Keep => crate::config::OnExhaustConfig::Keep,
            };
        }
    }
    cfg
}

struct DeclaredRestart {
    unit: String,
    service_offset: usize,
    configured_by: Vec<usize>,
    class: Option<StepClass>,
}

impl DeclaredRestart {
    fn runs_after(&self) -> usize {
        self.configured_by
            .iter()
            .copied()
            .fold(self.service_offset, usize::max)
    }

    fn depends_on(&self) -> impl Iterator<Item = usize> + '_ {
        std::iter::once(self.service_offset).chain(self.configured_by.iter().copied())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum UnitStep {
    Glyph(usize),
    Restart(usize),
}

fn declared_restarts(ops: &[GlyphOp]) -> Vec<DeclaredRestart> {
    let mut restarts: Vec<DeclaredRestart> = Vec::new();
    for (service_offset, op) in ops.iter().enumerate() {
        let Glyph::SystemdService { unit } = op.glyph() else {
            continue;
        };
        if matches!(op, GlyphOp::Remove { .. }) || restarts.iter().any(|r| &r.unit == unit) {
            continue;
        }
        let configured_by: Vec<usize> = ops
            .iter()
            .enumerate()
            .filter(|(_, candidate)| configured_unit(candidate).as_deref() == Some(unit.as_str()))
            .map(|(offset, _)| offset)
            .collect();
        if configured_by.is_empty() {
            continue;
        }
        restarts.push(DeclaredRestart {
            unit: unit.clone(),
            service_offset,
            configured_by,
            class: None,
        });
    }
    restarts
}

fn configured_unit(op: &GlyphOp) -> Option<String> {
    match op {
        GlyphOp::Install { .. } | GlyphOp::Replace { .. } => {
            changed_file_path(op).and_then(|path| unit_for_config_file(&path))
        }
        GlyphOp::Remove { .. } | GlyphOp::Noop { .. } => None,
    }
}

fn unit_schedule(op_count: usize, restarts: &[DeclaredRestart]) -> Vec<UnitStep> {
    let mut schedule = Vec::with_capacity(op_count + restarts.len());
    for offset in 0..op_count {
        schedule.push(UnitStep::Glyph(offset));
        schedule.extend(
            restarts
                .iter()
                .enumerate()
                .filter(|(_, restart)| restart.runs_after() == offset)
                .map(|(k, _)| UnitStep::Restart(k)),
        );
    }
    schedule
}

fn remaining_restarts(restarts: &[DeclaredRestart], remaining_ops: &[u64]) -> Vec<usize> {
    restarts
        .iter()
        .enumerate()
        .filter(|(_, restart)| {
            matches!(
                restart.class,
                Some(StepClass::Failed(RetryClass::Retryable, _))
            ) || restart
                .depends_on()
                .any(|offset| remaining_ops.contains(&(offset as u64)))
        })
        .map(|(k, _)| k)
        .collect()
}

fn restart_failures(
    restarts: &[DeclaredRestart],
    unit_path: &[String],
    rounds: u32,
) -> Vec<UnitFailure> {
    restarts
        .iter()
        .filter_map(|restart| {
            let Some(StepClass::Failed(retry_class, message)) = &restart.class else {
                return None;
            };
            let (class, attempts) = match retry_class {
                RetryClass::Fatal => (FailClass::Fatal, 1),
                RetryClass::Retryable => (FailClass::RetriesExhausted, rounds),
            };
            Some(UnitFailure {
                glyph_key: restart_key(&restart.unit),
                unit_path: unit_path.to_vec(),
                phase: Phase::Enact,
                class,
                attempts,
                message: message.clone(),
                rolled_back: false,
                details: None,
            })
        })
        .collect()
}

fn restart_line(unit: &str, class: &StepClass, rounds: u32) -> GlyphLine {
    let (outcome, attempts, message) = match class {
        StepClass::Failed(RetryClass::Fatal, message) => {
            (GlyphOutcome::Failed, 1, Some(message.clone()))
        }
        StepClass::Failed(RetryClass::Retryable, message) => {
            (GlyphOutcome::Failed, rounds, Some(message.clone()))
        }
        StepClass::Ok | StepClass::Credited | StepClass::Started => {
            (GlyphOutcome::Applied, 1, None)
        }
    };
    GlyphLine {
        glyph_key: restart_key(unit),
        action: GlyphAction::Restart,
        outcome,
        attempts,
        message,
    }
}

struct RestoredRestart {
    unit: String,
    failure: Option<String>,
}

impl RestoredRestart {
    fn line(&self) -> GlyphLine {
        GlyphLine {
            glyph_key: restored_restart_key(&self.unit),
            action: GlyphAction::Restart,
            outcome: match self.failure {
                None => GlyphOutcome::Applied,
                Some(_) => GlyphOutcome::Failed,
            },
            attempts: 1,
            message: self.failure.clone(),
        }
    }

    fn failure_in(&self, unit_path: &[String]) -> Option<UnitFailure> {
        self.failure.as_ref().map(|message| UnitFailure {
            glyph_key: restored_restart_key(&self.unit),
            unit_path: unit_path.to_vec(),
            phase: Phase::Reverse,
            class: FailClass::Fatal,
            attempts: 1,
            message: message.clone(),
            rolled_back: true,
            details: None,
        })
    }
}

fn restored_restart_key(unit: &str) -> String {
    format!("restart-restored:{unit}")
}

fn rollback_key(unit_path: &[String]) -> String {
    format!("rollback:{}", unit_path.join("/"))
}

fn rollback_cause(
    ops: &[GlyphOp],
    restarts: &[DeclaredRestart],
    failures: &[UnitFailure],
) -> GlyphOp {
    let first = &failures[0].glyph_key;
    ops.iter()
        .find(|op| &op.key() == first)
        .cloned()
        .or_else(|| {
            restarts
                .iter()
                .find(|restart| &restart_key(&restart.unit) == first)
                .map(|restart| restart_op(&restart.unit))
        })
        .expect("a unit failure names one of the unit's ops or declared restarts")
}

pub(crate) fn restart_key(unit: &str) -> String {
    format!("restart:{unit}")
}

fn restart_op(unit: &str) -> GlyphOp {
    let glyph = Glyph::SystemdService {
        unit: unit.to_string(),
    };
    GlyphOp::Noop {
        cid: scroll_format::content_id_of_glyph(&glyph),
        glyph,
    }
}

fn declared_services_by_leaf(
    desired: &Scroll,
) -> std::collections::BTreeSet<(Vec<String>, String)> {
    desired
        .leaf_units()
        .into_iter()
        .flat_map(|leaf| {
            leaf.glyphs
                .iter()
                .filter_map(|glyph| match glyph {
                    Glyph::SystemdService { unit } => Some((leaf.path.clone(), unit.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

fn is_in_unit_restart(step: &WalStep) -> bool {
    step.action == WalAction::Restart
        && step.unit_path.last().map(String::as_str) != Some(RELOADS_SEGMENT)
}

fn restarted_in_unit(steps: &[WalStep]) -> std::collections::BTreeSet<(Vec<String>, String)> {
    steps
        .iter()
        .filter(|step| is_in_unit_restart(step))
        .filter_map(|step| match step.op.glyph() {
            Glyph::SystemdService { unit } => Some((step.unit_path.clone(), unit.clone())),
            _ => None,
        })
        .collect()
}

fn restarts_onto_restored_config(
    steps: &[WalStep],
) -> std::collections::BTreeSet<(Vec<String>, String)> {
    restarted_in_unit(steps)
        .into_iter()
        .filter(|(unit_path, unit)| {
            steps.iter().any(|step| {
                &step.unit_path == unit_path
                    && step.action == WalAction::Apply
                    && step.state == WalStepState::Reversed
                    && configured_unit(&step.op).as_deref() == Some(unit.as_str())
            }) && !steps.iter().any(|step| {
                &step.unit_path == unit_path
                    && step.action == WalAction::Apply
                    && step.state == WalStepState::Reversed
                    && matches!(step.op, GlyphOp::Install { .. })
                    && unit_defined_by(step.op.glyph()).as_deref() == Some(unit.as_str())
            })
        })
        .collect()
}

fn changed_file_path(op: &GlyphOp) -> Option<String> {
    match op.glyph() {
        Glyph::Filesystem {
            path,
            entry: Entry::File { .. },
        } => Some(path.clone()),
        _ => None,
    }
}

/// The systemd unit a golem-written config file belongs to, or `None` if the
/// path is not under a unit directory (ADR 0020 §5). Location is the whole
/// signal: only files under [`UNIT_DIRECTORIES`] are treated as unit config. A
/// drop-in under `foo.service.d/` maps to `foo.service`; a Podman quadlet
/// `foo.container` maps to its generated `foo.service`; a `foo.service` file maps
/// to itself.
fn unit_for_config_file(path: &str) -> Option<String> {
    let under_unit_dir = UNIT_DIRECTORIES.iter().any(|dir| path.starts_with(dir));
    if !under_unit_dir {
        return None;
    }
    if let Some(component) = path.find(".service.d/") {
        let stem = &path[..component];
        let name = stem.rsplit('/').next()?;
        return Some(format!("{name}.service"));
    }
    let file = path.rsplit('/').next()?;
    if let Some(stem) = file.strip_suffix(".container") {
        return Some(format!("{stem}.service"));
    }
    if file.ends_with(".service") {
        return Some(file.to_string());
    }
    None
}

/// The units this attempt took off the host: those whose own definition — the
/// `systemdService` glyph, or the file that *defines* the unit — a `Remove` op
/// enacted to `Done` and no rollback cancelled. Such a unit is gone by the time
/// the end-of-apply reload set runs, so restarting or reloading it can only fail
/// `Unit not found`; [`Foreman::propagate_config`] and [`predicted_reloads`]
/// both subtract this set (ADR 0020 §5's "restart only if currently active",
/// carried through to units that no longer exist at all).
fn removed_units(
    steps: &[WalStep],
    cancelled: &std::collections::BTreeSet<u64>,
) -> std::collections::BTreeSet<String> {
    steps
        .iter()
        .filter(|step| {
            step.state == WalStepState::Done
                && !cancelled.contains(&step.seq)
                && matches!(step.op, GlyphOp::Remove { .. })
        })
        .filter_map(|step| unit_defined_by(step.op.glyph()))
        .collect()
}

/// The unit a glyph *defines*, as opposed to merely configures. A
/// `systemdService` names its unit outright; a unit file or a quadlet source
/// brings one into existence. A drop-in is deliberately excluded — removing it
/// leaves the unit standing with different config, which still wants the
/// structural restart.
fn unit_defined_by(glyph: &Glyph) -> Option<String> {
    match glyph {
        Glyph::SystemdService { unit } => Some(unit.clone()),
        Glyph::Filesystem {
            path,
            entry: Entry::File { .. },
        } if !path.contains(".service.d/") => unit_for_config_file(path),
        _ => None,
    }
}

/// The units a step's unit path notifies, resolved exact-then-parent. The parent
/// fallback is what answers for a synthetic group: a `<removes>` path is a
/// surviving ancestor plus one marker segment ([`REMOVES_SEGMENT`]), so the exact
/// lookup misses and the ancestor's union is the right answer.
fn notified_units(by_path: &[(Vec<String>, Vec<String>)], unit_path: &[String]) -> Vec<String> {
    let at = |wanted: &[String]| by_path.iter().find(|(path, _)| path == wanted);
    at(unit_path)
        .or_else(|| unit_path.split_last().and_then(|(_, parent)| at(parent)))
        .map(|(_, units)| units.clone())
        .unwrap_or_default()
}

/// The report verb for an enacted reload step, so the `<reloads>` [`UnitReport`]
/// names the same action `projection::rebuild_report` folds out of the step's
/// [`WalAction`].
fn reload_glyph_action(kind: ReloadKind) -> GlyphAction {
    match kind {
        ReloadKind::Restart => GlyphAction::Restart,
        ReloadKind::ReloadOrRestart => GlyphAction::Reload,
    }
}

/// Coalesce the notified and structural pairs into one reload per unit, restart
/// winning where both name it (a changed unit file needs more than a reload), and
/// accumulating every triggering glyph key.
///
/// Sorted by unit name, not first occurrence: with `EnactConfig.workers > 1`
/// sibling units interleave their WAL rows by `seq` nondeterministically, so
/// first-occurrence order would vary run to run. [`Foreman::propagate_config`]
/// and [`predicted_reloads`] both go through this one function so enactment and
/// prediction cannot drift on the merge rule or the ordering.
fn merge_reloads(
    structural: Vec<(String, String)>,
    notified: Vec<(String, String)>,
) -> Vec<PredictedReload> {
    let mut merged: Vec<PredictedReload> = Vec::new();
    for (kind, pairs) in [
        (ReloadKind::ReloadOrRestart, notified),
        (ReloadKind::Restart, structural),
    ] {
        for (unit, trigger) in pairs {
            match merged.iter_mut().find(|reload| reload.unit == unit) {
                Some(reload) => {
                    if kind == ReloadKind::Restart {
                        reload.kind = ReloadKind::Restart;
                    }
                    if !reload.triggered_by.contains(&trigger) {
                        reload.triggered_by.push(trigger);
                    }
                }
                None => merged.push(PredictedReload {
                    unit,
                    kind,
                    triggered_by: vec![trigger],
                }),
            }
        }
    }
    merged.sort_by(|a, b| a.unit.cmp(&b.unit));
    merged
}

/// The reload set a plan predicts, derived from would-be-changed ops the same
/// two ways [`Foreman::propagate_config`] derives it from WAL rows, through the
/// same [`merge_reloads`].
///
/// A prediction, not a promise: enactment fires on `changed == true`, which no
/// dry run can observe, so a predicted reload may not fire (the file may already
/// match on the host). Only `Noop` is excluded — a `Remove` still counts as a
/// trigger, because enactment folds any `Done`+`changed` file step, removals
/// included. Units the plan's own removes take off the host ([`removed_units`]'s
/// rule over planned ops) are subtracted last, exactly as enactment subtracts
/// them, so a teardown plan never predicts a restart of the unit it is deleting.
fn predicted_reloads(desired: &Scroll, placed: &[(Vec<String>, GlyphOp)]) -> Vec<PredictedReload> {
    let notifies_by_path = desired.notifies_by_path();
    let handled_in_unit = declared_services_by_leaf(desired);
    let mut structural: Vec<(String, String)> = Vec::new();
    let mut notified: Vec<(String, String)> = Vec::new();
    let mut gone: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (unit_path, op) in placed {
        if matches!(op, GlyphOp::Noop { .. }) {
            continue;
        }
        if matches!(op, GlyphOp::Remove { .. }) {
            gone.extend(unit_defined_by(op.glyph()));
        }
        if let Some(unit) = changed_file_path(op)
            .and_then(|path| unit_for_config_file(&path))
            .filter(|unit| !handled_in_unit.contains(&(unit_path.clone(), unit.clone())))
        {
            structural.push((unit, op.key()));
        }
        for unit in notified_units(&notifies_by_path, unit_path) {
            notified.push((unit, op.key()));
        }
    }
    merge_reloads(structural, notified)
        .into_iter()
        .filter(|reload| !gone.contains(&reload.unit))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_reconciler::FakeReconciler;
    use crate::journal::{Inverse, RevisionKind};
    use crate::observe::Observations;
    use crate::plan_report::Observed;
    use crate::planroom::MemoryPlanRoom;
    use crate::reconciler::EnactResult;
    use crate::report::{FailClassReport, TopOutcome, UnitOutcome};
    use crate::secrets::Keyring;
    use crate::testing::{HookedPlanRoom, Tripwire};
    use scroll_format::testing::{apt, branch, directory, file, leaf, manifest_of};
    use scroll_format::{Glyph, Manifest, OnExhaust, Policy};
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<String>>,
        present: Mutex<BTreeMap<String, ContentId>>,
    }
    impl Recorder {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }
    impl Reconciler for Recorder {
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("apply {}", glyph.key()));
            self.present.lock().unwrap().insert(glyph.key(), cid);
            Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: crate::reconciler::inverse_of(glyph),
                changed: true,
            })
        }
        fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("reverse {}", outcome.op.key()));
            self.present.lock().unwrap().remove(&outcome.op.key());
            Ok(())
        }
    }

    struct FlakyThenOk {
        fails_left: Mutex<u32>,
        calls: Mutex<u32>,
    }
    impl FlakyThenOk {
        fn new(fails: u32) -> Self {
            Self {
                fails_left: Mutex::new(fails),
                calls: Mutex::new(0),
            }
        }
    }
    impl Reconciler for FlakyThenOk {
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            *self.calls.lock().unwrap() += 1;
            let mut left = self.fails_left.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                Err(EnactError::Retryable("flaky".into()))
            } else {
                Ok(Outcome {
                    op: GlyphOp::Install {
                        cid,
                        glyph: glyph.clone(),
                    },
                    cid,
                    inverse: crate::reconciler::inverse_of(glyph),
                    changed: true,
                })
            }
        }
        fn reverse(&self, _outcome: &Outcome) -> EnactResult<()> {
            Ok(())
        }
    }

    struct Failing {
        make: fn(String) -> EnactError,
        calls: Mutex<u32>,
    }
    impl Failing {
        fn new(make: fn(String) -> EnactError) -> Self {
            Self {
                make,
                calls: Mutex::new(0),
            }
        }
        fn calls(&self) -> u32 {
            *self.calls.lock().unwrap()
        }
    }
    impl Reconciler for Failing {
        fn apply(&self, _glyph: &Glyph, _cid: ContentId) -> EnactResult<Outcome> {
            *self.calls.lock().unwrap() += 1;
            Err((self.make)("nope".into()))
        }
        fn reverse(&self, _outcome: &Outcome) -> EnactResult<()> {
            Ok(())
        }
    }

    /// A fake reconciler scripted per glyph key: a key can be told to fail `Fatal`
    /// or `Retryable` a given number of times (or always); everything else applies
    /// and reverses like [`Recorder`], tracking the present set so a rollback is
    /// observable. Models the existing fakes, keyed so best-effort and per-unit
    /// isolation can be exercised (ADR 0029 §1/§4).
    struct ScriptedReconciler {
        present: Mutex<BTreeMap<String, ContentId>>,
        fatal: Mutex<Vec<String>>,
        retryable_left: Mutex<BTreeMap<String, u32>>,
        retryable_always: Mutex<Vec<String>>,
        fatal_reverse: Mutex<Vec<String>>,
        restarts: Mutex<Vec<String>>,
        reloads: Mutex<Vec<String>>,
        failing_reloads: Mutex<Vec<String>>,
        diagnosis: Mutex<Option<String>>,
        events: Mutex<Vec<String>>,
    }
    impl ScriptedReconciler {
        fn new() -> Self {
            Self {
                present: Mutex::new(BTreeMap::new()),
                fatal: Mutex::new(Vec::new()),
                retryable_left: Mutex::new(BTreeMap::new()),
                retryable_always: Mutex::new(Vec::new()),
                fatal_reverse: Mutex::new(Vec::new()),
                restarts: Mutex::new(Vec::new()),
                reloads: Mutex::new(Vec::new()),
                failing_reloads: Mutex::new(Vec::new()),
                diagnosis: Mutex::new(None),
                events: Mutex::new(Vec::new()),
            }
        }
        fn failing_reload(self, unit: &str) -> Self {
            self.failing_reloads.lock().unwrap().push(unit.into());
            self
        }
        fn diagnosis(self, text: &str) -> Self {
            *self.diagnosis.lock().unwrap() = Some(text.into());
            self
        }
        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
        fn fatal_reverse_on(self, key: &str) -> Self {
            self.fatal_reverse.lock().unwrap().push(key.into());
            self
        }
        fn fatal_on(self, key: &str) -> Self {
            self.fatal.lock().unwrap().push(key.into());
            self
        }
        fn retryable_times(self, key: &str, times: u32) -> Self {
            self.retryable_left
                .lock()
                .unwrap()
                .insert(key.into(), times);
            self
        }
        fn retryable_always(self, key: &str) -> Self {
            self.retryable_always.lock().unwrap().push(key.into());
            self
        }
        fn ok_default(self) -> Self {
            self
        }
        fn present_keys(&self) -> Vec<String> {
            self.present.lock().unwrap().keys().cloned().collect()
        }
        fn restarts(&self) -> Vec<String> {
            self.restarts.lock().unwrap().clone()
        }
        fn reloads(&self) -> Vec<String> {
            self.reloads.lock().unwrap().clone()
        }
    }
    impl Reconciler for ScriptedReconciler {
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            let key = glyph.key();
            self.events.lock().unwrap().push(format!("apply {key}"));
            if self.fatal.lock().unwrap().iter().any(|k| k == &key) {
                return Err(EnactError::Fatal(format!("scripted fatal for {key}")));
            }
            if self
                .retryable_always
                .lock()
                .unwrap()
                .iter()
                .any(|k| k == &key)
            {
                return Err(EnactError::Retryable(format!(
                    "scripted retryable for {key}"
                )));
            }
            {
                let mut left = self.retryable_left.lock().unwrap();
                if let Some(n) = left.get_mut(&key) {
                    if *n > 0 {
                        *n -= 1;
                        return Err(EnactError::Retryable(format!(
                            "scripted retryable for {key}"
                        )));
                    }
                }
            }
            self.present.lock().unwrap().insert(key.clone(), cid);
            Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: crate::reconciler::inverse_of(glyph),
                changed: true,
            })
        }
        fn prepare(&self, ops: &[GlyphOp]) -> EnactResult<crate::reconciler::PrepareOutcome> {
            self.events
                .lock()
                .unwrap()
                .push(format!("prepare {}", ops.len()));
            Ok(crate::reconciler::PrepareOutcome::default())
        }
        fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
            let key = outcome.op.key();
            self.events.lock().unwrap().push(format!("reverse {key}"));
            if self.fatal_reverse.lock().unwrap().iter().any(|k| k == &key) {
                return Err(EnactError::Fatal(format!(
                    "scripted fatal reverse for {key}"
                )));
            }
            self.present.lock().unwrap().remove(&key);
            Ok(())
        }
        fn restart_unit(&self, unit: &str) -> EnactResult<()> {
            self.restarts.lock().unwrap().push(unit.to_string());
            Ok(())
        }
        fn try_reload_or_restart(&self, unit: &str) -> EnactResult<()> {
            self.reloads.lock().unwrap().push(unit.to_string());
            if self
                .failing_reloads
                .lock()
                .unwrap()
                .iter()
                .any(|u| u == unit)
            {
                return Err(EnactError::Retryable(format!(
                    "systemctl try-reload-or-restart {unit}: Job failed"
                )));
            }
            Ok(())
        }
        fn diagnose(&self, glyph: &Glyph) -> Option<String> {
            self.events
                .lock()
                .unwrap()
                .push(format!("diagnose {}", glyph.key()));
            self.diagnosis.lock().unwrap().clone()
        }
    }

    fn retry_config(max_attempts: u32) -> RetryConfig {
        RetryConfig {
            max_attempts,
            base_delay_ms: 0,
            ..Default::default()
        }
    }

    fn foreman(host: &str, reconciler: Box<dyn Reconciler>) -> Foreman {
        Foreman::new(host.into(), Box::new(MemoryPlanRoom::new()), reconciler)
            .with_retry_config(retry_config(3))
    }

    /// A foreman over the scripted reconciler, on host `"host"`, tight retries so
    /// tests run fast. Kept behind an `Arc` so the test can read the reconciler's
    /// present set after an apply.
    fn foreman_with(reconciler: ScriptedReconciler) -> ScriptedForeman {
        let rec = Arc::new(reconciler);
        let f = Foreman::new(
            "host".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(rec.clone()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 3,
            base_delay_ms: 0,
            ..Default::default()
        });
        ScriptedForeman { foreman: f, rec }
    }

    struct ScriptedForeman {
        foreman: Foreman,
        rec: Arc<ScriptedReconciler>,
    }
    impl ScriptedForeman {
        fn with_retry_config(mut self, cfg: RetryConfig) -> Self {
            self.foreman = self.foreman.with_retry_config(cfg);
            self
        }
        // NOTE: dedup/claim COUNT assertions (`enacts_once`, shared-glyph rollback,
        // the crediting tests) pin `EnactConfig { workers: 1 }` through this helper.
        // With workers > 1, two units racing a real apply of the same key is a
        // legitimate outcome that varies the counts — idempotence, not dedup, is the
        // invariant then (ADR 0034 §1). Pin workers = 1 whenever a test asserts an
        // exact apply/claim/credit count; leave it at the default only when the test
        // is about concurrency itself.
        fn with_enact_config(mut self, cfg: EnactConfig) -> Self {
            self.foreman = self.foreman.with_enact_config(cfg);
            self
        }
        fn apply_scroll(&self, mut scroll: Scroll) -> Result<ReconcileReport, ForemanError> {
            scroll.name = self.foreman.host().to_string();
            let bytes = scroll_format::to_bytes(&Manifest::from_scrolls(vec![scroll], "test"));
            self.foreman.apply_manifest(&bytes)
        }
    }

    fn applied_keys(f: &ScriptedForeman) -> Vec<String> {
        f.rec.present_keys()
    }

    // --- Task 4: best-effort within a unit; sibling isolation ---

    #[test]
    fn a_fatal_glyph_does_not_veto_the_rest_of_its_unit() {
        let reconciler = ScriptedReconciler::new().fatal_on("apt:bad").ok_default();
        let foreman = foreman_with(reconciler).with_retry_config(RetryConfig {
            on_exhaust: OnExhaustConfig::Keep,
            base_delay_ms: 0,
            ..Default::default()
        });
        let scroll = leaf("unit", vec![apt("bad"), apt("good")]);
        let report = foreman.apply_scroll(scroll).unwrap();
        assert_eq!(report.units.len(), 1);
        assert_eq!(report.units[0].failures.len(), 1);
        assert_eq!(report.units[0].failures[0].glyph_key, "apt:bad");
        assert!(applied_keys(&foreman).contains(&"apt:good".to_string()));
    }

    #[test]
    fn one_unit_failing_leaves_a_sibling_unit_settled() {
        let reconciler = ScriptedReconciler::new().fatal_on("apt:bad").ok_default();
        let foreman = foreman_with(reconciler);
        let scroll = branch(
            "host",
            vec![
                leaf("broken", vec![apt("bad")]),
                leaf("healthy", vec![apt("good")]),
            ],
        );
        let report = foreman.apply_scroll(scroll).unwrap();
        let healthy = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "healthy")
            .unwrap();
        assert!(healthy.failures.is_empty());
        assert!(applied_keys(&foreman).contains(&"apt:good".to_string()));
    }

    #[test]
    fn prepare_runs_once_before_any_unit_enact() {
        let reconciler = ScriptedReconciler::new().ok_default();
        let foreman = foreman_with(reconciler);
        let scroll = branch(
            "host",
            vec![leaf("a", vec![apt("podman")]), leaf("b", vec![apt("htop")])],
        );
        foreman.apply_scroll(scroll).unwrap();
        let events = foreman.rec.events();
        let prepares: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, e)| e.starts_with("prepare "))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(prepares.len(), 1, "prepare runs exactly once");
        let first_apply = events.iter().position(|e| e.starts_with("apply ")).unwrap();
        assert!(prepares[0] < first_apply, "prepare precedes every apply");
        assert_eq!(
            events[prepares[0]], "prepare 2",
            "prepare sees both distinct enacting ops"
        );
    }

    // --- Task 5: backoff/jitter/dual limits ---

    #[test]
    fn a_retryable_glyph_succeeds_within_the_attempt_limit() {
        let reconciler = ScriptedReconciler::new()
            .retryable_times("apt:flaky", 2)
            .ok_default();
        let foreman = foreman_with(reconciler).with_retry_config(RetryConfig {
            max_attempts: 5,
            base_delay_ms: 1,
            max_delay_ms: 2,
            jitter_fraction: 0.0,
            ..Default::default()
        });
        let report = foreman.apply_scroll(leaf("u", vec![apt("flaky")])).unwrap();
        assert!(report.units[0].failures.is_empty());
        assert!(applied_keys(&foreman).contains(&"apt:flaky".to_string()));
    }

    #[test]
    fn round_delay_saturates_at_max_delay() {
        let cfg = RetryConfig {
            base_delay_ms: 100,
            backoff_multiplier: 10.0,
            max_delay_ms: 500,
            jitter_fraction: 0.0,
            ..Default::default()
        };
        assert_eq!(super::round_delay(&cfg, 1).as_millis(), 100);
        assert_eq!(super::round_delay(&cfg, 2).as_millis(), 500);
        assert_eq!(super::round_delay(&cfg, 5).as_millis(), 500);
    }

    #[test]
    fn a_never_succeeding_retryable_gives_up_as_retries_exhausted() {
        let reconciler = ScriptedReconciler::new()
            .retryable_always("apt:doomed")
            .ok_default();
        let foreman = foreman_with(reconciler).with_retry_config(RetryConfig {
            max_attempts: 3,
            base_delay_ms: 1,
            max_delay_ms: 1,
            jitter_fraction: 0.0,
            max_elapsed_ms: 60_000,
            on_exhaust: OnExhaustConfig::Keep,
            ..Default::default()
        });
        let report = foreman
            .apply_scroll(leaf("u", vec![apt("doomed")]))
            .unwrap();
        assert_eq!(report.units[0].failures.len(), 1);
        assert_eq!(
            report.units[0].failures[0].class,
            FailClassReport::RetriesExhausted
        );
        assert_eq!(report.units[0].failures[0].attempts, 3);
    }

    // --- Task 6: per-unit on_exhaust, scoped rollback ---

    #[test]
    fn a_units_rollback_undoes_only_its_own_glyphs() {
        let reconciler = ScriptedReconciler::new().fatal_on("apt:bad").ok_default();
        let foreman = foreman_with(reconciler);
        let scroll = branch(
            "host",
            vec![
                leaf("broken", vec![apt("good-in-broken"), apt("bad")]),
                leaf("healthy", vec![apt("healthy-pkg")]),
            ],
        );
        let report = foreman.apply_scroll(scroll).unwrap();
        let broken = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "broken")
            .unwrap();
        assert_eq!(broken.outcome, UnitOutcome::RolledBack);
        assert!(!applied_keys(&foreman).contains(&"apt:good-in-broken".to_string()));
        assert!(applied_keys(&foreman).contains(&"apt:healthy-pkg".to_string()));
    }

    #[test]
    fn a_keep_unit_leaves_its_applied_glyphs() {
        let reconciler = ScriptedReconciler::new().fatal_on("apt:bad").ok_default();
        let foreman = foreman_with(reconciler);
        let leaf = leaf("u", vec![apt("kept"), apt("bad")]).with_policy(Policy {
            on_exhaust: Some(OnExhaust::Keep),
            ..Default::default()
        });
        let report = foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        assert_eq!(report.units[0].outcome, UnitOutcome::Partial);
        assert!(applied_keys(&foreman).contains(&"apt:kept".to_string()));
        assert!(report.units[0].failures.iter().all(|f| !f.rolled_back));
    }

    // --- Task 8: report shape, typed errors, sibling-remove regression ---

    #[test]
    fn a_rolled_back_unit_reports_glyph_lines_in_enact_order() {
        use crate::report::{GlyphAction, GlyphOutcome};
        let reconciler = ScriptedReconciler::new()
            .retryable_always("systemd:fishnet.service")
            .ok_default();
        let foreman = foreman_with(reconciler).with_retry_config(RetryConfig {
            max_attempts: 5,
            base_delay_ms: 0,
            max_delay_ms: 0,
            jitter_fraction: 0.0,
            on_exhaust: OnExhaustConfig::Rollback,
            ..Default::default()
        });
        let leaf = leaf(
            "unit",
            vec![
                apt("podman"),
                file("/etc/containers/systemd/fishnet.container", "v1"),
                Glyph::SystemdService {
                    unit: "fishnet.service".into(),
                },
            ],
        );
        let report = foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        let unit = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "unit")
            .unwrap();
        assert_eq!(unit.outcome, UnitOutcome::RolledBack);
        let outcomes: Vec<GlyphOutcome> = unit.glyphs.iter().map(|g| g.outcome).collect();
        assert_eq!(
            outcomes,
            vec![
                GlyphOutcome::RolledBack,
                GlyphOutcome::RolledBack,
                GlyphOutcome::Failed
            ]
        );
        let actions: Vec<GlyphAction> = unit.glyphs.iter().map(|g| g.action).collect();
        assert_eq!(
            actions,
            vec![
                GlyphAction::Install,
                GlyphAction::Install,
                GlyphAction::Install
            ]
        );
        let failed = unit
            .glyphs
            .iter()
            .find(|g| g.outcome == GlyphOutcome::Failed)
            .unwrap();
        assert_eq!(failed.glyph_key, "systemd:fishnet.service");
        assert_eq!(failed.attempts, 5);
        assert_eq!(
            failed.message.as_deref(),
            Some("scripted retryable for systemd:fishnet.service")
        );
    }

    #[test]
    fn a_noop_reconcile_reports_all_unchanged_glyph_lines() {
        use crate::report::GlyphOutcome;
        let reconciler = ScriptedReconciler::new().ok_default();
        let foreman = foreman_with(reconciler);
        let scroll = leaf("host", vec![apt("podman"), apt("fishnet")]);
        foreman.apply_scroll(scroll.clone()).unwrap();
        let report = foreman.apply_scroll(scroll).unwrap();
        assert_eq!(report.units.len(), 1);
        assert_eq!(report.units[0].outcome, UnitOutcome::Settled);
        assert!(!report.units[0].glyphs.is_empty());
        assert!(report.units[0]
            .glyphs
            .iter()
            .all(|g| g.outcome == GlyphOutcome::Unchanged && g.attempts == 0));
    }

    #[test]
    fn apply_manifest_returns_a_report_with_units_in_source_order() {
        let reconciler = ScriptedReconciler::new().ok_default();
        let foreman = foreman_with(reconciler);
        let scroll = branch(
            "host",
            vec![leaf("a", vec![apt("one")]), leaf("b", vec![apt("two")])],
        );
        let report = foreman.apply_scroll(scroll).unwrap();
        assert_eq!(report.outcome, TopOutcome::Settled);
        let names: Vec<String> = report
            .units
            .iter()
            .map(|u| u.unit_path.last().unwrap().clone())
            .collect();
        assert_eq!(names, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn an_undecodable_manifest_is_a_typed_error() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        match foreman.foreman.apply_manifest(b"not a manifest") {
            Err(e) => assert_eq!(e.kind(), "manifest-undecodable"),
            Ok(_) => panic!("expected a typed error"),
        }
    }

    #[test]
    fn an_apply_emits_progress_events_for_each_installed_glyph() {
        let f = foreman_with(ScriptedReconciler::new().ok_default());
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx"), apt("pg")])]);
        let (id, sel) = f.foreman.ingest(&bytes).unwrap();
        f.foreman.run_reconcile(id, sel).unwrap();
        let events = f.foreman.progress().events_after(id, 0);
        let messages: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
        assert!(messages.iter().any(|m| m.contains("apt:nginx")));
        assert!(messages.iter().any(|m| m.contains("apt:pg")));
        assert!(events.iter().all(|e| e.seq >= 1));
    }

    #[test]
    fn a_second_ingest_while_unsettled_is_reconcile_in_progress() {
        let f = foreman_with(ScriptedReconciler::new().ok_default());
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);
        let (id, _sel) = f.foreman.ingest(&bytes).unwrap();
        assert_eq!(id, 1);
        let err = f.foreman.ingest(&bytes).unwrap_err();
        assert!(matches!(
            err,
            ForemanError::ReconcileInProgress { reconcile_id: 1 }
        ));
        assert_eq!(err.kind(), "reconcile-in-progress");
    }

    #[test]
    fn enacting_one_unit_does_not_remove_a_sibling_units_applied_glyph() {
        let reconciler = ScriptedReconciler::new().ok_default();
        let foreman = foreman_with(reconciler);
        let scroll = branch(
            "host",
            vec![leaf("a", vec![apt("a-pkg")]), leaf("b", vec![apt("b-pkg")])],
        );
        foreman.apply_scroll(scroll.clone()).unwrap();
        assert!(applied_keys(&foreman).contains(&"apt:b-pkg".to_string()));

        let report = foreman.apply_scroll(scroll).unwrap();
        assert_eq!(report.outcome, TopOutcome::Settled);
        assert!(applied_keys(&foreman).contains(&"apt:b-pkg".to_string()));
        let attempt = report.revision.id;
        let _ = attempt;
        for unit in &report.units {
            assert!(unit.failures.is_empty());
        }
        assert!(applied_keys(&foreman).contains(&"apt:a-pkg".to_string()));
    }

    #[test]
    fn a_vanished_unit_glyph_is_removed_under_a_surviving_ancestor() {
        let reconciler = ScriptedReconciler::new().ok_default();
        let foreman = foreman_with(reconciler);
        let before = branch(
            "host",
            vec![
                leaf("keep", vec![apt("stays")]),
                leaf("gone", vec![apt("removed")]),
            ],
        );
        foreman.apply_scroll(before).unwrap();
        assert!(applied_keys(&foreman).contains(&"apt:removed".to_string()));

        let after = branch("host", vec![leaf("keep", vec![apt("stays")])]);
        let report = foreman.apply_scroll(after).unwrap();
        assert_eq!(report.outcome, TopOutcome::Settled);
        assert!(!applied_keys(&foreman).contains(&"apt:removed".to_string()));
        assert!(applied_keys(&foreman).contains(&"apt:stays".to_string()));
    }

    fn reversed_keys(foreman: &ScriptedForeman) -> Vec<String> {
        foreman
            .rec
            .events()
            .into_iter()
            .filter_map(|event| event.strip_prefix("reverse ").map(str::to_string))
            .collect()
    }

    /// The cross-unit case per-ancestor grouping cannot order: the file lives in
    /// the unit that vanished, the directory in the one that survives, so their
    /// removes resolve to different ancestors. Only the trailing directory wave
    /// puts them in an order that leaves nothing orphaned.
    #[test]
    fn a_directory_remove_waits_for_a_file_another_unit_left_inside_it() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let before = branch(
            "host",
            vec![
                leaf("extra", vec![file("/etc/app.d/extra.conf", "v1")]),
                leaf("base", vec![directory("/etc/app.d")]),
            ],
        );
        foreman.apply_scroll(before).unwrap();

        let after = branch("host", vec![leaf("base", vec![])]);
        let report = foreman.apply_scroll(after).unwrap();

        assert_eq!(
            reversed_keys(&foreman),
            vec![
                "file:/etc/app.d/extra.conf".to_string(),
                "file:/etc/app.d".to_string(),
            ],
            "the directory is rmdir-able only once the vanished unit's file inside it is gone, \
             so its remove is sequenced after that unit's — grouping does not get to interleave them"
        );
        assert_eq!(report.outcome, TopOutcome::Settled);
    }

    /// The wave's own ordering, with the units declaring parent and child the
    /// wrong way round: the sort is on path depth, not on the source order the
    /// directories were declared in.
    #[test]
    fn nested_directory_removes_enact_deepest_first_across_units() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let before = branch(
            "host",
            vec![
                leaf("inner", vec![directory("/etc/app.d/conf.d")]),
                leaf("outer", vec![directory("/etc/app.d")]),
            ],
        );
        foreman.apply_scroll(before).unwrap();

        let after = branch("host", vec![leaf("outer", vec![])]);
        foreman.apply_scroll(after).unwrap();

        assert_eq!(
            reversed_keys(&foreman),
            vec![
                "file:/etc/app.d/conf.d".to_string(),
                "file:/etc/app.d".to_string(),
            ],
            "a parent directory comes off after the child directory it contains, \
             however the two were declared"
        );
    }

    /// Plan symmetry (ADR 0036): `plan_manifest` and `run_reconcile` share
    /// [`Foreman::plan_vanished_removes`], so the dry run must show the directory
    /// wave in the same place, under the same synthetic path, that the apply
    /// enacts it — a plan that reordered the teardown would be lying about it.
    #[test]
    fn a_plan_renders_removes_in_the_order_enact_will_run_them() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let before = branch(
            "host",
            vec![
                leaf("extra", vec![file("/etc/app.d/extra.conf", "v1")]),
                leaf("base", vec![directory("/etc/app.d")]),
            ],
        );
        foreman.apply_scroll(before).unwrap();

        let after = manifest_of(vec![branch("host", vec![leaf("base", vec![])])]);
        let planned = foreman.foreman.plan_manifest(&after).unwrap();
        foreman.foreman.apply_manifest(&after).unwrap();

        assert_eq!(
            planned
                .ops
                .iter()
                .map(|op| (op.unit_path.clone(), op.glyph_key.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    vec!["host".to_string(), REMOVES_SEGMENT.to_string()],
                    "file:/etc/app.d/extra.conf".to_string()
                ),
                (
                    vec![
                        "host".to_string(),
                        "base".to_string(),
                        DIRECTORY_REMOVES_SEGMENT.to_string()
                    ],
                    "file:/etc/app.d".to_string()
                ),
            ],
            "the directory remove reports under the surviving ancestor whose policy governs it, \
             in the wave that runs last"
        );
        assert_eq!(
            planned
                .ops
                .iter()
                .map(|op| op.glyph_key.clone())
                .collect::<Vec<_>>(),
            reversed_keys(&foreman),
            "and the plan's order is the order enact ran"
        );
    }

    // --- Review fixes: removes-group path isolation, whole-reconcile budget,
    //     rollback-aware config propagation ---

    #[test]
    fn a_flat_host_removes_rollback_does_not_reverse_a_present_glyph() {
        let reconciler = ScriptedReconciler::new()
            .fatal_reverse_on("apt:goes")
            .ok_default();
        let foreman = foreman_with(reconciler).with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        });
        foreman
            .apply_scroll(leaf("host", vec![apt("goes")]))
            .unwrap();
        assert!(applied_keys(&foreman).contains(&"apt:goes".to_string()));

        let report = foreman
            .apply_scroll(leaf("host", vec![apt("stays")]))
            .unwrap();
        let removes = report
            .units
            .iter()
            .find(|u| u.unit_path.last().map(String::as_str) == Some("<removes>"))
            .expect("the vanished-removes group reports its own unit");
        assert_eq!(removes.outcome, UnitOutcome::RolledBack);
        assert!(
            applied_keys(&foreman).contains(&"apt:stays".to_string()),
            "a failing vanished-remove rolling back must not reverse the present unit's freshly-applied glyph"
        );
    }

    #[test]
    fn a_dropped_glyph_removes_rollback_does_not_reverse_the_surviving_unit() {
        let reconciler = ScriptedReconciler::new()
            .fatal_reverse_on("apt:dropped")
            .ok_default();
        let foreman = foreman_with(reconciler).with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        });
        let kept = "file:/etc/app/kept.conf".to_string();
        let before = branch(
            "host",
            vec![leaf(
                "b",
                vec![file("/etc/app/kept.conf", "v1"), apt("dropped")],
            )],
        );
        foreman.apply_scroll(before).unwrap();
        assert!(applied_keys(&foreman).contains(&kept));

        let after = branch(
            "host",
            vec![leaf("b", vec![file("/etc/app/kept.conf", "v2")])],
        );
        foreman.apply_scroll(after).unwrap();
        assert!(
            applied_keys(&foreman).contains(&kept),
            "a dropped glyph's remove rolling back must not reverse unit b's replaced glyph"
        );
    }

    #[test]
    fn max_elapsed_bounds_the_whole_reconcile_not_each_unit() {
        let reconciler = ScriptedReconciler::new()
            .retryable_always("apt:one")
            .retryable_always("apt:two")
            .ok_default();
        let foreman = foreman_with(reconciler)
            .with_retry_config(RetryConfig {
                max_attempts: 5,
                base_delay_ms: 5,
                backoff_multiplier: 1.0,
                max_delay_ms: 5,
                jitter_fraction: 0.0,
                max_elapsed_ms: 1,
                on_exhaust: OnExhaustConfig::Keep,
            })
            .with_enact_config(EnactConfig { workers: 1 });
        let scroll = branch(
            "host",
            vec![
                leaf("first", vec![apt("one")]),
                leaf("second", vec![apt("two")]),
            ],
        );
        let report = foreman.apply_scroll(scroll).unwrap();
        let first = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "first")
            .unwrap();
        let second = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "second")
            .unwrap();
        assert_eq!(first.failures[0].class, FailClassReport::RetriesExhausted);
        assert_eq!(second.failures[0].class, FailClassReport::RetriesExhausted);
        assert_eq!(
            second.failures[0].attempts, 1,
            "the budget spent on the first unit leaves the second only its opening round"
        );
    }

    #[test]
    fn a_give_up_captures_forensics_before_rollback() {
        let reconciler = ScriptedReconciler::new()
            .retryable_always("systemd:fishnet.service")
            .diagnosis("=== systemctl status fishnet.service ===\nActive: failed")
            .ok_default();
        let foreman = foreman_with(reconciler).with_retry_config(RetryConfig {
            max_attempts: 2,
            base_delay_ms: 0,
            max_delay_ms: 0,
            jitter_fraction: 0.0,
            on_exhaust: OnExhaustConfig::Rollback,
            ..Default::default()
        });
        let leaf = leaf(
            "unit",
            vec![
                apt("podman"),
                Glyph::SystemdService {
                    unit: "fishnet.service".into(),
                },
            ],
        );
        let report = foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        let unit = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "unit")
            .unwrap();
        assert_eq!(unit.outcome, UnitOutcome::RolledBack);
        let failure = unit
            .failures
            .iter()
            .find(|f| f.glyph_key == "systemd:fishnet.service")
            .unwrap();
        assert_eq!(
            failure.details.as_deref(),
            Some("=== systemctl status fishnet.service ===\nActive: failed")
        );
        let events = foreman.rec.events();
        let diagnosed = events
            .iter()
            .position(|e| e == "diagnose systemd:fishnet.service")
            .expect("the failed service is diagnosed");
        let reversed = events
            .iter()
            .position(|e| e == "reverse apt:podman")
            .expect("the applied package is rolled back");
        assert!(
            diagnosed < reversed,
            "forensics must be captured before any rollback reverses host state"
        );
    }

    #[test]
    fn a_first_round_success_does_not_start_the_retry_clock() {
        let reconciler = ScriptedReconciler::new()
            .retryable_always("apt:two")
            .ok_default();
        let foreman = foreman_with(reconciler).with_retry_config(RetryConfig {
            max_attempts: 5,
            base_delay_ms: 0,
            backoff_multiplier: 1.0,
            max_delay_ms: 0,
            jitter_fraction: 0.0,
            max_elapsed_ms: 0,
            on_exhaust: OnExhaustConfig::Keep,
        });
        let scroll = branch(
            "host",
            vec![
                leaf("first", vec![apt("one")]),
                leaf("second", vec![apt("two")]),
            ],
        );
        let report = foreman.apply_scroll(scroll).unwrap();
        let second = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "second")
            .unwrap();
        assert_eq!(
            second.failures[0].attempts, 2,
            "a fully-successful first unit must not start the clock, so the retrying unit still gets its opening round plus one retry before the zero budget trips"
        );
    }

    #[test]
    fn a_rolled_back_config_file_is_not_restarted_on_settle() {
        let reconciler = ScriptedReconciler::new().fatal_on("apt:bad").ok_default();
        let foreman = foreman_with(reconciler);
        let leaf = leaf(
            "unit",
            vec![
                file("/etc/containers/systemd/registry.container", "v1"),
                apt("bad"),
            ],
        );
        let report = foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        assert_eq!(report.units[0].outcome, UnitOutcome::RolledBack);
        assert!(
            foreman.rec.restarts().is_empty(),
            "a unit whose config rolled back must not restart its service"
        );
    }

    fn notifying(mut scroll: Scroll, units: &[&str]) -> Scroll {
        scroll.notifies = units.iter().map(|u| u.to_string()).collect();
        scroll
    }

    fn reloads_group(f: &ScriptedForeman) -> Vec<String> {
        let id = f.foreman.latest_reconcile_id().unwrap().unwrap();
        let projection = f.foreman.progress_projection(id, 0).unwrap().unwrap();
        projection
            .units
            .iter()
            .filter(|u| u.unit_path == vec!["host".to_string(), RELOADS_SEGMENT.to_string()])
            .flat_map(|u| u.glyphs.iter().map(|g| g.glyph_key.clone()))
            .collect()
    }

    #[test]
    fn a_notifying_leaf_reloads_its_units_once_a_glyph_changed() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let leaf = notifying(
            leaf("nginx", vec![file("/etc/nginx/nginx.conf", "v1")]),
            &["nginx.service"],
        );
        foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        assert_eq!(foreman.rec.reloads(), vec!["nginx.service".to_string()]);
        assert!(
            foreman.rec.restarts().is_empty(),
            "a file outside a unit directory is nobody's structural restart"
        );
    }

    #[test]
    fn a_notifying_leaf_that_changed_nothing_reloads_nothing() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let leaf = notifying(
            leaf("nginx", vec![file("/etc/nginx/nginx.conf", "v1")]),
            &["nginx.service"],
        );
        foreman
            .apply_scroll(branch("host", vec![leaf.clone()]))
            .unwrap();
        foreman.rec.reloads.lock().unwrap().clear();
        foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        assert!(
            foreman.rec.reloads().is_empty(),
            "an all-Noop apply changed nothing, so nothing is notified"
        );
    }

    #[test]
    fn a_branch_notifies_union_down_and_coalesce_to_one_reload() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let web = notifying(
            branch(
                "web",
                vec![
                    leaf("a", vec![file("/etc/nginx/a.conf", "v1")]),
                    leaf("b", vec![file("/etc/nginx/b.conf", "v1")]),
                ],
            ),
            &["nginx.service"],
        );
        foreman.apply_scroll(branch("host", vec![web])).unwrap();
        assert_eq!(
            foreman.rec.reloads(),
            vec!["nginx.service".to_string()],
            "two changed leaves under one notifying branch coalesce to one reload"
        );
    }

    #[test]
    fn a_unit_named_by_both_the_heuristic_and_a_notify_is_restarted_not_reloaded() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let leaf = notifying(
            leaf("api", vec![file("/etc/systemd/system/api.service", "v1")]),
            &["api.service"],
        );
        foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        assert_eq!(foreman.rec.restarts(), vec!["api.service".to_string()]);
        assert!(
            foreman.rec.reloads().is_empty(),
            "a changed unit file needs a true restart, so restart wins the merge"
        );
    }

    #[test]
    fn the_reload_set_is_enacted_in_unit_name_order() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let leaf = notifying(
            leaf("app", vec![file("/etc/app/app.conf", "v1")]),
            &["zebra.service", "middle.service", "alpha.service"],
        );
        foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        assert_eq!(
            foreman.rec.reloads(),
            vec![
                "alpha.service".to_string(),
                "middle.service".to_string(),
                "zebra.service".to_string()
            ],
            "sorting by unit name keeps the coalesced step deterministic under parallel enact"
        );
    }

    #[test]
    fn reload_brackets_are_reported_under_the_reloads_group_and_never_join_the_applied_set() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let leaf = notifying(
            leaf("nginx", vec![file("/etc/systemd/system/api.service", "v1")]),
            &["nginx.service"],
        );
        foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        assert_eq!(
            reloads_group(&foreman),
            vec![
                "restart:api.service".to_string(),
                "reload:nginx.service".to_string()
            ]
        );
        let applied = foreman.foreman.applied_state().unwrap().unwrap();
        assert!(
            applied
                .outcomes
                .iter()
                .all(|o| !o.op.key().starts_with("reload:")),
            "a reload is an outcome, never a glyph the next diff sees as applied"
        );
    }

    type ReportShape = (
        TopOutcome,
        Vec<(
            Vec<String>,
            UnitOutcome,
            Vec<(String, GlyphAction, GlyphOutcome)>,
        )>,
    );

    /// The comparable shape of a report: what the cached one and the reattach
    /// rebuild must agree on. Failure messages and forensics are deliberately
    /// excluded — the rebuild degrades those honestly (ADR 0033 §2).
    fn report_shape(report: &ReconcileReport) -> ReportShape {
        (
            report.outcome,
            report
                .units
                .iter()
                .map(|u| {
                    (
                        u.unit_path.clone(),
                        u.outcome,
                        u.glyphs
                            .iter()
                            .map(|g| (g.glyph_key.clone(), g.action, g.outcome))
                            .collect(),
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn a_failed_reload_is_reported_and_the_cached_and_rebuilt_reports_agree() {
        let foreman = foreman_with(ScriptedReconciler::new().failing_reload("nginx.service"))
            .with_enact_config(EnactConfig { workers: 1 });
        let leaf = notifying(
            leaf("nginx", vec![file("/etc/nginx/nginx.conf", "v1")]),
            &["nginx.service"],
        );
        let cached = foreman.apply_scroll(branch("host", vec![leaf])).unwrap();

        let reloads = cached.units.last().unwrap();
        assert_eq!(
            reloads.unit_path,
            vec!["host".to_string(), RELOADS_SEGMENT.to_string()],
            "the enacted reload set is reported as its own terminal group"
        );
        assert_eq!(reloads.glyphs[0].action, GlyphAction::Reload);
        assert_eq!(reloads.glyphs[0].outcome, GlyphOutcome::Failed);
        assert!(
            reloads.failures[0].message.contains("Job failed"),
            "the reconciler's reason reaches the operator, {:?}",
            reloads.failures[0].message
        );
        assert_eq!(
            cached.outcome,
            TopOutcome::Partial,
            "a service left running its old config did not settle"
        );

        let id = foreman.foreman.latest_reconcile_id().unwrap().unwrap();
        foreman.foreman.reports.lock().unwrap().clear();
        let rebuilt = foreman
            .foreman
            .progress_projection(id, 0)
            .unwrap()
            .unwrap()
            .report
            .unwrap();
        assert_eq!(
            report_shape(&cached),
            report_shape(&rebuilt),
            "a poll after a daemon restart must not change what the reconcile is said to have done"
        );
    }

    #[test]
    fn a_settled_reload_keeps_the_reconcile_settled_in_both_reports() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default())
            .with_enact_config(EnactConfig { workers: 1 });
        let leaf = notifying(
            leaf("nginx", vec![file("/etc/nginx/nginx.conf", "v1")]),
            &["nginx.service"],
        );
        let cached = foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        assert_eq!(cached.outcome, TopOutcome::Settled);

        let id = foreman.foreman.latest_reconcile_id().unwrap().unwrap();
        foreman.foreman.reports.lock().unwrap().clear();
        let rebuilt = foreman
            .foreman
            .progress_projection(id, 0)
            .unwrap()
            .unwrap()
            .report
            .unwrap();
        assert_eq!(report_shape(&cached), report_shape(&rebuilt));
    }

    #[test]
    fn a_rolled_back_notifying_unit_still_notifies_its_units() {
        let reconciler = ScriptedReconciler::new().fatal_on("apt:bad").ok_default();
        let foreman = foreman_with(reconciler);
        let leaf = notifying(
            leaf(
                "nginx",
                vec![file("/etc/nginx/nginx.conf", "v1"), apt("bad")],
            ),
            &["nginx.service"],
        );
        let report = foreman.apply_scroll(branch("host", vec![leaf])).unwrap();
        assert_eq!(report.units[0].outcome, UnitOutcome::RolledBack);
        assert_eq!(
            foreman.rec.reloads(),
            vec!["nginx.service".to_string()],
            "rollback flipped the config back, which the notified unit still has to pick up"
        );
    }

    #[test]
    fn a_vanished_units_removes_notify_its_surviving_ancestor() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let before = notifying(
            branch(
                "web",
                vec![leaf("old", vec![file("/etc/nginx/old.conf", "v1")])],
            ),
            &["nginx.service"],
        );
        foreman.apply_scroll(branch("host", vec![before])).unwrap();
        foreman.rec.reloads.lock().unwrap().clear();
        let after = notifying(
            branch(
                "web",
                vec![leaf("new", vec![file("/etc/nginx/new.conf", "v1")])],
            ),
            &["nginx.service"],
        );
        foreman.apply_scroll(branch("host", vec![after])).unwrap();
        assert_eq!(foreman.rec.reloads(), vec!["nginx.service".to_string()]);
    }

    // --- existing contract tests (updated to per-unit best-effort) ---

    #[test]
    fn with_retry_config_is_stored() {
        let foreman = Foreman::new(
            "h".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(Recorder::default()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 9,
            ..Default::default()
        });
        assert_eq!(foreman.retry.max_attempts, 9);
    }

    #[test]
    fn with_enact_config_is_stored() {
        let foreman = Foreman::new(
            "h".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(Recorder::default()),
        )
        .with_enact_config(EnactConfig { workers: 1 });
        assert_eq!(foreman.enact.workers, 1);
    }

    struct OverlapReconciler {
        gate: Arc<std::sync::Barrier>,
        both_arrived: Arc<std::sync::atomic::AtomicBool>,
        present: Mutex<BTreeMap<String, ContentId>>,
    }
    impl OverlapReconciler {
        fn new() -> Self {
            Self {
                gate: Arc::new(std::sync::Barrier::new(2)),
                both_arrived: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                present: Mutex::new(BTreeMap::new()),
            }
        }
    }
    impl Reconciler for OverlapReconciler {
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            if glyph.key().starts_with("apt:latch") {
                self.gate.wait();
                self.both_arrived
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            self.present.lock().unwrap().insert(glyph.key(), cid);
            Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: crate::reconciler::inverse_of(glyph),
                changed: true,
            })
        }
        fn reverse(&self, _outcome: &Outcome) -> EnactResult<()> {
            Ok(())
        }
    }

    #[test]
    fn two_independent_units_enact_concurrently() {
        let rec = Arc::new(OverlapReconciler::new());
        let arrived = rec.both_arrived.clone();
        let f = Foreman::new(
            "host".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(rec.clone()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        })
        .with_enact_config(EnactConfig { workers: 2 });
        let scroll = {
            let mut s = branch(
                "host",
                vec![
                    leaf("a", vec![apt("latch-a")]),
                    leaf("b", vec![apt("latch-b")]),
                ],
            );
            s.name = "host".into();
            s
        };
        let bytes = manifest_of(vec![scroll]);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f.apply_manifest(&bytes).map(|_| ()));
        });
        let done = rx.recv_timeout(std::time::Duration::from_secs(5));
        assert!(
            done.is_ok(),
            "the reconcile completed (the two units met at the barrier)"
        );
        assert!(
            arrived.load(std::sync::atomic::Ordering::SeqCst),
            "both units were inside apply simultaneously — genuine overlap, not interleaving"
        );
    }

    struct ConcurrencyWitnessReconciler {
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
        max_seen: Arc<std::sync::atomic::AtomicUsize>,
        present: Mutex<BTreeMap<String, ContentId>>,
    }
    impl ConcurrencyWitnessReconciler {
        fn new() -> Self {
            Self {
                in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                max_seen: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                present: Mutex::new(BTreeMap::new()),
            }
        }
    }
    impl Reconciler for ConcurrencyWitnessReconciler {
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            if glyph.key().starts_with("apt:latch") {
                let now = self
                    .in_flight
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                self.max_seen
                    .fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                for _ in 0..50_000 {
                    std::hint::spin_loop();
                }
                self.in_flight
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            self.present.lock().unwrap().insert(glyph.key(), cid);
            Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: crate::reconciler::inverse_of(glyph),
                changed: true,
            })
        }
        fn reverse(&self, _outcome: &Outcome) -> EnactResult<()> {
            Ok(())
        }
    }

    #[test]
    fn workers_one_never_overlaps_units() {
        let rec = Arc::new(ConcurrencyWitnessReconciler::new());
        let max = rec.max_seen.clone();
        let f = Foreman::new(
            "host".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(rec.clone()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        })
        .with_enact_config(EnactConfig { workers: 1 });
        let scroll = branch(
            "host",
            vec![
                leaf("a", vec![apt("latch-a")]),
                leaf("b", vec![apt("latch-b")]),
                leaf("c", vec![apt("latch-c")]),
            ],
        );
        let report = f.apply_manifest(&manifest_of(vec![scroll])).unwrap();
        assert_eq!(report.units.len(), 3, "every unit still settles serially");
        assert_eq!(
            max.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "workers = 1 never runs two units' applies at once — today's serial behavior"
        );
    }

    struct RollbackVsEnactReconciler {
        release_slow: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        slow_recv: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        reversing_started: Arc<std::sync::atomic::AtomicBool>,
        slow_in_apply: Arc<std::sync::atomic::AtomicBool>,
        present: Mutex<BTreeMap<String, ContentId>>,
    }
    impl RollbackVsEnactReconciler {
        fn new() -> Self {
            let (tx, rx) = std::sync::mpsc::channel();
            Self {
                release_slow: Mutex::new(Some(tx)),
                slow_recv: Mutex::new(Some(rx)),
                reversing_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                slow_in_apply: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                present: Mutex::new(BTreeMap::new()),
            }
        }
    }
    impl Reconciler for RollbackVsEnactReconciler {
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            let key = glyph.key();
            if key == "apt:b-slow" {
                self.slow_in_apply
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let rx = self.slow_recv.lock().unwrap().take();
                if let Some(rx) = rx {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                }
            }
            if key == "apt:a-bad" {
                return Err(EnactError::Fatal("scripted fatal for apt:a-bad".into()));
            }
            self.present.lock().unwrap().insert(key, cid);
            Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: crate::reconciler::inverse_of(glyph),
                changed: true,
            })
        }
        fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
            self.reversing_started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(tx) = self.release_slow.lock().unwrap().take() {
                let _ = tx.send(());
            }
            self.present.lock().unwrap().remove(&outcome.op.key());
            Ok(())
        }
    }

    #[test]
    fn a_units_rollback_reverses_only_its_own_steps_while_a_sibling_is_mid_enact() {
        let rec = Arc::new(RollbackVsEnactReconciler::new());
        let slow_in_apply = rec.slow_in_apply.clone();
        let reversing = rec.reversing_started.clone();
        let witness = rec.clone();
        let f = Foreman::new(
            "host".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(rec.clone()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            on_exhaust: OnExhaustConfig::Rollback,
            ..Default::default()
        })
        .with_enact_config(EnactConfig { workers: 2 });
        let scroll = branch(
            "host",
            vec![
                leaf("bunit", vec![apt("b-slow")]),
                leaf("aunit", vec![apt("a-good"), apt("a-bad")]),
            ],
        );
        let bytes = manifest_of(vec![scroll]);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f.apply_manifest(&bytes));
        });
        let done = rx.recv_timeout(std::time::Duration::from_secs(10));
        let report = done
            .expect("the reconcile completed (b-slow released by a-good's reverse)")
            .unwrap();
        assert!(
            slow_in_apply.load(std::sync::atomic::Ordering::SeqCst),
            "the sibling was genuinely inside its apply"
        );
        assert!(
            reversing.load(std::sync::atomic::Ordering::SeqCst),
            "the failing unit rolled back"
        );
        let keys: Vec<String> = witness.present.lock().unwrap().keys().cloned().collect();
        assert!(
            !keys.contains(&"apt:a-good".to_string()),
            "the failing unit reversed its own applied glyph, got {keys:?}"
        );
        assert!(
            keys.contains(&"apt:b-slow".to_string()),
            "the concurrent sibling's applied glyph survived the other unit's rollback, got {keys:?}"
        );
        let aunit = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "aunit")
            .unwrap();
        assert_eq!(aunit.outcome, UnitOutcome::RolledBack);
        let bunit = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "bunit")
            .unwrap();
        assert_eq!(bunit.outcome, UnitOutcome::Settled);
    }

    #[test]
    fn applies_only_this_hosts_scroll() {
        let rec = Arc::new(Recorder::default());
        let f = foreman("h1", Box::new(rec.clone()));
        let bytes = manifest_of(vec![
            leaf("h1", vec![apt("nginx")]),
            leaf("h2", vec![apt("other")]),
        ]);
        let report = f.apply_manifest(&bytes).unwrap();

        assert_eq!(report.revision.kind, RevisionKind::Reconcile);
        assert_eq!(rec.calls(), vec!["apply apt:nginx"]);
        assert_eq!(f.revisions().unwrap().len(), 2);
    }

    #[test]
    fn missing_host_scroll_is_empty_reconcile() {
        let rec = Arc::new(Recorder::default());
        let f = foreman("h1", Box::new(rec.clone()));
        let bytes = manifest_of(vec![leaf("h2", vec![apt("other")])]);
        f.apply_manifest(&bytes).unwrap();
        assert!(rec.calls().is_empty());
    }

    #[test]
    fn reapplying_same_scroll_is_noop_but_still_journals() {
        let rec = Arc::new(Recorder::default());
        let f = foreman("h1", Box::new(rec.clone()));
        let bytes = manifest_of(vec![leaf("h1", vec![apt("nginx")])]);
        f.apply_manifest(&bytes).unwrap();
        rec.calls.lock().unwrap().clear();
        f.apply_manifest(&bytes).unwrap();
        assert!(rec.calls().is_empty(), "a Noop enacts no side effect");
        assert_eq!(f.revisions().unwrap().len(), 3);
    }

    #[test]
    fn removed_glyph_is_reversed() {
        let rec = Arc::new(Recorder::default());
        let f = foreman("h1", Box::new(rec.clone()));
        f.apply_manifest(&manifest_of(vec![leaf(
            "h1",
            vec![apt("nginx"), apt("pg")],
        )]))
        .unwrap();
        rec.calls.lock().unwrap().clear();
        f.apply_manifest(&manifest_of(vec![leaf("h1", vec![apt("nginx")])]))
            .unwrap();
        assert!(rec.calls().contains(&"reverse apt:pg".to_string()));
    }

    #[test]
    fn empty_scroll_removes_everything() {
        let rec = Arc::new(Recorder::default());
        let f = foreman("h1", Box::new(rec.clone()));
        f.apply_manifest(&manifest_of(vec![leaf("h1", vec![apt("nginx")])]))
            .unwrap();
        rec.calls.lock().unwrap().clear();
        f.apply_manifest(&manifest_of(vec![leaf("h1", vec![])]))
            .unwrap();
        assert_eq!(rec.calls(), vec!["reverse apt:nginx"]);
        assert!(f.applied_state().unwrap().unwrap().outcomes.is_empty());
    }

    #[test]
    fn retryable_failures_are_retried_until_success() {
        let flaky = Arc::new(FlakyThenOk::new(2));
        let f = foreman("h1", Box::new(flaky.clone()));
        f.apply_manifest(&manifest_of(vec![leaf("h1", vec![apt("app")])]))
            .unwrap();
        assert_eq!(*flaky.calls.lock().unwrap(), 3);
    }

    #[test]
    fn no_retry_config_attempts_once() {
        let failing = Arc::new(Failing::new(EnactError::Retryable));
        let f = Foreman::new(
            "h1".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(failing.clone()),
        )
        .with_retry_config(retry_config(1));
        let report = f
            .apply_manifest(&manifest_of(vec![leaf("h1", vec![apt("app")])]))
            .unwrap();
        assert_eq!(report.outcome, TopOutcome::RolledBack);
        assert_eq!(failing.calls(), 1);
    }

    #[test]
    fn exhausted_retries_report_and_roll_back_by_default() {
        let failing = Arc::new(Failing::new(EnactError::Retryable));
        let f = foreman("h1", Box::new(failing.clone()));
        let report = f
            .apply_manifest(&manifest_of(vec![leaf("h1", vec![apt("app")])]))
            .unwrap();
        assert_eq!(report.outcome, TopOutcome::RolledBack);
        assert_eq!(
            report.units[0].failures[0].class,
            FailClassReport::RetriesExhausted
        );
        assert_eq!(failing.calls(), 3);
        assert!(f.applied_state().unwrap().unwrap().outcomes.is_empty());
        assert_eq!(f.revisions().unwrap().len(), 2);
    }

    #[test]
    fn fatal_failure_is_not_retried_and_rolls_back_by_default() {
        let failing = Arc::new(Failing::new(EnactError::Fatal));
        let f = foreman("h1", Box::new(failing.clone()));
        let report = f
            .apply_manifest(&manifest_of(vec![leaf("h1", vec![apt("app")])]))
            .unwrap();
        assert_eq!(report.outcome, TopOutcome::RolledBack);
        assert_eq!(report.units[0].failures[0].class, FailClassReport::Fatal);
        assert_eq!(failing.calls(), 1);
        assert!(f.applied_state().unwrap().unwrap().outcomes.is_empty());
        assert_eq!(f.revisions().unwrap().len(), 2);
    }

    struct HostModel {
        present: Mutex<BTreeMap<String, ContentId>>,
        calls: Mutex<Vec<String>>,
    }
    impl HostModel {
        fn new() -> Self {
            Self {
                present: Mutex::new(BTreeMap::new()),
                calls: Mutex::new(vec![]),
            }
        }
        fn present_keys(&self) -> Vec<String> {
            self.present.lock().unwrap().keys().cloned().collect()
        }
    }
    impl Reconciler for HostModel {
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            let key = glyph.key();
            let mut present = self.present.lock().unwrap();
            let already = present.get(&key) == Some(&cid);
            present.insert(key.clone(), cid);
            self.calls.lock().unwrap().push(format!("apply {key}"));
            Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: if already {
                    Inverse::Nothing
                } else {
                    crate::reconciler::inverse_of(glyph)
                },
                changed: !already,
            })
        }
        fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
            match &outcome.inverse {
                Inverse::Nothing => {}
                _ => {
                    self.present.lock().unwrap().remove(&outcome.op.key());
                }
            }
            self.calls
                .lock()
                .unwrap()
                .push(format!("reverse {}", outcome.op.key()));
            Ok(())
        }
    }

    #[test]
    fn reapply_preserves_real_inverses_so_later_removal_reverts_host() {
        let host = Arc::new(HostModel::new());
        let f = foreman("h1", Box::new(host.clone()));

        let s = manifest_of(vec![leaf("h1", vec![apt("nginx")])]);
        f.apply_manifest(&s).unwrap();
        f.apply_manifest(&s).unwrap();

        let stored = f.applied_state().unwrap().unwrap();
        let nginx = stored
            .outcomes
            .iter()
            .find(|o| o.op.key() == "apt:nginx")
            .unwrap();
        assert_eq!(
            nginx.inverse,
            Inverse::RemoveAptPackage {
                name: "nginx".into()
            },
            "re-apply must not overwrite the real inverse with Nothing"
        );

        f.apply_manifest(&manifest_of(vec![leaf("h1", vec![])]))
            .unwrap();

        assert!(
            host.present_keys().is_empty(),
            "removal must revert the host"
        );
        assert!(host
            .calls
            .lock()
            .unwrap()
            .contains(&"reverse apt:nginx".to_string()));
        assert!(f.applied_state().unwrap().unwrap().outcomes.is_empty());
    }

    #[test]
    fn atomic_step_ord_reserves_disjoint_blocks() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let next = AtomicU64::new(0);
        let a = next.fetch_add(3, Ordering::SeqCst);
        let b = next.fetch_add(2, Ordering::SeqCst);
        assert_eq!(a, 0);
        assert_eq!(b, 3);
        assert_eq!(next.load(Ordering::SeqCst), 5);
        assert!(b >= a + 3, "the second block never overlaps the first");
    }

    #[test]
    fn a_failed_first_declarer_lets_the_next_unit_really_apply_a_shared_glyph() {
        struct FailFirstApply {
            present: Mutex<BTreeMap<String, ContentId>>,
            failed_keys: Mutex<Vec<String>>,
        }
        impl Reconciler for FailFirstApply {
            fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
                let key = glyph.key();
                let mut failed = self.failed_keys.lock().unwrap();
                if key == "apt:shared" && !failed.contains(&key) {
                    failed.push(key);
                    return Err(EnactError::Fatal("scripted first-apply failure".into()));
                }
                self.present.lock().unwrap().insert(key, cid);
                Ok(Outcome {
                    op: GlyphOp::Install {
                        cid,
                        glyph: glyph.clone(),
                    },
                    cid,
                    inverse: crate::reconciler::inverse_of(glyph),
                    changed: true,
                })
            }
            fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
                self.present.lock().unwrap().remove(&outcome.op.key());
                Ok(())
            }
        }
        let rec = Arc::new(FailFirstApply {
            present: Mutex::new(BTreeMap::new()),
            failed_keys: Mutex::new(Vec::new()),
        });
        let f = Foreman::new(
            "host".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(rec.clone()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            on_exhaust: OnExhaustConfig::Keep,
            base_delay_ms: 0,
            ..Default::default()
        })
        .with_enact_config(EnactConfig { workers: 1 });
        let scroll = branch(
            "host",
            vec![
                leaf("first", vec![apt("shared")]),
                leaf("second", vec![apt("shared")]),
            ],
        );
        let bytes = manifest_of(vec![scroll]);
        f.apply_manifest(&bytes).unwrap();

        assert!(
            rec.present.lock().unwrap().contains_key("apt:shared"),
            "the second unit really applies apt:shared after the first failed it"
        );
        let steps = f.planroom.wal_steps().unwrap();
        let real_dones: Vec<&WalStep> = steps
            .iter()
            .filter(|s| {
                s.glyph_key == "apt:shared"
                    && s.state == WalStepState::Done
                    && s.action == WalAction::Apply
            })
            .collect();
        assert_eq!(
            real_dones.len(),
            1,
            "exactly one Done bracket for apt:shared — the second unit's real apply"
        );
        assert!(
            !matches!(real_dones[0].inverse, Some(Inverse::Nothing) | None),
            "the surviving Done carries a real inverse, not the phantom Inverse::Nothing"
        );
        let outcomes = f.applied_state().unwrap().unwrap().outcomes;
        let shared: Vec<_> = outcomes
            .iter()
            .filter(|o| o.op.key() == "apt:shared")
            .collect();
        assert_eq!(shared.len(), 1);
        assert!(
            !matches!(shared[0].inverse, Inverse::Nothing),
            "the fold credits apt:shared to the real applier, never a phantom"
        );
    }

    #[test]
    fn a_shared_key_across_units_enacts_once_and_credits_the_rest() {
        let reconciler = ScriptedReconciler::new().ok_default();
        let foreman = foreman_with(reconciler).with_enact_config(EnactConfig { workers: 1 });
        let scroll = branch(
            "host",
            vec![
                leaf("first", vec![apt("podman"), apt("only-first")]),
                leaf("second", vec![apt("podman"), apt("only-second")]),
            ],
        );
        let report = foreman.apply_scroll(scroll).unwrap();
        let applies = foreman
            .rec
            .events()
            .iter()
            .filter(|e| e.as_str() == "apply apt:podman")
            .count();
        assert_eq!(
            applies, 1,
            "the shared apt:podman glyph is enacted exactly once across the two units"
        );
        assert!(applied_keys(&foreman).contains(&"apt:podman".to_string()));
        assert!(applied_keys(&foreman).contains(&"apt:only-first".to_string()));
        assert!(applied_keys(&foreman).contains(&"apt:only-second".to_string()));
        let first = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "first")
            .unwrap();
        let second = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "second")
            .unwrap();
        assert!(first.glyphs.iter().any(|g| g.glyph_key == "apt:podman"));
        assert!(
            second.glyphs.iter().any(|g| g.glyph_key == "apt:podman"),
            "the second unit still reports its own apt:podman bracket"
        );
    }

    #[test]
    fn the_projection_marks_a_shared_duplicate_and_names_its_owner() {
        let reconciler = ScriptedReconciler::new().ok_default();
        let foreman = foreman_with(reconciler).with_enact_config(EnactConfig { workers: 1 });
        let scroll = branch(
            "host",
            vec![
                leaf("first", vec![apt("podman")]),
                leaf("second", vec![apt("podman")]),
            ],
        );
        foreman.apply_scroll(scroll).unwrap();
        let id = foreman.foreman.latest_reconcile_id().unwrap().unwrap();
        let proj = foreman.foreman.progress_projection(id, 0).unwrap().unwrap();
        let first = proj
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "first")
            .unwrap();
        let second = proj
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "second")
            .unwrap();
        let first_podman = first
            .glyphs
            .iter()
            .find(|g| g.glyph_key == "apt:podman")
            .unwrap();
        let second_podman = second
            .glyphs
            .iter()
            .find(|g| g.glyph_key == "apt:podman")
            .unwrap();
        assert!(
            !first_podman.shared,
            "the first declarer does the real work, so it is not a shared duplicate"
        );
        assert!(
            second_podman.shared,
            "the second declarer of the same (key, cid) is a shared duplicate"
        );
        assert_eq!(
            second_podman.owner,
            Some(vec!["host".to_string(), "first".to_string()]),
            "the duplicate names the first declarer's unit_path as owner"
        );
    }

    #[test]
    fn a_credited_duplicate_projects_the_credited_state() {
        let reconciler = ScriptedReconciler::new().ok_default();
        let foreman = foreman_with(reconciler).with_enact_config(EnactConfig { workers: 1 });
        let scroll = branch(
            "host",
            vec![
                leaf("first", vec![apt("podman")]),
                leaf("second", vec![apt("podman")]),
            ],
        );
        foreman.apply_scroll(scroll).unwrap();
        let id = foreman.foreman.latest_reconcile_id().unwrap().unwrap();
        let proj = foreman.foreman.progress_projection(id, 0).unwrap().unwrap();
        let second = proj
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "second")
            .unwrap();
        let second_podman = second
            .glyphs
            .iter()
            .find(|g| g.glyph_key == "apt:podman")
            .unwrap();
        assert!(
            matches!(second_podman.state, crate::projection::GlyphState::Credited),
            "the crediting unit's terminal is Credited, not Applied: {:?}",
            second_podman.state
        );
    }

    fn room_gated_after_writing(
        gate_on: (&'static str, &'static str, WalStepState),
    ) -> (
        HookedPlanRoom,
        Arc<std::sync::atomic::AtomicBool>,
        std::sync::mpsc::Sender<()>,
    ) {
        let parked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let release = Mutex::new(Some(rx));
        let gate = Tripwire::armed();
        let parks = parked.clone();
        let room = HookedPlanRoom::new().after_wal_append(move |step| {
            let unit = step.unit_path.last().map(String::as_str).unwrap_or("");
            if gate_on == (unit, step.glyph_key.as_str(), step.state) && gate.trip() {
                parks.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(rx) = release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                }
            }
        });
        (room, parked, tx)
    }

    #[test]
    fn a_poll_between_the_credited_wal_write_and_the_credit_fact_still_reads_credited() {
        let (planroom, parked, release) =
            room_gated_after_writing(("second", "apt:podman", WalStepState::Done));
        let reconciler = Arc::new(ScriptedReconciler::new().ok_default());
        let foreman = Arc::new(
            Foreman::new("host".into(), Box::new(planroom), Box::new(reconciler))
                .with_retry_config(RetryConfig {
                    max_attempts: 3,
                    base_delay_ms: 0,
                    ..Default::default()
                })
                .with_enact_config(EnactConfig { workers: 1 }),
        );
        let scroll = branch(
            "host",
            vec![
                leaf("first", vec![apt("podman")]),
                leaf("second", vec![apt("podman")]),
            ],
        );
        let bytes = manifest_of(vec![scroll]);
        let f = foreman.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f.apply_manifest(&bytes));
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !parked.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the crediting write never parked at the gate"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let id = foreman
            .latest_reconcile_id()
            .unwrap()
            .expect("an attempt is open");
        let proj = foreman
            .progress_projection(id, 0)
            .unwrap()
            .expect("the attempt projects");
        let second = proj
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "second")
            .unwrap();
        let second_podman = second
            .glyphs
            .iter()
            .find(|g| g.glyph_key == "apt:podman")
            .unwrap();
        let observed_state = second_podman.state;

        let _ = release.send(());
        let done = rx.recv_timeout(std::time::Duration::from_secs(5));
        done.expect("the reconcile completed").unwrap();

        assert!(
            matches!(observed_state, crate::projection::GlyphState::Credited),
            "a poll racing the credited WAL commit read {observed_state:?}, not Credited"
        );
    }

    #[test]
    fn a_credited_duplicate_reports_the_credited_outcome() {
        let reconciler = ScriptedReconciler::new().ok_default();
        let foreman = foreman_with(reconciler).with_enact_config(EnactConfig { workers: 1 });
        let scroll = branch(
            "host",
            vec![
                leaf("first", vec![apt("podman")]),
                leaf("second", vec![apt("podman")]),
            ],
        );
        let report = foreman.apply_scroll(scroll).unwrap();
        let second = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "second")
            .unwrap();
        let line = second
            .glyphs
            .iter()
            .find(|g| g.glyph_key == "apt:podman")
            .unwrap();
        assert_eq!(
            line.outcome,
            GlyphOutcome::Credited,
            "the crediting unit's GlyphLine reports Credited, not Applied"
        );
    }

    #[test]
    fn only_the_enacting_unit_rollback_removes_a_shared_glyph() {
        let reconciler = ScriptedReconciler::new().fatal_on("apt:bad").ok_default();
        let foreman = foreman_with(reconciler).with_enact_config(EnactConfig { workers: 1 });
        let scroll = branch(
            "host",
            vec![
                leaf("second", vec![apt("shared"), apt("bad")]),
                leaf("later", vec![apt("shared")]),
            ],
        );
        let report = foreman.apply_scroll(scroll).unwrap();
        let second = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "second")
            .unwrap();
        let later = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "later")
            .unwrap();
        assert_eq!(
            second.outcome,
            UnitOutcome::RolledBack,
            "the enacting unit fails on apt:bad and rolls its own glyphs back, removing apt:shared"
        );
        assert_eq!(
            later.outcome,
            UnitOutcome::Settled,
            "the crediting unit settles: its credited bracket is a no-op it need not undo"
        );
        assert!(
            !applied_keys(&foreman).contains(&"apt:shared".to_string()),
            "the enacting unit's rollback removed the shared glyph exactly once"
        );
    }

    #[test]
    fn a_keep_unit_crediting_a_shared_glyph_stays_partial() {
        let reconciler = ScriptedReconciler::new().fatal_on("apt:down").ok_default();
        let foreman = foreman_with(reconciler).with_enact_config(EnactConfig { workers: 1 });
        let enacting = leaf("base", vec![apt("shared")]);
        let canary = leaf("canary", vec![apt("shared"), apt("down")]).with_policy(Policy {
            on_exhaust: Some(OnExhaust::Keep),
            ..Default::default()
        });
        let report = foreman
            .apply_scroll(branch("host", vec![enacting, canary]))
            .unwrap();
        let base = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "base")
            .unwrap();
        let canary_u = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "canary")
            .unwrap();
        assert_eq!(base.outcome, UnitOutcome::Settled);
        assert_eq!(canary_u.outcome, UnitOutcome::Partial);
        assert!(
            applied_keys(&foreman).contains(&"apt:shared".to_string()),
            "the shared glyph enacted by base stays applied; the canary kept its partial state"
        );
    }

    #[test]
    fn a_keep_canary_failing_a_shared_glyph_first_lets_the_sibling_apply_it() {
        struct FailFirstShared {
            present: Mutex<BTreeMap<String, ContentId>>,
            failed_keys: Mutex<Vec<String>>,
        }
        impl Reconciler for FailFirstShared {
            fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
                let key = glyph.key();
                let mut failed = self.failed_keys.lock().unwrap();
                if key == "apt:shared" && !failed.contains(&key) {
                    failed.push(key);
                    return Err(EnactError::Fatal("scripted first-apply failure".into()));
                }
                self.present.lock().unwrap().insert(key, cid);
                Ok(Outcome {
                    op: GlyphOp::Install {
                        cid,
                        glyph: glyph.clone(),
                    },
                    cid,
                    inverse: crate::reconciler::inverse_of(glyph),
                    changed: true,
                })
            }
            fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
                self.present.lock().unwrap().remove(&outcome.op.key());
                Ok(())
            }
        }
        let rec = Arc::new(FailFirstShared {
            present: Mutex::new(BTreeMap::new()),
            failed_keys: Mutex::new(Vec::new()),
        });
        let f = Foreman::new(
            "host".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(rec.clone()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            on_exhaust: OnExhaustConfig::Keep,
            base_delay_ms: 0,
            ..Default::default()
        })
        .with_enact_config(EnactConfig { workers: 1 });
        let canary = leaf("canary", vec![apt("shared")]);
        let sibling = leaf("sibling", vec![apt("shared")]);
        let report = f
            .apply_manifest(&manifest_of(vec![branch("host", vec![canary, sibling])]))
            .unwrap();
        let canary_u = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "canary")
            .unwrap();
        let sibling_u = report
            .units
            .iter()
            .find(|u| u.unit_path.last().unwrap() == "sibling")
            .unwrap();
        assert_eq!(
            canary_u.outcome,
            UnitOutcome::Partial,
            "the canary declares apt:shared first, fails it, and keeps its partial state"
        );
        assert_eq!(
            sibling_u.outcome,
            UnitOutcome::Settled,
            "the sibling really applies apt:shared after the canary failed it"
        );
        assert!(
            rec.present.lock().unwrap().contains_key("apt:shared"),
            "apt:shared is present on the host — the sibling installed it for real"
        );
    }

    #[test]
    fn a_noop_credited_by_a_sibling_does_not_shadow_the_real_inverse() {
        let reconciler = ScriptedReconciler::new().ok_default();
        let foreman = foreman_with(reconciler).with_enact_config(EnactConfig { workers: 1 });

        // Attempt 1: only "first" declares apt:shared — a real Install.
        let attempt1 = branch("host", vec![leaf("first", vec![apt("shared")])]);
        foreman.apply_scroll(attempt1).unwrap();
        let steps = foreman.foreman.planroom.wal_steps().unwrap();
        let real_dones: Vec<&WalStep> = steps
            .iter()
            .filter(|s| {
                s.glyph_key == "apt:shared"
                    && s.state == WalStepState::Done
                    && s.action == WalAction::Apply
            })
            .collect();
        assert_eq!(real_dones.len(), 1);
        assert!(!matches!(
            real_dones[0].inverse,
            Some(Inverse::Nothing) | None
        ));

        // Attempt 2: both "first" and "second" declare apt:shared at the same
        // cid — both plan a Noop against the fold from attempt 1.
        let attempt2 = branch(
            "host",
            vec![
                leaf("first", vec![apt("shared")]),
                leaf("second", vec![apt("shared")]),
            ],
        );
        foreman.apply_scroll(attempt2).unwrap();

        let applies_after_attempt2 = foreman
            .rec
            .events()
            .iter()
            .filter(|e| e.as_str() == "apply apt:shared")
            .count();
        assert_eq!(
            applies_after_attempt2, 1,
            "apt:shared is never re-applied by either Noop declarer"
        );

        let steps = foreman.foreman.planroom.wal_steps().unwrap();
        let dones_after_attempt2: Vec<&WalStep> = steps
            .iter()
            .filter(|s| {
                s.glyph_key == "apt:shared"
                    && s.state == WalStepState::Done
                    && s.action == WalAction::Apply
            })
            .collect();
        assert_eq!(
            dones_after_attempt2.len(),
            1,
            "a Noop writes no WAL step, on either side of the shared pair, so no new Done row for apt:shared appears"
        );
        let outcomes = foreman.foreman.applied_state().unwrap().unwrap().outcomes;
        let shared = outcomes
            .iter()
            .find(|o| o.op.key() == "apt:shared")
            .expect("apt:shared is still in the applied set after two Noops");
        assert!(
            !matches!(shared.inverse, Inverse::Nothing),
            "the fold's latest inverse for apt:shared is still attempt 1's real inverse, \
             not a credited Noop's Inverse::Nothing"
        );

        // Attempt 3: drop apt:shared everywhere — Remove folds the latest
        // inverse and must reverse the real one, not Inverse::Nothing.
        let attempt3 = branch("host", vec![leaf("first", vec![]), leaf("second", vec![])]);
        foreman.apply_scroll(attempt3).unwrap();

        assert!(
            foreman
                .rec
                .events()
                .iter()
                .any(|e| e.as_str() == "reverse apt:shared"),
            "the reconciler's real reverse was invoked for apt:shared, not skipped over Inverse::Nothing"
        );
        assert!(
            !applied_keys(&foreman).contains(&"apt:shared".to_string()),
            "dropping apt:shared actually removes it from the host — no inverse loss"
        );
    }

    #[test]
    fn resolve_retry_uses_config_when_no_policy() {
        let base = RetryConfig {
            max_attempts: 5,
            ..Default::default()
        };
        let eff = super::resolve_retry(&base, &[]);
        assert_eq!(eff.max_attempts, 5);
        assert_eq!(eff.on_exhaust, OnExhaustConfig::Rollback);
    }

    #[test]
    fn resolve_retry_leaf_overrides_ancestor_overrides_config() {
        let base = RetryConfig {
            max_attempts: 5,
            ..Default::default()
        };
        let ancestor = Policy {
            max_attempts: Some(8),
            on_exhaust: Some(OnExhaust::Rollback),
            ..Policy::default()
        };
        let leaf = Policy {
            on_exhaust: Some(OnExhaust::Keep),
            ..Policy::default()
        };
        let eff = super::resolve_retry(&base, &[&ancestor, &leaf]);
        assert_eq!(eff.max_attempts, 8);
        assert_eq!(eff.on_exhaust, OnExhaustConfig::Keep);
    }

    #[test]
    fn partial_failure_rolls_back_applied_outcomes() {
        struct FailSecond {
            calls: Mutex<u32>,
            reversed: Mutex<Vec<String>>,
        }
        impl Reconciler for FailSecond {
            fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
                let mut c = self.calls.lock().unwrap();
                *c += 1;
                if *c == 2 {
                    return Err(EnactError::Fatal("boom".into()));
                }
                Ok(Outcome {
                    op: GlyphOp::Install {
                        cid,
                        glyph: glyph.clone(),
                    },
                    cid,
                    inverse: crate::reconciler::inverse_of(glyph),
                    changed: true,
                })
            }
            fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
                self.reversed.lock().unwrap().push(outcome.op.key());
                Ok(())
            }
        }
        let rec = Arc::new(FailSecond {
            calls: Mutex::new(0),
            reversed: Mutex::new(vec![]),
        });
        let f = foreman("h1", Box::new(rec.clone()));
        let report = f
            .apply_manifest(&manifest_of(vec![leaf("h1", vec![apt("a"), apt("b")])]))
            .unwrap();
        assert_eq!(report.outcome, TopOutcome::RolledBack);
        assert_eq!(*rec.reversed.lock().unwrap(), vec!["apt:a".to_string()]);
        assert!(f.applied_state().unwrap().unwrap().outcomes.is_empty());
    }

    /// A fake host modelling the real apt/batch semantics: `prepare` batch-installs
    /// every apt `Install` name absent from the host, reporting the freshly
    /// installed ones in `batch_installed`; a later per-unit `apply` of an apt
    /// glyph observes it already installed and returns `changed = false`/
    /// `Inverse::Nothing` (the exact idempotence that opened the rollback gap).
    /// Non-apt glyphs apply normally, with a scripted `Fatal` per key. `reverse`
    /// records the call and removes the package/glyph from the host set, so a
    /// rollback that removes a batch-installed package is observable.
    struct BatchHost {
        installed: Mutex<std::collections::BTreeSet<String>>,
        present: Mutex<BTreeMap<String, ContentId>>,
        fatal: Mutex<Vec<String>>,
        reversed: Mutex<Vec<(String, Inverse)>>,
        applies: Mutex<Vec<String>>,
    }
    impl BatchHost {
        fn new() -> Self {
            Self {
                installed: Mutex::new(std::collections::BTreeSet::new()),
                present: Mutex::new(BTreeMap::new()),
                fatal: Mutex::new(Vec::new()),
                reversed: Mutex::new(Vec::new()),
                applies: Mutex::new(Vec::new()),
            }
        }
        fn fatal_on(self, key: &str) -> Self {
            self.fatal.lock().unwrap().push(key.into());
            self
        }
    }
    impl Reconciler for BatchHost {
        fn prepare(&self, ops: &[GlyphOp]) -> EnactResult<crate::reconciler::PrepareOutcome> {
            let mut installed = self.installed.lock().unwrap();
            let mut batch_installed = std::collections::HashSet::new();
            for op in ops {
                if let GlyphOp::Install {
                    glyph: Glyph::AptPackage { name },
                    ..
                } = op
                {
                    if installed.insert(name.clone()) {
                        batch_installed.insert(name.clone());
                    }
                }
            }
            Ok(crate::reconciler::PrepareOutcome {
                batch_installed,
                ..Default::default()
            })
        }
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            let key = glyph.key();
            self.applies.lock().unwrap().push(key.clone());
            if self.fatal.lock().unwrap().iter().any(|k| k == &key) {
                return Err(EnactError::Fatal(format!("scripted fatal for {key}")));
            }
            if let Glyph::AptPackage { name } = glyph {
                let mut installed = self.installed.lock().unwrap();
                let already = installed.contains(name);
                installed.insert(name.clone());
                self.present.lock().unwrap().insert(key.clone(), cid);
                return Ok(Outcome {
                    op: GlyphOp::Install {
                        cid,
                        glyph: glyph.clone(),
                    },
                    cid,
                    inverse: if already {
                        Inverse::Nothing
                    } else {
                        crate::reconciler::inverse_of(glyph)
                    },
                    changed: !already,
                });
            }
            self.present.lock().unwrap().insert(key.clone(), cid);
            Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: crate::reconciler::inverse_of(glyph),
                changed: true,
            })
        }
        fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
            let key = outcome.op.key();
            self.reversed
                .lock()
                .unwrap()
                .push((key.clone(), outcome.inverse.clone()));
            if let Inverse::RemoveAptPackage { name } = &outcome.inverse {
                self.installed.lock().unwrap().remove(name);
            }
            self.present.lock().unwrap().remove(&key);
            Ok(())
        }
    }

    #[test]
    fn a_units_rollback_removes_a_batch_installed_package() {
        let host = Arc::new(BatchHost::new().fatal_on("systemd:doomed"));
        let f = Foreman::new(
            "host".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(host.clone()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        });
        let scroll = leaf(
            "host",
            vec![
                apt("podman"),
                Glyph::SystemdService {
                    unit: "doomed".into(),
                },
            ],
        );
        let report = f.apply_manifest(&manifest_of(vec![scroll])).unwrap();

        assert_eq!(report.outcome, TopOutcome::RolledBack);
        assert!(
            host.reversed
                .lock()
                .unwrap()
                .iter()
                .any(|(k, inv)| k == "apt:podman"
                    && matches!(inv, Inverse::RemoveAptPackage { name } if name == "podman")),
            "the on_exhaust rollback reverses apt:podman with the real RemoveAptPackage, \
             removing the batch-installed package"
        );
        assert!(
            !host.installed.lock().unwrap().contains("podman"),
            "the batch-installed podman is removed from the host by the rollback"
        );
    }

    #[test]
    fn exactly_one_declarer_claims_a_batch_installed_package() {
        let host = Arc::new(BatchHost::new());
        let f = Foreman::new(
            "host".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(host.clone()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        })
        .with_enact_config(EnactConfig { workers: 1 });
        let scroll = branch(
            "host",
            vec![
                leaf("first", vec![apt("podman")]),
                leaf("second", vec![apt("podman")]),
            ],
        );
        f.apply_manifest(&manifest_of(vec![scroll])).unwrap();

        let steps = f.planroom.wal_steps().unwrap();
        let dones: Vec<&WalStep> = steps
            .iter()
            .filter(|s| {
                s.glyph_key == "apt:podman"
                    && s.state == WalStepState::Done
                    && s.action == WalAction::Apply
            })
            .collect();
        assert_eq!(
            dones.len(),
            2,
            "both units record their own apt:podman bracket"
        );
        let real: Vec<&&WalStep> = dones
            .iter()
            .filter(|s| {
                s.changed == Some(true)
                    && matches!(&s.inverse, Some(Inverse::RemoveAptPackage { name }) if name == "podman")
            })
            .collect();
        assert_eq!(
            real.len(),
            1,
            "exactly one bracket carries changed=true + the real RemoveAptPackage inverse (the claimer)"
        );
        let credited: Vec<&&WalStep> = dones
            .iter()
            .filter(|s| s.changed == Some(false) && matches!(s.inverse, Some(Inverse::Nothing)))
            .collect();
        assert_eq!(
            credited.len(),
            1,
            "the other bracket credits: changed=false + Inverse::Nothing"
        );
        assert!(
            host.applies
                .lock()
                .unwrap()
                .iter()
                .all(|k| k != "apt:podman"),
            "the claim reads the batch's install; apt:podman is never re-applied per-unit"
        );
    }

    #[test]
    fn a_batch_failed_package_is_claimed_by_its_own_real_apply_not_the_batch() {
        // podman installs in the batch; nope is NOT installed by the batch, so it
        // is absent from `batch_installed` and its per-unit apply records the real
        // inverse the ordinary way (ADR 0034 §2, hardening 2) — no double-claim.
        struct PartialBatchHost {
            installed: Mutex<std::collections::BTreeSet<String>>,
            applies: Mutex<Vec<String>>,
        }
        impl Reconciler for PartialBatchHost {
            fn prepare(&self, ops: &[GlyphOp]) -> EnactResult<crate::reconciler::PrepareOutcome> {
                let mut installed = self.installed.lock().unwrap();
                let mut batch_installed = std::collections::HashSet::new();
                for op in ops {
                    if let GlyphOp::Install {
                        glyph: Glyph::AptPackage { name },
                        ..
                    } = op
                    {
                        if name == "nope" {
                            continue;
                        }
                        if installed.insert(name.clone()) {
                            batch_installed.insert(name.clone());
                        }
                    }
                }
                Ok(crate::reconciler::PrepareOutcome {
                    batch_installed,
                    ..Default::default()
                })
            }
            fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
                let key = glyph.key();
                self.applies.lock().unwrap().push(key.clone());
                if let Glyph::AptPackage { name } = glyph {
                    let mut installed = self.installed.lock().unwrap();
                    let already = installed.contains(name);
                    installed.insert(name.clone());
                    return Ok(Outcome {
                        op: GlyphOp::Install {
                            cid,
                            glyph: glyph.clone(),
                        },
                        cid,
                        inverse: if already {
                            Inverse::Nothing
                        } else {
                            crate::reconciler::inverse_of(glyph)
                        },
                        changed: !already,
                    });
                }
                Ok(Outcome {
                    op: GlyphOp::Install {
                        cid,
                        glyph: glyph.clone(),
                    },
                    cid,
                    inverse: crate::reconciler::inverse_of(glyph),
                    changed: true,
                })
            }
            fn reverse(&self, _outcome: &Outcome) -> EnactResult<()> {
                Ok(())
            }
        }
        let host = Arc::new(PartialBatchHost {
            installed: Mutex::new(std::collections::BTreeSet::new()),
            applies: Mutex::new(Vec::new()),
        });
        let f = Foreman::new(
            "host".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(host.clone()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        });
        let scroll = leaf("host", vec![apt("podman"), apt("nope")]);
        f.apply_manifest(&manifest_of(vec![scroll])).unwrap();

        assert!(
            host.applies.lock().unwrap().iter().any(|k| k == "apt:nope"),
            "the batch-failed nope is applied for real per-unit"
        );
        assert!(
            host.applies
                .lock()
                .unwrap()
                .iter()
                .all(|k| k != "apt:podman"),
            "the batch-installed podman is claimed, never re-applied"
        );
        let steps = f.planroom.wal_steps().unwrap();
        let nope_real = steps.iter().any(|s| {
            s.glyph_key == "apt:nope"
                && s.state == WalStepState::Done
                && matches!(&s.inverse, Some(Inverse::RemoveAptPackage { name }) if name == "nope")
        });
        assert!(
            nope_real,
            "apt:nope's real per-unit apply records the RemoveAptPackage inverse"
        );
        let podman_claimed = steps
            .iter()
            .filter(|s| {
                s.glyph_key == "apt:podman"
                    && s.state == WalStepState::Done
                    && matches!(&s.inverse, Some(Inverse::RemoveAptPackage { name }) if name == "podman")
            })
            .count();
        assert_eq!(
            podman_claimed, 1,
            "apt:podman is claimed exactly once — no double-claim"
        );
    }

    #[test]
    fn on_exhaust_rollback_reverses_a_batch_installed_package_when_the_fallback_partially_failed() {
        // Mirrors the real `HostReconciler::prepare`: the batch (and its per-glyph
        // fallback) partially fails — podman installs, nope does not — and
        // `prepare` still returns `Ok` carrying podman in `batch_installed`, the
        // dpkg-verified receipt, rather than discarding it on the swallowed error.
        // `apply` mirrors `BatchHost`: an apt glyph already present on the host
        // (the batch's doing) reports `changed = false`/`Inverse::Nothing`, the
        // exact idempotence that makes the foreman's claim the only path to a
        // real `RemoveAptPackage` bracket.
        struct PartiallyFailingFallbackHost {
            installed: Mutex<std::collections::BTreeSet<String>>,
            reversed: Mutex<Vec<(String, Inverse)>>,
        }
        impl Reconciler for PartiallyFailingFallbackHost {
            fn prepare(&self, _ops: &[GlyphOp]) -> EnactResult<crate::reconciler::PrepareOutcome> {
                let mut installed = self.installed.lock().unwrap();
                installed.insert("podman".into());
                let mut batch_installed = std::collections::HashSet::new();
                batch_installed.insert("podman".to_string());
                Ok(crate::reconciler::PrepareOutcome {
                    batch_installed,
                    ..Default::default()
                })
            }
            fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
                if let Glyph::SystemdService { unit } = glyph {
                    if unit == "doomed" {
                        return Err(EnactError::Fatal("scripted fatal for doomed".into()));
                    }
                }
                if let Glyph::AptPackage { name } = glyph {
                    let mut installed = self.installed.lock().unwrap();
                    let already = installed.contains(name);
                    installed.insert(name.clone());
                    return Ok(Outcome {
                        op: GlyphOp::Install {
                            cid,
                            glyph: glyph.clone(),
                        },
                        cid,
                        inverse: if already {
                            Inverse::Nothing
                        } else {
                            crate::reconciler::inverse_of(glyph)
                        },
                        changed: !already,
                    });
                }
                Ok(Outcome {
                    op: GlyphOp::Install {
                        cid,
                        glyph: glyph.clone(),
                    },
                    cid,
                    inverse: crate::reconciler::inverse_of(glyph),
                    changed: true,
                })
            }
            fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
                let key = outcome.op.key();
                self.reversed
                    .lock()
                    .unwrap()
                    .push((key, outcome.inverse.clone()));
                if let Inverse::RemoveAptPackage { name } = &outcome.inverse {
                    self.installed.lock().unwrap().remove(name);
                }
                Ok(())
            }
        }
        let host = Arc::new(PartiallyFailingFallbackHost {
            installed: Mutex::new(std::collections::BTreeSet::new()),
            reversed: Mutex::new(Vec::new()),
        });
        let f = Foreman::new(
            "host".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(host.clone()),
        )
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        });
        let scroll = leaf(
            "host",
            vec![
                apt("podman"),
                Glyph::SystemdService {
                    unit: "doomed".into(),
                },
            ],
        );
        let report = f.apply_manifest(&manifest_of(vec![scroll])).unwrap();

        assert_eq!(report.outcome, TopOutcome::RolledBack);
        assert!(
            host.reversed
                .lock()
                .unwrap()
                .iter()
                .any(|(k, inv)| k == "apt:podman"
                    && matches!(inv, Inverse::RemoveAptPackage { name } if name == "podman")),
            "the on_exhaust rollback reverses apt:podman with the real RemoveAptPackage even \
             though the batch's per-glyph fallback partially failed this attempt"
        );
        assert!(
            !host.installed.lock().unwrap().contains("podman"),
            "the batch-installed podman is removed from the host by the rollback, not left \
             permanently untracked"
        );
    }

    // --- Task PLAN-1: the read-only dry run behind `POST /plan` ---

    fn actions(report: &PlanReport) -> Vec<(String, GlyphAction)> {
        report
            .ops
            .iter()
            .map(|op| (op.glyph_key.clone(), op.action))
            .collect()
    }

    #[test]
    fn a_plan_against_an_empty_wal_is_all_installs_in_source_order() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx"), apt("curl")])]);

        let report = foreman.foreman.plan_manifest(&bytes).unwrap();

        assert_eq!(report.host, "host");
        assert_eq!(
            report.against_revision,
            Some(1),
            "a host that has never applied anything still sits on the projected Init revision"
        );
        assert_eq!(
            actions(&report),
            vec![
                ("apt:nginx".to_string(), GlyphAction::Install),
                ("apt:curl".to_string(), GlyphAction::Install),
            ]
        );
        assert_eq!(
            report.summary,
            PlanSummary {
                install: 2,
                ..Default::default()
            }
        );
        assert_eq!(report.ops[0].unit_path, vec!["host".to_string()]);
        assert!(report.reloads.is_empty());
    }

    #[test]
    fn a_plan_after_a_revision_orders_the_unit_ops_first_and_the_vanished_removes_last() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        foreman
            .foreman
            .apply_manifest(&manifest_of(vec![branch(
                "host",
                vec![
                    leaf("web", vec![apt("nginx"), file("/etc/motd", "old")]),
                    leaf("legacy", vec![apt("telnetd")]),
                ],
            )]))
            .unwrap();

        let bytes = manifest_of(vec![branch(
            "host",
            vec![leaf(
                "web",
                vec![apt("nginx"), file("/etc/motd", "new"), apt("curl")],
            )],
        )]);
        let report = foreman.foreman.plan_manifest(&bytes).unwrap();

        assert_eq!(
            actions(&report),
            vec![
                ("apt:nginx".to_string(), GlyphAction::Noop),
                ("file:/etc/motd".to_string(), GlyphAction::Replace),
                ("apt:curl".to_string(), GlyphAction::Install),
                ("apt:telnetd".to_string(), GlyphAction::Remove),
            ]
        );
        assert_eq!(
            report.summary,
            PlanSummary {
                install: 1,
                replace: 1,
                remove: 1,
                noop: 1,
            }
        );
        assert_eq!(report.against_revision, Some(2));
        assert_eq!(
            report.ops[3].unit_path,
            vec!["host".to_string(), REMOVES_SEGMENT.to_string()],
            "a vanished unit's remove is grouped under its nearest surviving ancestor"
        );
        let replace = &report.ops[1];
        assert!(replace.old_cid.is_some());
        assert_ne!(replace.old_cid, replace.new_cid);
    }

    #[test]
    fn a_plan_predicts_a_restart_for_every_changed_unit_file_in_unit_name_order() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        foreman
            .foreman
            .apply_manifest(&manifest_of(vec![leaf(
                "host",
                vec![
                    file("/etc/systemd/system/quiet.service", "same"),
                    file("/etc/systemd/system/loud.service", "old"),
                ],
            )]))
            .unwrap();

        let bytes = manifest_of(vec![leaf(
            "host",
            vec![
                file("/etc/systemd/system/quiet.service", "same"),
                file("/etc/systemd/system/loud.service", "new"),
                file("/etc/systemd/system/fresh.service", "brand new"),
                file("/etc/motd", "not a unit file"),
            ],
        )]);
        let report = foreman.foreman.plan_manifest(&bytes).unwrap();

        assert_eq!(
            report
                .reloads
                .iter()
                .map(|r| (r.unit.clone(), r.kind, r.triggered_by.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "fresh.service".to_string(),
                    ReloadKind::Restart,
                    vec!["file:/etc/systemd/system/fresh.service".to_string()]
                ),
                (
                    "loud.service".to_string(),
                    ReloadKind::Restart,
                    vec!["file:/etc/systemd/system/loud.service".to_string()]
                ),
            ],
            "the unchanged unit file predicts nothing, and the rest are ordered by unit name exactly as enactment orders them"
        );
    }

    #[test]
    fn a_plan_predicts_a_reload_or_restart_for_every_notified_unit() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let bytes = manifest_of(vec![branch(
            "host",
            vec![notifying(
                leaf("nginx", vec![file("/etc/nginx/nginx.conf", "v1")]),
                &["nginx.service"],
            )],
        )]);
        let report = foreman.foreman.plan_manifest(&bytes).unwrap();
        assert_eq!(
            report
                .reloads
                .iter()
                .map(|r| (r.unit.clone(), r.kind, r.triggered_by.clone()))
                .collect::<Vec<_>>(),
            vec![(
                "nginx.service".to_string(),
                ReloadKind::ReloadOrRestart,
                vec!["file:/etc/nginx/nginx.conf".to_string()]
            )]
        );
    }

    #[test]
    fn a_plan_predicts_a_restart_where_a_notify_and_the_heuristic_name_one_unit() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let bytes = manifest_of(vec![branch(
            "host",
            vec![notifying(
                leaf("api", vec![file("/etc/systemd/system/api.service", "v1")]),
                &["api.service"],
            )],
        )]);
        let report = foreman.foreman.plan_manifest(&bytes).unwrap();
        assert_eq!(report.reloads.len(), 1);
        assert_eq!(report.reloads[0].kind, ReloadKind::Restart);
    }

    #[test]
    fn a_plan_that_removes_a_unit_predicts_no_reload_for_it() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let api = notifying(
            leaf(
                "api",
                vec![
                    file("/etc/systemd/system/api.service", "v1"),
                    Glyph::SystemdService {
                        unit: "api.service".into(),
                    },
                ],
            ),
            &["api.service"],
        );
        foreman.apply_scroll(branch("host", vec![api])).unwrap();

        let report = foreman
            .foreman
            .plan_manifest(&manifest_of(vec![leaf("host", vec![])]))
            .unwrap();

        assert!(
            report
                .ops
                .iter()
                .any(|op| op.glyph_key == "systemd:api.service"),
            "the plan does remove the unit"
        );
        assert!(
            report.reloads.is_empty(),
            "and predicts no poke for a unit it is deleting, exactly as enactment now skips it"
        );
    }

    #[test]
    fn removing_a_drop_in_still_restarts_the_unit_it_configures() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        foreman
            .apply_scroll(leaf(
                "host",
                vec![file(
                    "/etc/systemd/system/api.service.d/override.conf",
                    "v1",
                )],
            ))
            .unwrap();
        foreman.rec.restarts.lock().unwrap().clear();

        foreman.apply_scroll(leaf("host", vec![])).unwrap();

        assert_eq!(
            foreman.rec.restarts(),
            vec!["api.service".to_string()],
            "a drop-in removal leaves the unit standing with different config, \
             so it still wants the structural restart"
        );
    }

    #[test]
    fn a_no_change_plan_predicts_no_reloads() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let bytes = manifest_of(vec![branch(
            "host",
            vec![notifying(
                leaf("nginx", vec![file("/etc/nginx/nginx.conf", "v1")]),
                &["nginx.service"],
            )],
        )]);
        foreman.foreman.apply_manifest(&bytes).unwrap();
        let report = foreman.foreman.plan_manifest(&bytes).unwrap();
        assert!(
            report.reloads.is_empty(),
            "every op is a Noop, so nothing would change and nothing would be notified"
        );
    }

    #[test]
    fn a_plan_writes_nothing_to_the_journal() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        foreman
            .foreman
            .apply_manifest(&manifest_of(vec![leaf("host", vec![apt("nginx")])]))
            .unwrap();
        let steps_before = foreman.foreman.planroom.wal_steps().unwrap().len();
        let attempts_before = foreman.foreman.planroom.attempts().unwrap().len();
        let revisions_before = foreman.foreman.revisions().unwrap().len();
        let events_before = foreman.rec.events().len();

        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx"), apt("curl")])]);
        foreman.foreman.plan_manifest(&bytes).unwrap();
        foreman.foreman.plan_manifest(&bytes).unwrap();

        assert_eq!(
            foreman.foreman.planroom.wal_steps().unwrap().len(),
            steps_before
        );
        assert_eq!(
            foreman.foreman.planroom.attempts().unwrap().len(),
            attempts_before
        );
        assert_eq!(foreman.foreman.revisions().unwrap().len(), revisions_before);
        assert_eq!(
            foreman.rec.events().len(),
            events_before,
            "planning touches no reconciler"
        );
    }

    #[derive(Default)]
    struct ObserveCounter {
        calls: AtomicUsize,
    }
    impl Reconciler for ObserveCounter {
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: Inverse::Nothing,
                changed: true,
            })
        }
        fn reverse(&self, _outcome: &Outcome) -> EnactResult<()> {
            Ok(())
        }
        fn observe(&self, _ops: &[GlyphOp]) -> Observations {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Observations::default()
        }
    }

    fn foreman_sharing(room: Arc<MemoryPlanRoom>, reconciler: Box<dyn Reconciler>) -> Foreman {
        Foreman::new("host".into(), Box::new(room), reconciler).with_retry_config(retry_config(3))
    }

    #[test]
    fn a_journal_only_plan_never_calls_observe() {
        let counter = Arc::new(ObserveCounter::default());
        let foreman = foreman("host", Box::new(counter.clone()));
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);

        foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalOnly)
            .unwrap();

        assert_eq!(counter.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_host_plan_stamps_every_op_with_its_observation() {
        let nginx = apt("nginx");
        let curl = apt("curl");
        let nginx_cid = crate::reconcile::glyph_content_id(&nginx);
        let fake = FakeReconciler::new().preexisting(&nginx.key(), nginx_cid);
        let foreman = foreman("host", Box::new(fake));
        let bytes = manifest_of(vec![leaf("host", vec![nginx, curl])]);

        let report = foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .unwrap();

        let nginx_op = report
            .ops
            .iter()
            .find(|op| op.glyph_key == "apt:nginx")
            .unwrap();
        assert_eq!(nginx_op.observed, Some(Observed::Realized));
        assert_eq!(nginx_op.unobservable, None);

        let curl_op = report
            .ops
            .iter()
            .find(|op| op.glyph_key == "apt:curl")
            .unwrap();
        assert_eq!(curl_op.observed, Some(Observed::Absent));
    }

    #[test]
    fn a_host_plan_calls_observe_exactly_once_for_the_whole_scroll() {
        let counter = Arc::new(ObserveCounter::default());
        let foreman = foreman("host", Box::new(counter.clone()));
        foreman
            .apply_manifest(&manifest_of(vec![leaf("host", vec![apt("legacy")])]))
            .unwrap();

        let bytes = manifest_of(vec![branch(
            "host",
            vec![leaf("web", vec![apt("nginx"), apt("curl")])],
        )]);

        foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .unwrap();

        assert_eq!(counter.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_glyph_declared_in_three_units_counts_once_in_the_reality_summary() {
        let shared = apt("nginx");
        let cid = crate::reconcile::glyph_content_id(&shared);
        let fake = FakeReconciler::new().preexisting(&shared.key(), cid);
        let foreman = foreman("host", Box::new(fake));
        let bytes = manifest_of(vec![branch(
            "host",
            vec![
                leaf("a", vec![shared.clone()]),
                leaf("b", vec![shared.clone()]),
                leaf("c", vec![shared.clone()]),
            ],
        )]);

        let report = foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .unwrap();

        assert_eq!(
            report.ops.len(),
            3,
            "the plan still lists the op once per declaring unit"
        );
        let reality = report.reality.unwrap();
        assert_eq!(reality.realized, 1);
    }

    #[test]
    fn a_remove_whose_resource_is_gone_counts_as_already_gone() {
        let telnetd = apt("telnetd");
        let room = Arc::new(MemoryPlanRoom::new());
        foreman_sharing(room.clone(), Box::new(FakeReconciler::new()))
            .apply_manifest(&manifest_of(vec![leaf("host", vec![telnetd.clone()])]))
            .unwrap();
        let foreman = foreman_sharing(room, Box::new(FakeReconciler::new()));

        let report = foreman
            .plan_manifest_scoped(
                &manifest_of(vec![leaf("host", vec![])]),
                PlanScope::JournalAndHost,
            )
            .unwrap();

        let reality = report.reality.unwrap();
        assert_eq!(reality.already_gone, 1);
        assert_eq!(reality.still_present, 0);
    }

    #[test]
    fn a_remove_whose_resource_remains_counts_as_still_present() {
        let telnetd = apt("telnetd");
        let cid = crate::reconcile::glyph_content_id(&telnetd);
        let room = Arc::new(MemoryPlanRoom::new());
        foreman_sharing(room.clone(), Box::new(FakeReconciler::new()))
            .apply_manifest(&manifest_of(vec![leaf("host", vec![telnetd.clone()])]))
            .unwrap();
        let foreman = foreman_sharing(
            room,
            Box::new(FakeReconciler::new().preexisting(&telnetd.key(), cid)),
        );

        let report = foreman
            .plan_manifest_scoped(
                &manifest_of(vec![leaf("host", vec![])]),
                PlanScope::JournalAndHost,
            )
            .unwrap();

        let reality = report.reality.unwrap();
        assert_eq!(reality.still_present, 1);
        assert_eq!(reality.already_gone, 0);
    }

    #[test]
    fn a_host_that_already_holds_every_glyph_reports_host_already_matches() {
        let glyphs = vec![apt("nginx"), apt("curl"), file("/etc/motd", "hello")];
        let fake = glyphs.iter().fold(FakeReconciler::new(), |f, g| {
            f.preexisting(&g.key(), crate::reconcile::glyph_content_id(g))
        });
        let foreman = foreman("host", Box::new(fake));
        let bytes = manifest_of(vec![leaf("host", glyphs)]);

        let report = foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .unwrap();

        assert_eq!(
            report.against_revision,
            Some(1),
            "a host that has never applied anything still sits on the projected Init revision"
        );
        assert_eq!(report.summary.install, 3);
        let reality = report.reality.unwrap();
        assert_eq!(reality.realized, 3);
        assert_eq!(reality.divergent, 0);
        assert!(reality.host_already_matches);
    }

    #[test]
    fn one_unknown_glyph_denies_host_already_matches() {
        let nginx = apt("nginx");
        let curl = apt("curl");
        let nginx_cid = crate::reconcile::glyph_content_id(&nginx);
        let curl_cid = crate::reconcile::glyph_content_id(&curl);
        let sealed = Glyph::Filesystem {
            path: "/etc/app/creds.conf".into(),
            entry: Entry::File {
                contents: scroll_format::Text::composed(vec![scroll_format::Chunk::Hole(
                    scroll_format::Secret::Sealed {
                        key_id: "6fb6c6005355abf3".to_string(),
                        ciphertext: vec![0; 32],
                    },
                )]),
                perms: scroll_format::Perms {
                    mode: 0o600,
                    owner: None,
                    group: None,
                },
            },
        };

        let fake = FakeReconciler::new()
            .with_keyring(Keyring::without_key())
            .preexisting(&nginx.key(), nginx_cid)
            .preexisting(&curl.key(), curl_cid);
        let foreman = foreman("host", Box::new(fake));
        let bytes = manifest_of(vec![leaf("host", vec![nginx, curl, sealed])]);

        let report = foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .unwrap();

        let reality = report.reality.unwrap();
        assert_eq!(reality.realized, 2);
        assert_eq!(reality.unknown, 1);
        assert!(!reality.host_already_matches);
    }

    #[test]
    fn one_still_present_remove_denies_host_already_matches() {
        let nginx = apt("nginx");
        let telnetd = apt("telnetd");
        let nginx_cid = crate::reconcile::glyph_content_id(&nginx);
        let telnetd_cid = crate::reconcile::glyph_content_id(&telnetd);
        let room = Arc::new(MemoryPlanRoom::new());
        foreman_sharing(room.clone(), Box::new(FakeReconciler::new()))
            .apply_manifest(&manifest_of(vec![leaf(
                "host",
                vec![nginx.clone(), telnetd.clone()],
            )]))
            .unwrap();
        let fake = FakeReconciler::new()
            .preexisting(&nginx.key(), nginx_cid)
            .preexisting(&telnetd.key(), telnetd_cid);
        let foreman = foreman_sharing(room, Box::new(fake));

        let report = foreman
            .plan_manifest_scoped(
                &manifest_of(vec![leaf("host", vec![nginx])]),
                PlanScope::JournalAndHost,
            )
            .unwrap();

        let reality = report.reality.unwrap();
        assert_eq!(reality.realized, 1);
        assert_eq!(reality.still_present, 1);
        assert!(!reality.host_already_matches);
    }

    #[test]
    fn an_empty_scroll_does_not_report_host_already_matches() {
        let foreman = foreman("host", Box::new(FakeReconciler::new()));
        let bytes = manifest_of(vec![leaf("host", vec![])]);

        let report = foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .unwrap();

        assert!(report.ops.is_empty());
        let reality = report.reality.unwrap();
        assert!(!reality.host_already_matches);
    }

    #[test]
    fn a_host_plan_writes_nothing_to_the_journal() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        foreman
            .foreman
            .apply_manifest(&manifest_of(vec![leaf("host", vec![apt("nginx")])]))
            .unwrap();
        let steps_before = foreman.foreman.planroom.wal_steps().unwrap().len();
        let attempts_before = foreman.foreman.planroom.attempts().unwrap().len();
        let revisions_before = foreman.foreman.revisions().unwrap().len();
        let events_before = foreman.rec.events().len();

        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx"), apt("curl")])]);
        foreman
            .foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .unwrap();
        foreman
            .foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .unwrap();

        assert_eq!(
            foreman.foreman.planroom.wal_steps().unwrap().len(),
            steps_before
        );
        assert_eq!(
            foreman.foreman.planroom.attempts().unwrap().len(),
            attempts_before
        );
        assert_eq!(foreman.foreman.revisions().unwrap().len(), revisions_before);
        assert_eq!(
            foreman.rec.events().len(),
            events_before,
            "host planning touches no reconciler apply/reverse"
        );
    }

    #[test]
    fn a_host_plan_predicts_the_same_reloads_as_a_journal_only_plan() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        foreman
            .foreman
            .apply_manifest(&manifest_of(vec![leaf(
                "host",
                vec![file("/etc/systemd/system/loud.service", "old")],
            )]))
            .unwrap();

        let bytes = manifest_of(vec![leaf(
            "host",
            vec![file("/etc/systemd/system/loud.service", "new")],
        )]);

        let journal_only = foreman.foreman.plan_manifest(&bytes).unwrap();
        let host = foreman
            .foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .unwrap();

        let reload_shape = |reloads: &[PredictedReload]| -> Vec<(String, ReloadKind, Vec<String>)> {
            reloads
                .iter()
                .map(|r| (r.unit.clone(), r.kind, r.triggered_by.clone()))
                .collect()
        };
        assert_eq!(
            reload_shape(&host.reloads),
            reload_shape(&journal_only.reloads)
        );
        assert!(
            !host.reloads.is_empty(),
            "the scenario actually predicts a reload"
        );
    }

    #[test]
    fn a_plan_runs_while_an_attempt_is_still_open() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        foreman
            .foreman
            .apply_manifest(&manifest_of(vec![leaf("host", vec![apt("base")])]))
            .unwrap();
        let committed_revision = foreman.foreman.latest_revision_id().unwrap();

        let bytes = manifest_of(vec![leaf(
            "host",
            vec![apt("base"), apt("nginx"), apt("curl")],
        )]);
        let (reconcile_id, _selected) = foreman.foreman.ingest(&bytes).unwrap();

        let before_any_enact = foreman.foreman.plan_manifest(&bytes).unwrap();
        assert_eq!(
            actions(&before_any_enact),
            vec![
                ("apt:base".to_string(), GlyphAction::Noop),
                ("apt:nginx".to_string(), GlyphAction::Install),
                ("apt:curl".to_string(), GlyphAction::Install),
            ],
            "an open attempt that has enacted nothing yet leaves the plan on the last \
             committed set"
        );

        let glyph = apt("nginx");
        let cid = scroll_format::content_id_of_glyph(&glyph);
        let op = GlyphOp::Install {
            cid,
            glyph: glyph.clone(),
        };
        let unit_path = vec!["host".to_string()];
        for state in [WalStepState::Intended, WalStepState::Done] {
            foreman
                .foreman
                .planroom
                .append_wal_step(
                    reconcile_id,
                    0,
                    "apt:nginx",
                    WalAction::Apply,
                    state,
                    &op,
                    Some(&Inverse::Nothing),
                    Some(true),
                    &unit_path,
                )
                .unwrap();
        }

        let mid_reconcile = foreman.foreman.plan_manifest(&bytes).unwrap();
        assert_eq!(
            actions(&mid_reconcile),
            vec![
                ("apt:base".to_string(), GlyphAction::Noop),
                ("apt:nginx".to_string(), GlyphAction::Noop),
                ("apt:curl".to_string(), GlyphAction::Install),
            ],
            "applied_outcomes folds any Done row, so a plan taken mid-reconcile sees the \
             partially enacted state — exactly what an apply would diff against"
        );
        assert_eq!(
            mid_reconcile.against_revision, committed_revision,
            "the label names the last committed revision, never one the open attempt has \
             not projected yet"
        );
        assert_eq!(
            foreman.foreman.latest_reconcile_id().unwrap(),
            Some(reconcile_id),
            "planning opens no attempt of its own"
        );
    }

    /// A reconciler whose `apply` parks until released, the same shape as
    /// `async_apply.rs`'s `GatedOk`: lets a test hold `run_reconcile`'s write
    /// lock open for exactly as long as it needs to, by blocking inside the
    /// very call the lock is held around.
    struct GatedApply {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl Reconciler for GatedApply {
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            let _ = self.entered.send(());
            // Ignoring a disconnected `release` (the sender dropped without
            // sending, e.g. an assertion panicked earlier in the test) is
            // what lets this thread unpark and unwind instead of hanging the
            // whole run during a failing test's panic.
            let _ = self.release.lock().unwrap().recv();
            Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: crate::reconciler::inverse_of(glyph),
                changed: true,
            })
        }
        fn reverse(&self, _outcome: &Outcome) -> EnactResult<()> {
            Ok(())
        }
    }

    /// Runs `f` on a helper thread and waits at most `timeout` for its result,
    /// rather than joining directly. A threaded test that calls into code
    /// which is *supposed* to never take the write lock still has to call it
    /// somehow — and if a regression makes it take the lock after all, an
    /// un-timed join would hang the test (and the whole suite) instead of
    /// failing it, turning a clear red into a CI timeout diagnosed as flaky
    /// infra. `recv_timeout` on the result channel turns that hang into a
    /// panic naming exactly what didn't come back in time.
    ///
    /// `rx` disconnects for exactly one other reason: `f` panicked before
    /// reaching `tx.send`, e.g. a failed assertion inside the closure. That
    /// case is `join`ed and its panic resumed here rather than reported as a
    /// timeout — otherwise a genuine assertion failure would print "did not
    /// complete within the timeout" and its real message would be lost.
    fn run_with_timeout<T: Send + 'static>(
        timeout: Duration,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(timeout) {
            Ok(value) => value,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("operation did not complete within the timeout — it likely blocked")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => match handle.join() {
                Ok(()) => unreachable!(
                    "the sender only disconnects without a send if the closure panicked first"
                ),
                Err(panic_payload) => std::panic::resume_unwind(panic_payload),
            },
        }
    }

    #[test]
    fn a_journal_only_plan_succeeds_while_an_apply_holds_the_write_lock() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let foreman = Arc::new(foreman(
            "host",
            Box::new(GatedApply {
                entered: entered_tx,
                release: Mutex::new(release_rx),
            }),
        ));
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);
        let f = foreman.clone();
        let apply_bytes = bytes.clone();
        let handle = std::thread::spawn(move || f.apply_manifest(&apply_bytes));
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the gated apply to enter and park, write lock held");

        // The regression guard for the additive-only constraint: an ordinary
        // `golemctl plan` must never start failing just because an apply is
        // in flight. `JournalOnly` reads the WAL, not the host, and never
        // touches the write lock — run through `run_with_timeout` so a
        // regression that makes it take the lock fails this test outright
        // instead of hanging behind the still-parked apply below.
        let f2 = foreman.clone();
        let plan_bytes = bytes.clone();
        let report = run_with_timeout(Duration::from_secs(5), move || {
            f2.plan_manifest_scoped(&plan_bytes, PlanScope::JournalOnly)
        })
        .expect("a journal-only plan must succeed even while an apply is running");
        assert!(report.reality.is_none());

        release_tx.send(()).unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn a_host_plan_conflicts_while_an_apply_holds_the_write_lock() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let foreman = Arc::new(foreman(
            "host",
            Box::new(GatedApply {
                entered: entered_tx,
                release: Mutex::new(release_rx),
            }),
        ));
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);
        let f = foreman.clone();
        let apply_bytes = bytes.clone();
        let handle = std::thread::spawn(move || f.apply_manifest(&apply_bytes));
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the gated apply to enter and park, write lock held");

        // This is precisely the test whose purpose is that a host plan never
        // queues behind an apply: `write_activity_snapshot` must answer
        // `HostBusy` immediately via `try_activity_read_guard`, never block.
        // Run through `run_with_timeout` so a regression back to a blocking
        // acquisition fails this test outright instead of hanging behind the
        // still-parked apply.
        let f2 = foreman.clone();
        let plan_bytes = bytes.clone();
        let err = run_with_timeout(Duration::from_secs(5), move || {
            f2.plan_manifest_scoped(&plan_bytes, PlanScope::JournalAndHost)
        })
        .expect_err("a host read must never race a live apply's writes");
        assert_eq!(err.kind(), "host-busy");

        release_tx.send(()).unwrap();
        handle.join().unwrap().unwrap();
    }

    /// A reconciler whose `observe` parks until released — but only on its
    /// *first* call. The observe-path counterpart to `GatedApply`, which
    /// parks `apply`: this is the tool a snapshot/probe/recheck rework needs
    /// that a reconciler parking `apply` cannot provide, since it lets a test
    /// hold a probe open with no write lock held at all, across a real
    /// concurrent apply. Parking once-only rather than every call also lets
    /// a *second*, concurrent probe against the same instance run its own
    /// `observe` straight through rather than queuing behind the first's
    /// release — the shape `two_concurrent_host_plans_do_not_exclude_each_other`
    /// needs.
    struct GatedObserve {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        parked_once: std::sync::atomic::AtomicBool,
    }
    impl GatedObserve {
        fn new() -> (
            Self,
            std::sync::mpsc::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            (
                Self {
                    entered: entered_tx,
                    release: Mutex::new(Some(release_rx)),
                    parked_once: std::sync::atomic::AtomicBool::new(false),
                },
                entered_rx,
                release_tx,
            )
        }
    }
    impl Reconciler for GatedObserve {
        fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
            Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: crate::reconciler::inverse_of(glyph),
                changed: true,
            })
        }
        fn reverse(&self, _outcome: &Outcome) -> EnactResult<()> {
            Ok(())
        }
        fn observe(&self, _ops: &[GlyphOp]) -> Observations {
            if !self.parked_once.swap(true, Ordering::SeqCst) {
                let _ = self.entered.send(());
                if let Some(release_rx) = self.release.lock().unwrap().take() {
                    let _ = release_rx.recv();
                }
            }
            Observations::default()
        }
    }

    #[test]
    fn a_probes_recheck_catches_an_apply_that_starts_and_finishes_during_the_probe() {
        let (reconciler, entered_rx, release_tx) = GatedObserve::new();
        let foreman = Arc::new(foreman("host", Box::new(reconciler)));
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);

        let f = foreman.clone();
        let probe_bytes = bytes.clone();
        let probe = std::thread::spawn(move || {
            f.plan_manifest_scoped(&probe_bytes, PlanScope::JournalAndHost)
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the probe to enter observe and park, holding no lock");

        // The probe holds no lock while parked in `observe`, so an ordinary
        // apply against the very same foreman runs to completion here,
        // moving the latest attempt from absent to committed — entirely
        // inside the probe's window. Run it through `run_with_timeout`
        // rather than calling it directly on this thread: if the regression
        // this test exists to catch reappears (the guard held across
        // `observe` again), this apply's own `write_guard()` would block
        // forever on that guard — which the probe, still parked waiting for
        // `release_tx` below, never releases — deadlocking the test instead
        // of failing it.
        let f = foreman.clone();
        let apply_bytes = bytes.clone();
        run_with_timeout(Duration::from_secs(5), move || {
            f.apply_manifest(&apply_bytes)
        })
        .expect("an apply must be free to run while a probe sits in observe");

        // Release the probe and reap it regardless of whether the apply
        // above succeeded, so a failure here still leaves no thread parked
        // forever on `release_rx`.
        release_tx.send(()).unwrap();
        let err = run_with_timeout(Duration::from_secs(5), move || probe.join().unwrap())
            .expect_err("the probe's recheck must catch the apply that overlapped it");
        assert_eq!(err.kind(), "host-busy");
    }

    #[test]
    fn a_probe_does_not_block_a_concurrent_apply() {
        let (reconciler, entered_rx, release_tx) = GatedObserve::new();
        let foreman = Arc::new(foreman("host", Box::new(reconciler)));
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);

        let f = foreman.clone();
        let probe_bytes = bytes.clone();
        let probe = std::thread::spawn(move || {
            f.plan_manifest_scoped(&probe_bytes, PlanScope::JournalAndHost)
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the probe to enter observe and park, holding no lock");

        // The whole point of the snapshot/probe/recheck rework: a probe
        // parked in `observe` must never make an apply wait. Run the apply on
        // its own thread and demand it complete within a short timeout —
        // *before* the probe is released — so if `observe_against_host`
        // regresses back to holding the write lock across `observe`, this
        // fails with a clear timeout instead of hanging behind the still-
        // parked probe.
        let f2 = foreman.clone();
        let apply_bytes = bytes.clone();
        run_with_timeout(Duration::from_secs(5), move || {
            f2.apply_manifest(&apply_bytes)
        })
        .expect("an apply must proceed and complete while a probe is still parked in observe");

        release_tx.send(()).unwrap();
        // The probe now sees the apply it raced moved the attempt, so it
        // reports `HostBusy` too — asserted by the recheck test above; this
        // test only needs the probe to finish at all, proving it was never
        // wedged behind the apply, so its verdict here is deliberately
        // discarded rather than asserted.
        let _ = run_with_timeout(Duration::from_secs(5), move || probe.join().unwrap());
    }

    #[test]
    fn two_concurrent_host_plans_do_not_exclude_each_other() {
        let (reconciler, entered_rx, release_tx) = GatedObserve::new();
        let foreman = Arc::new(foreman("host", Box::new(reconciler)));
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);

        let f = foreman.clone();
        let first_bytes = bytes.clone();
        let first = std::thread::spawn(move || {
            f.plan_manifest_scoped(&first_bytes, PlanScope::JournalAndHost)
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first plan to enter observe and park");

        // A second `--against-host` plan against the same foreman, still
        // parked behind nothing: `GatedObserve::observe` only blocks its
        // first caller, so this one passes straight through. If a read could
        // still exclude a read, this call would hang instead of returning.
        //
        // This does NOT exercise finding 3's reader-excludes-reader bug: the
        // parked probe holds no lock at all while it sits in `observe`, so
        // its two `write_activity_snapshot` calls bracket the parked window
        // rather than overlap the second plan's own snapshot. See
        // `two_concurrent_snapshots_do_not_exclude_each_other` below for a
        // test that actually contends the snapshots' read guards.
        let second = run_with_timeout(Duration::from_secs(5), {
            let f = foreman.clone();
            let bytes = bytes.clone();
            move || f.plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
        })
        .expect("a second concurrent host plan must not be excluded by the first's parked probe");
        assert!(second.reality.is_some());

        release_tx.send(()).unwrap();
        run_with_timeout(Duration::from_secs(5), move || first.join().unwrap())
            .expect("the first plan, with nothing else in flight, must also succeed");
    }

    /// A `PlanRoom` whose `latest_attempt` parks on the first call after
    /// [`Self::arm`], after signalling entry — the tool a test needs to hold
    /// `write_activity_snapshot`'s read guard open for an instant while a
    /// second, concurrent snapshot's own guard acquisition races it for
    /// real. `Foreman::new`'s own startup `recover()` makes one unparked
    /// `latest_attempt` call before a test ever gets a handle back, so
    /// arming happens explicitly, after construction, rather than the gate
    /// firing on the literal first call.
    fn room_gated_on_latest_attempt() -> (
        HookedPlanRoom,
        Tripwire,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let entered = Mutex::new(entered_tx);
        let release = Mutex::new(Some(release_rx));
        let gate = Tripwire::disarmed();
        let trips = gate.clone();
        let room = HookedPlanRoom::new().before_latest_attempt(move |_| {
            if trips.trip() {
                let _ = entered.lock().unwrap().send(());
                if let Some(release_rx) = release.lock().unwrap().take() {
                    let _ = release_rx.recv();
                }
            }
        });
        (room, gate, entered_rx, release_tx)
    }

    #[test]
    fn two_concurrent_snapshots_do_not_exclude_each_other() {
        let (planroom, gate, entered_rx, release_tx) = room_gated_on_latest_attempt();
        let foreman = Arc::new(Foreman::new(
            "host".into(),
            Box::new(planroom),
            Box::new(FakeReconciler::new()),
        ));
        gate.arm();

        let f = foreman.clone();
        let first = std::thread::spawn(move || f.write_activity_snapshot());
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first snapshot to enter latest_attempt and park, its read guard held");

        // The first snapshot's read guard is genuinely held right now while
        // this call takes its own. Under the old exclusive `Mutex`, this
        // `try_lock` would answer `WouldBlock` and this call would return
        // `HostBusy` immediately — a false conflict between two reads,
        // neither of which is writing anything (finding 3). Under the
        // `RwLock`, two readers never exclude each other, so this must
        // succeed while the first is still parked.
        let second = foreman.write_activity_snapshot();

        release_tx.send(()).unwrap();
        let first_result = run_with_timeout(Duration::from_secs(5), move || first.join().unwrap());

        assert!(
            second.is_ok(),
            "a second concurrent snapshot must not be excluded by the first snapshot's own \
             read guard: {second:?}"
        );
        assert!(first_result.is_ok());
    }

    #[test]
    fn a_host_plan_conflicts_when_an_attempt_is_open_but_the_lock_is_momentarily_free() {
        // Reproduces the `ingest`/`run_reconcile` window directly, without a
        // second thread: `ingest` opens the attempt, marks it `Enacting`, and
        // releases the write lock at its own return — exactly the gap between
        // its own two write-lock acquisitions the NOTE above `ingest`
        // documents. The lock is free here; the attempt is not.
        let foreman = foreman("host", Box::new(ScriptedReconciler::new().ok_default()));
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);
        let (_reconcile_id, _selected) = foreman.ingest(&bytes).unwrap();

        let err = foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .expect_err("an unsettled attempt means the host is mid-rewrite even with a free lock");
        assert_eq!(err.kind(), "host-busy");
    }

    #[test]
    fn a_host_plan_succeeds_and_produces_reality_when_nothing_is_in_flight() {
        let foreman = foreman("host", Box::new(ScriptedReconciler::new().ok_default()));
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);

        let report = foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .expect("a host plan with nothing in flight succeeds normally");

        assert!(report.reality.is_some());
    }

    /// A planroom that commits one attempt — and so projects one new revision —
    /// the first time the WAL is read after it is armed. It reproduces a reconcile
    /// settling underneath a plan, in the one window `plan_manifest`'s
    /// unsynchronised reads leave open.
    fn room_committing_a_revision_on_wal_read() -> (HookedPlanRoom, Tripwire) {
        let gate = Tripwire::disarmed();
        let trips = gate.clone();
        let room = HookedPlanRoom::new().before_wal_steps(move |inner| {
            if trips.trip() {
                commit_an_empty_attempt(inner);
            }
        });
        (room, gate)
    }

    #[test]
    fn a_revision_committed_under_a_running_plan_never_overtakes_its_label() {
        let (planroom, gate) = room_committing_a_revision_on_wal_read();
        let foreman = Foreman::new(
            "host".into(),
            Box::new(planroom),
            Box::new(ScriptedReconciler::new().ok_default()),
        );
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);
        foreman.apply_manifest(&bytes).unwrap();
        let before = foreman.latest_revision_id().unwrap();

        gate.arm();
        let report = foreman.plan_manifest(&bytes).unwrap();

        assert_ne!(
            foreman.latest_revision_id().unwrap(),
            before,
            "the scripted planroom did settle an attempt while the plan ran"
        );
        assert_eq!(
            report.against_revision, before,
            "the revision is read before the steps, so the label lags the diff rather than \
             naming state the diff never saw"
        );
    }

    /// A planroom that opens and commits one attempt — with no WAL steps of
    /// its own, so it changes no journal-visible applied state — the first
    /// time `latest_revision_id` is read after being armed. Models an apply
    /// settling entirely inside the window between an unguarded journal read
    /// and the snapshot meant to bracket it (finding 4 of the 2026-08-11
    /// snapshot-recheck review): with the snapshot hoisted above the journal
    /// reads, the commit lands after the "before" snapshot and is caught by
    /// the "after" one; taken only right before `observe`, the same commit
    /// lands before *both* snapshots and vanishes.
    fn room_committing_an_attempt_on_revision_read() -> (HookedPlanRoom, Tripwire) {
        let gate = Tripwire::disarmed();
        let trips = gate.clone();
        let room = HookedPlanRoom::new().before_latest_revision_id(move |inner| {
            if trips.trip() {
                commit_an_empty_attempt(inner);
            }
        });
        (room, gate)
    }

    fn commit_an_empty_attempt(room: &MemoryPlanRoom) {
        let attempt = room.open_attempt(None).unwrap();
        room.set_attempt_phase(attempt.reconcile_id, AttemptPhase::Committed)
            .unwrap();
    }

    #[test]
    fn a_host_plan_catches_an_attempt_committed_between_the_unguarded_journal_read_and_the_snapshot(
    ) {
        let (planroom, gate) = room_committing_an_attempt_on_revision_read();
        let foreman = Foreman::new(
            "host".into(),
            Box::new(planroom),
            Box::new(ScriptedReconciler::new().ok_default()),
        );
        let bytes = manifest_of(vec![leaf("host", vec![apt("nginx")])]);

        gate.arm();
        let err = foreman
            .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
            .expect_err(
                "an attempt committed while `JournalAndHost` reads the journal must still be \
                 caught by the bracketing snapshot, not lost because both snapshots were taken \
                 after it",
            );
        assert_eq!(err.kind(), "host-busy");
    }

    #[test]
    fn an_undecodable_manifest_is_a_typed_plan_error() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        let err = foreman
            .foreman
            .plan_manifest(b"not a manifest")
            .unwrap_err();
        assert_eq!(err.kind(), "manifest-undecodable");
    }

    #[test]
    fn a_manifest_without_this_host_plans_the_removal_of_everything_applied() {
        let foreman = foreman_with(ScriptedReconciler::new().ok_default());
        foreman
            .foreman
            .apply_manifest(&manifest_of(vec![leaf("host", vec![apt("nginx")])]))
            .unwrap();

        let bytes = manifest_of(vec![leaf("other", vec![apt("nginx")])]);
        let report = foreman.foreman.plan_manifest(&bytes).unwrap();

        assert_eq!(
            actions(&report),
            vec![("apt:nginx".to_string(), GlyphAction::Remove)]
        );
    }
}
