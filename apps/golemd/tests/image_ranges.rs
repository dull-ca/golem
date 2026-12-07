use std::sync::{Arc, Mutex, OnceLock, Weak};

use golemd::foreman::{Foreman, ForemanError, HostBusyReason, PlanScope};
use golemd::image_tags::{TagError, TagLister};
use golemd::journal::{WalAction, WalStepState};
use golemd::plan_report::{Observed, Unobservable};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::report::{GlyphAction, GlyphOutcome, ReconcileReport, TopOutcome, UnitOutcome};
use golemd::testing::{
    failed_units_json, foreman_over, line, rebuilt_latest_report, ContainerHost, FakeRegistry,
};
use scroll_format::testing::{apt, branch, file, image_tag, leaf, manifest_bytes, service};
use scroll_format::{Chunk, Glyph, Scroll, Text};

const APP_QUADLET: &str = "/etc/containers/systemd/app.container";
const WEB_QUADLET: &str = "/etc/containers/systemd/web.container";

fn quadlet(path: &str, image: &str, range: &str) -> Glyph {
    file(
        path,
        Text::composed(vec![
            Chunk::Lit(format!("Image={image}:")),
            image_tag(image, range),
        ]),
    )
}

fn pinned_line(image: &str, range: &str) -> Glyph {
    Glyph::LineInFile {
        path: "/etc/golem/pins".to_string(),
        line: Text::composed(vec![
            Chunk::Lit(format!("{image}=")),
            image_tag(image, range),
        ]),
    }
}

fn app_unit() -> Scroll {
    leaf(
        "app",
        vec![
            quadlet(APP_QUADLET, "reg/app", "^1.3"),
            service("app.service"),
        ],
    )
}

fn web_unit() -> Scroll {
    leaf("web", vec![quadlet(WEB_QUADLET, "reg/web", "^3")])
}

fn host(units: Vec<Scroll>) -> Vec<u8> {
    manifest_bytes(branch("h1", units))
}

fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

fn foreman_with(
    room: Arc<MemoryPlanRoom>,
    rec: Arc<ContainerHost>,
    registry: Arc<FakeRegistry>,
) -> Foreman {
    foreman_over(room, rec).with_tag_lister(Box::new(registry))
}

fn foreman(rec: Arc<ContainerHost>, registry: Arc<FakeRegistry>) -> Foreman {
    foreman_with(Arc::new(MemoryPlanRoom::new()), rec, registry)
}

#[test]
fn first_apply_writes_the_highest_matching_tag() {
    let rec = ContainerHost::new();
    let registry = FakeRegistry::new();
    registry.publish(
        "reg/app",
        &["v1.2.9", "v1.3.0", "v1.4.2", "v2.0.0", "latest"],
    );
    let f = foreman(rec.clone(), registry);

    let report = f.apply_manifest(&host(vec![app_unit()])).unwrap();

    assert_eq!(report.units[0].outcome, UnitOutcome::Settled);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

#[test]
fn a_new_tag_replaces_the_file_and_restarts_the_unit_once_inside_its_leaf() {
    let rec = ContainerHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    let restarts_before = rec.restarts().len();

    registry.publish("reg/app", &["v1.4.3"]);
    let report = f.apply_manifest(&bytes).unwrap();

    let quadlet_line = line(&report, &format!("file:{APP_QUADLET}"));
    assert_eq!(
        (quadlet_line.action, quadlet_line.outcome),
        (GlyphAction::Replace, GlyphOutcome::Applied)
    );
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.3")
    );
    assert_eq!(rec.restarts()[restarts_before..], ["app.service"]);
    let restart = line(&report, "restart:app.service");
    assert_eq!(
        (restart.action, restart.outcome),
        (GlyphAction::Restart, GlyphOutcome::Applied)
    );
    let units: Vec<_> = report.units.iter().map(|unit| &unit.unit_path).collect();
    assert_eq!(units, [&unit_path("app")]);
    assert_eq!(report.units[0].outcome, UnitOutcome::Settled);
}

#[test]
fn an_unresolvable_unit_fails_alone_and_removes_nothing() {
    let rec = ContainerHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    let app = leaf(
        "app",
        vec![
            quadlet(APP_QUADLET, "reg/app", "^1.3"),
            pinned_line("reg/app", "^1.3"),
            service("app.service"),
        ],
    );
    let web = |extra: Vec<Glyph>| {
        let mut glyphs = vec![quadlet(WEB_QUADLET, "reg/web", "^3")];
        glyphs.extend(extra);
        leaf("web", glyphs)
    };
    f.apply_manifest(&host(vec![app.clone(), web(vec![])]))
        .unwrap();

    registry.go_dark("reg/app");
    let report = f
        .apply_manifest(&host(vec![app, web(vec![apt("curl")])]))
        .unwrap();

    let unit = |name: &str| {
        report
            .units
            .iter()
            .find(|unit| unit.unit_path == unit_path(name))
            .unwrap()
    };
    let app_report = unit("app");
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
    assert_eq!(unit("web").outcome, UnitOutcome::Settled);
    assert_eq!(line(&report, "apt:curl").outcome, GlyphOutcome::Applied);
    assert!(report
        .units
        .iter()
        .flat_map(|unit| &unit.glyphs)
        .all(|line| line.action != GlyphAction::Remove));
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

#[test]
fn the_applied_state_keeps_the_scroll_as_authored_with_its_range_unresolved() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(ContainerHost::new(), registry);
    let authored = branch("h1", vec![app_unit()]);

    f.apply_manifest(&manifest_bytes(authored.clone())).unwrap();

    assert_eq!(f.applied_state().unwrap().unwrap().scroll, authored);
}

#[test]
fn plan_lists_each_pick() {
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.3.0", "v1.4.2", "v2.0.0"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(ContainerHost::new(), registry);

    let plan = f
        .plan_manifest(&host(vec![app_unit(), web_unit()]))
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
    let f = foreman(ContainerHost::new(), registry);
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();

    let plan = f
        .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
        .unwrap();

    let quadlet_op = plan
        .ops
        .iter()
        .find(|op| op.glyph_key == format!("file:{APP_QUADLET}"))
        .unwrap();
    assert_eq!(quadlet_op.action, GlyphAction::Noop);
    assert_eq!(quadlet_op.observed, Some(Observed::Realized));
}

#[test]
fn plan_reports_an_unresolvable_unit_with_its_reason_never_as_sealed() {
    let registry = FakeRegistry::new();
    registry.publish("reg/web", &["v3.1.0"]);
    registry.go_dark("reg/app");
    let f = foreman(ContainerHost::new(), registry);

    let plan = f
        .plan_manifest_scoped(
            &host(vec![app_unit(), web_unit()]),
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
    let rec = ContainerHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry);
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    let restarts_before = rec.restarts().len();

    let report = f.apply_manifest(&bytes).unwrap();

    let quadlet_line = line(&report, &format!("file:{APP_QUADLET}"));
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

    let live = foreman_with(room.clone(), ContainerHost::new(), registry)
        .apply_manifest(&host(vec![app_unit(), web_unit()]))
        .unwrap();
    let rebuilt = rebuilt_latest_report(room);

    let failures = &failed_units_json(&live)[0]["failures"];
    assert!(!failures.as_array().unwrap().is_empty());
    for failure in failures.as_array().unwrap() {
        assert_eq!(failure["class"], "retryable");
        assert!(failure["message"]
            .as_str()
            .unwrap()
            .contains("registry unreachable"));
    }
    assert_eq!(live.outcome, TopOutcome::Partial);
    assert_eq!(rebuilt.outcome, live.outcome);
    assert_eq!(failed_units_json(&rebuilt), failed_units_json(&live));
}

struct HeldApply {
    room: Arc<MemoryPlanRoom>,
    rec: Arc<ContainerHost>,
    foreman: Foreman,
    live: ReconcileReport,
}

fn apply_again_once_the_registry_goes_dark(arrange: impl FnOnce(&ContainerHost)) -> HeldApply {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let registry = FakeRegistry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let foreman = foreman_with(room.clone(), rec.clone(), registry.clone());
    let bytes = host(vec![app_unit()]);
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
        failed_units_json(&rebuilt_latest_report(held.room.clone())),
        failed_units_json(&held.live)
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
    assert!(!rows
        .iter()
        .any(|step| step.glyph_key == format!("file:{APP_QUADLET}")
            && step.state == WalStepState::Done));
    assert!(held.rec.is_running("app.service"));
    assert_eq!(held.live.units[0].outcome, UnitOutcome::Partial);
    assert!(held.live.units[0]
        .glyphs
        .iter()
        .all(|line| line.outcome == GlyphOutcome::Failed));
    assert_the_rebuilt_report_and_the_progress_view_agree_with_the_live_report(&held);
}

#[test]
fn a_held_unit_whose_start_fails_fails_retryably_in_every_view() {
    let held =
        apply_again_once_the_registry_goes_dark(|rec| rec.fail_start_of("app.service", "v1.4.2"));

    let failures = &failed_units_json(&held.live)[0]["failures"];
    assert!(!failures.as_array().unwrap().is_empty());
    assert!(failures
        .as_array()
        .unwrap()
        .iter()
        .all(|failure| failure["class"] == "retryable"));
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
    let bytes = host(vec![app_unit()]);
    let probe = Arc::new(LockProbe {
        foreman: OnceLock::new(),
        bytes: bytes.clone(),
        saw: Mutex::new(Vec::new()),
    });
    let f = Arc::new(
        foreman_over(Arc::new(MemoryPlanRoom::new()), ContainerHost::new())
            .with_tag_lister(Box::new(ProbingRegistry(probe.clone()))),
    );
    probe.foreman.set(Arc::downgrade(&f)).unwrap();

    f.apply_manifest(&bytes).unwrap();

    assert_eq!(*probe.saw.lock().unwrap(), ["lock held"]);
}
