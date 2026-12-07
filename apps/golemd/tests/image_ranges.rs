use std::sync::{Arc, Mutex, OnceLock, Weak};

use golemd::config::{OnExhaustConfig, RetryConfig};
use golemd::foreman::{Foreman, ForemanError, HostBusyReason, PlanScope};
use golemd::image_tags::{TagError, TagLister};
use golemd::journal::{Outcome, WalAction, WalStepState};
use golemd::plan_report::{Observed, Unobservable};
use golemd::planroom::{MemoryPlanRoom, PlanRoom, SqlitePlanRoom};
use golemd::reconciler::{EnactError, EnactResult, Reconciler};
use golemd::report::{
    FailClassReport, GlyphAction, GlyphOutcome, ReconcileReport, TopOutcome, UnitOutcome,
};
use golemd::testing::{
    failed_units, foreman_with_registry, foreman_with_registry_over, h1_manifest, line,
    rebuilt_latest_report, unit_path, unit_report, FakeRegistry, MemoryHost,
};
use scroll_format::testing::{
    apt, branch, container_unit, file, image_tag, leaf, manifest_bytes, pin_line, quadlet,
    quadlet_path, service,
};
use scroll_format::{Chunk, ContentId, Glyph, HostValue, Scroll, Secret, TagSource, Text};

fn app_unit() -> Scroll {
    container_unit("app", "reg/app", "^1.3")
}

fn web_unit() -> Scroll {
    container_unit("web", "reg/web", "^3")
}

#[test]
fn first_apply_writes_the_highest_matching_tag() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish(
        "reg/app",
        &["v1.2.9", "v1.3.0", "v1.4.2", "v2.0.0", "latest"],
    );
    let f = foreman_with_registry(rec.clone(), registry);

    let report = f.apply_manifest(&h1_manifest(vec![app_unit()])).unwrap();

    assert_eq!(report.units[0].outcome, UnitOutcome::Settled);
    assert_eq!(
        rec.file(&quadlet_path("app")).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

#[test]
fn a_new_tag_replaces_the_file_and_restarts_the_unit() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman_with_registry(rec.clone(), registry.clone());
    let bytes = h1_manifest(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    let restarts_before = rec.restarts().len();

    registry.publish("reg/app", &["v1.4.3"]);
    let report = f.apply_manifest(&bytes).unwrap();

    let quadlet_line = line(&report, &format!("file:{}", quadlet_path("app")));
    assert_eq!(
        (quadlet_line.action, quadlet_line.outcome),
        (GlyphAction::Replace, GlyphOutcome::Applied)
    );
    assert_eq!(
        rec.file(&quadlet_path("app")).as_deref(),
        Some("Image=reg/app:v1.4.3")
    );
    assert_eq!(rec.restarts()[restarts_before..], ["app.service"]);
}

#[test]
fn an_unresolvable_unit_fails_alone_and_removes_nothing() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman_with_registry(rec.clone(), registry.clone());
    let app = leaf(
        "app",
        vec![
            quadlet(&quadlet_path("app"), "reg/app", "^1.3"),
            pin_line("reg/app", image_tag("reg/app", "^1.3")),
            service("app.service"),
        ],
    );
    let web = |extra: Vec<Glyph>| {
        let mut glyphs = vec![quadlet(&quadlet_path("web"), "reg/web", "^3")];
        glyphs.extend(extra);
        leaf("web", glyphs)
    };
    f.apply_manifest(&h1_manifest(vec![app.clone(), web(vec![])]))
        .unwrap();

    registry.go_dark("reg/app");
    let report = f
        .apply_manifest(&h1_manifest(vec![app, web(vec![apt("curl")])]))
        .unwrap();

    let app_report = unit_report(&report, "app");
    assert_ne!(app_report.outcome, UnitOutcome::Settled);
    assert!(!app_report.failures.is_empty());
    for failure in &app_report.failures {
        assert!(failure.message.contains("reg/app"), "{}", failure.message);
        assert!(failure.message.contains("^1.3"), "{}", failure.message);
        assert!(!failure.rolled_back);
    }
    assert!(app_report
        .glyphs
        .iter()
        .all(|line| line.outcome == GlyphOutcome::Failed));
    assert_eq!(unit_report(&report, "web").outcome, UnitOutcome::Settled);
    assert_eq!(line(&report, "apt:curl").outcome, GlyphOutcome::Applied);
    assert!(report
        .units
        .iter()
        .flat_map(|unit| &unit.glyphs)
        .all(|line| line.action != GlyphAction::Remove));
    assert_eq!(
        rec.file(&quadlet_path("app")).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

#[test]
fn the_applied_state_keeps_the_scroll_as_authored_with_its_range_unresolved() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman_with_registry(MemoryHost::new(), registry);
    let authored = branch("h1", vec![app_unit()]);

    f.apply_manifest(&manifest_bytes(authored.clone())).unwrap();

    assert_eq!(f.applied_state().unwrap().unwrap().scroll, authored);
}

#[test]
fn plan_lists_each_pick() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.3.0", "v1.4.2", "v2.0.0"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman_with_registry(MemoryHost::new(), registry);

    let plan = f
        .plan_manifest(&h1_manifest(vec![app_unit(), web_unit()]))
        .unwrap();

    let picks: Vec<(Vec<String>, &str, &str, &str)> = plan
        .picks
        .iter()
        .map(|pick| {
            (
                pick.unit_path.clone(),
                pick.image.as_str(),
                pick.range.as_str(),
                pick.tag.as_str(),
            )
        })
        .collect();
    assert_eq!(
        picks,
        vec![
            (unit_path("app"), "reg/app", "^1.3", "v1.4.2"),
            (unit_path("web"), "reg/web", "^3", "v3.1.0"),
        ]
    );
}

#[test]
fn plan_against_host_observes_the_resolved_contents() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman_with_registry(MemoryHost::new(), registry);
    let bytes = h1_manifest(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();

    let plan = f
        .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
        .unwrap();

    let quadlet_op = plan
        .ops
        .iter()
        .find(|op| op.glyph_key == format!("file:{}", quadlet_path("app")))
        .unwrap();
    assert_eq!(quadlet_op.action, GlyphAction::Noop);
    assert_eq!(quadlet_op.observed, Some(Observed::Realized));
}

#[test]
fn plan_reports_an_unresolvable_unit_with_its_reason_never_as_sealed() {
    let registry = FakeRegistry::new();
    registry.publish("reg/web", &["v3.1.0"]);
    registry.go_dark("reg/app");
    let f = foreman_with_registry(MemoryHost::new(), registry);

    let plan = f
        .plan_manifest_scoped(
            &h1_manifest(vec![app_unit(), web_unit()]),
            PlanScope::JournalAndHost,
        )
        .unwrap();

    assert!(plan.ops.iter().all(|op| op.unit_path != unit_path("app")));
    assert!(plan
        .ops
        .iter()
        .all(|op| op.unobservable != Some(Unobservable::Sealed)));
    assert_eq!(plan.unresolved.len(), 1);
    assert_eq!(plan.unresolved[0].unit_path, unit_path("app"));
    assert!(plan.unresolved[0].reason.contains("reg/app"));
    assert!(plan.unresolved[0].reason.contains("^1.3"));
    assert!(!plan.reality.unwrap().host_already_matches);
}

#[test]
fn an_unchanged_tag_reapplies_as_noop_without_restart() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman_with_registry(rec.clone(), registry);
    let bytes = h1_manifest(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    let restarts_before = rec.restarts().len();

    let report = f.apply_manifest(&bytes).unwrap();

    let quadlet_line = line(&report, &format!("file:{}", quadlet_path("app")));
    assert_eq!(
        (quadlet_line.action, quadlet_line.outcome),
        (GlyphAction::Noop, GlyphOutcome::Unchanged)
    );
    assert_eq!(rec.restarts().len(), restarts_before);
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_a_unit_held_by_an_unreachable_registry() {
    let room = Arc::new(MemoryPlanRoom::new());
    let registry = FakeRegistry::new();
    registry.publish("reg/web", &["v3.1.0"]);
    registry.go_dark("reg/app");

    let live = foreman_with_registry_over(room.clone(), MemoryHost::new(), registry)
        .apply_manifest(&h1_manifest(vec![app_unit(), web_unit()]))
        .unwrap();
    let rebuilt = rebuilt_latest_report(room);

    let failures = &failed_units(&live)[0].failures;
    assert!(!failures.is_empty());
    for failure in failures {
        assert_eq!(failure.class, FailClassReport::Retryable);
        assert!(failure.message.contains("registry unreachable"));
    }
    assert_eq!(live.outcome, TopOutcome::Partial);
    assert_eq!(rebuilt.outcome, live.outcome);
    assert_eq!(failed_units(&rebuilt), failed_units(&live));
}

struct HeldApply {
    room: Arc<MemoryPlanRoom>,
    rec: Arc<MemoryHost>,
    foreman: Foreman,
    live: ReconcileReport,
}

fn apply_again_once_the_registry_goes_dark(arrange: impl FnOnce(&MemoryHost)) -> HeldApply {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let foreman = foreman_with_registry_over(room.clone(), rec.clone(), registry.clone());
    let bytes = h1_manifest(vec![app_unit()]);
    foreman.apply_manifest(&bytes).unwrap();
    registry.go_dark("reg/app");
    arrange(&rec);

    let live = foreman.apply_manifest(&bytes).unwrap();
    HeldApply {
        room,
        rec,
        foreman,
        live,
    }
}

type ViewLine = (Vec<String>, String, serde_json::Value, serde_json::Value);

fn failed_unit_lines_in_report(report: &ReconcileReport) -> Vec<ViewLine> {
    let mut lines: Vec<ViewLine> = report
        .units
        .iter()
        .filter(|unit| !unit.failures.is_empty())
        .flat_map(|unit| {
            unit.glyphs.iter().map(|line| {
                (
                    unit.unit_path.clone(),
                    line.glyph_key.clone(),
                    serde_json::to_value(line.action).unwrap(),
                    serde_json::to_value(line.outcome).unwrap(),
                )
            })
        })
        .collect();
    lines.sort_by_key(|line| (line.0.clone(), line.1.clone()));
    lines
}

fn the_same_lines_in_progress(foreman: &Foreman, report_lines: &[ViewLine]) -> Vec<ViewLine> {
    let reconcile_id = foreman.latest_reconcile_id().unwrap().unwrap();
    let progress = foreman
        .progress_projection(reconcile_id, 0)
        .unwrap()
        .unwrap();
    report_lines
        .iter()
        .filter_map(|(unit_path, key, _, _)| {
            progress
                .units
                .iter()
                .filter(|unit| &unit.unit_path == unit_path)
                .flat_map(|unit| unit.glyphs.iter())
                .find(|glyph| &glyph.glyph_key == key)
                .map(|glyph| {
                    (
                        unit_path.clone(),
                        key.clone(),
                        serde_json::Value::String(glyph.action.clone()),
                        serde_json::to_value(glyph.state).unwrap(),
                    )
                })
        })
        .collect()
}

fn assert_the_rebuilt_report_and_the_progress_view_agree_with_the_live_report(held: &HeldApply) {
    assert_eq!(
        failed_units(&rebuilt_latest_report(held.room.clone())),
        failed_units(&held.live)
    );
    let report_lines = failed_unit_lines_in_report(&held.live);
    assert!(report_lines
        .iter()
        .any(|line| line.1 == "systemd:app.service" && line.3 == "failed"));
    assert_eq!(
        the_same_lines_in_progress(&held.foreman, &report_lines),
        report_lines
    );
}

#[test]
fn a_held_unit_still_starts_its_down_service_and_every_view_reports_it_held() {
    let held = apply_again_once_the_registry_goes_dark(|rec| rec.stop_unit("app.service"));

    let held_reconcile = held.foreman.latest_reconcile_id().unwrap().unwrap();
    let rows = held.room.wal_steps_for(held_reconcile).unwrap();
    assert!(rows
        .iter()
        .any(|step| step.glyph_key == "converge:app.service"
            && step.action == WalAction::Converge
            && step.state == WalStepState::Done
            && step.unit_path == unit_path("app")));
    assert!(!rows.iter().any(
        |step| step.glyph_key == format!("file:{}", quadlet_path("app"))
            && step.state == WalStepState::Done
    ));
    assert!(held.rec.is_running("app.service"));
    assert_eq!(held.live.units[0].outcome, UnitOutcome::Partial);
    assert_the_rebuilt_report_and_the_progress_view_agree_with_the_live_report(&held);
}

#[test]
fn a_held_unit_whose_start_fails_fails_retryably_in_every_view() {
    let held =
        apply_again_once_the_registry_goes_dark(|rec| rec.fail_start_of("app.service", "v1.4.2"));

    let failures = &failed_units(&held.live)[0].failures;
    assert!(!failures.is_empty());
    assert!(failures
        .iter()
        .all(|failure| failure.class == FailClassReport::Retryable));
    assert_the_rebuilt_report_and_the_progress_view_agree_with_the_live_report(&held);
}

struct LockProbe {
    foreman: OnceLock<Weak<Foreman>>,
    bytes: Vec<u8>,
    saw: Mutex<Vec<String>>,
}

struct ProbingRegistry(Arc<LockProbe>);

impl TagLister for ProbingRegistry {
    fn list_tags(&self, _image: &str) -> Result<Vec<String>, TagError> {
        if let Some(foreman) = self.0.foreman.get().and_then(Weak::upgrade) {
            let verdict = match foreman
                .plan_manifest_scoped(&self.0.bytes, PlanScope::JournalAndHost)
            {
                Err(ForemanError::HostBusy(HostBusyReason::LockHeld)) => "lock held",
                Err(ForemanError::HostBusy(HostBusyReason::AttemptUnsettled { .. })) => "lock free",
                _ => "unexpected",
            };
            self.0.saw.lock().unwrap().push(verdict.to_string());
        }
        Ok(vec!["v1.4.2".to_string()])
    }
}

#[test]
fn resolution_runs_under_the_write_lock() {
    let bytes = h1_manifest(vec![app_unit()]);
    let probe = Arc::new(LockProbe {
        foreman: OnceLock::new(),
        bytes: bytes.clone(),
        saw: Mutex::new(Vec::new()),
    });
    let f = Arc::new(foreman_with_registry(
        MemoryHost::new(),
        ProbingRegistry(probe.clone()),
    ));
    probe.foreman.set(Arc::downgrade(&f)).unwrap();

    f.apply_manifest(&bytes).unwrap();

    assert_eq!(*probe.saw.lock().unwrap(), ["lock held"]);
}

fn pushed_quadlet(path: &str, image: &str, range: &str, hook: &str) -> Glyph {
    file(
        path,
        Text::composed(vec![
            Chunk::Lit(format!("Image={image}:")),
            Chunk::Resolve(HostValue::ImageTag {
                image: image.to_string(),
                range: range.to_string(),
                source: TagSource::Pushed {
                    hook: hook.to_string(),
                    token: Secret::Sealed {
                        key_id: "fleet-2026".to_string(),
                        ciphertext: vec![1, 2, 3],
                    },
                },
            }),
        ]),
    )
}

fn pushed_app_unit() -> Scroll {
    leaf(
        "app",
        vec![pushed_quadlet(
            &quadlet_path("app"),
            "reg/app",
            "^1.3",
            "app-release",
        )],
    )
}

#[test]
fn apply_and_plan_resolve_a_recorded_push() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.3.0", "v1.4.2"]);
    let room = Arc::new(MemoryPlanRoom::new());
    room.record_push("app-release", "1.3.0", chrono::Utc::now())
        .unwrap();
    let f = foreman_with_registry_over(room, rec.clone(), registry);
    let bytes = h1_manifest(vec![pushed_app_unit()]);

    let plan = f.plan_manifest(&bytes).unwrap();
    f.apply_manifest(&bytes).unwrap();

    assert_eq!(
        plan.picks
            .iter()
            .map(|p| p.tag.as_str())
            .collect::<Vec<_>>(),
        ["v1.3.0"]
    );
    assert_eq!(
        rec.file(&quadlet_path("app")).as_deref(),
        Some("Image=reg/app:v1.3.0")
    );
}

struct PushingHost {
    host: Arc<MemoryHost>,
    room: Arc<SqlitePlanRoom>,
}

impl Reconciler for PushingHost {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        self.room
            .record_push("app-release", "1.3.0", chrono::Utc::now())
            .map_err(|error| EnactError::Fatal(error.to_string()))?;
        self.host.apply(glyph, cid)
    }

    fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
        self.host.reverse(outcome)
    }
}

#[test]
fn a_push_recorded_during_an_apply_is_kept_and_deployed_by_the_next() {
    let rec = MemoryHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.3.0", "v1.4.2"]);
    let room = Arc::new(SqlitePlanRoom::open(std::path::Path::new(":memory:")).unwrap());
    let f = Foreman::new(
        "h1".into(),
        Box::new(room.clone()),
        Box::new(PushingHost {
            host: rec.clone(),
            room,
        }),
    )
    .with_retry_config(RetryConfig {
        max_attempts: 1,
        base_delay_ms: 0,
        on_exhaust: OnExhaustConfig::Rollback,
        ..Default::default()
    })
    .with_tag_lister(Box::new(registry));
    let bytes = h1_manifest(vec![pushed_app_unit()]);

    let first = f.apply_manifest(&bytes).unwrap();
    assert_eq!(first.units[0].outcome, UnitOutcome::Settled);
    assert_eq!(
        rec.file(&quadlet_path("app")).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );

    f.apply_manifest(&bytes).unwrap();
    assert_eq!(
        rec.file(&quadlet_path("app")).as_deref(),
        Some("Image=reg/app:v1.3.0")
    );
}
