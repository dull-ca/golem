use std::sync::Arc;

use golemd::fake_reconciler::FakeReconciler;
use golemd::journal::{AttemptPhase, GlyphOp, Inverse, WalAction, WalStep, WalStepState};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::progress::EventKind;
use golemd::report::{GlyphAction, GlyphOutcome};
use golemd::testing::{foreman_over, line, lines};
use scroll_format::testing::{branch, leaf, manifest_bytes, service};

fn converge_rows(room: &MemoryPlanRoom) -> Vec<WalStep> {
    room.wal_steps()
        .unwrap()
        .into_iter()
        .filter(|s| s.action == WalAction::Converge)
        .collect()
}

#[test]
fn a_stopped_declared_service_is_started_by_the_next_apply() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let bytes = manifest_bytes(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    fake.stop_unit("app.service");
    let second = f.apply_manifest(&bytes).unwrap();

    let started = line(&second, "systemd:app.service");
    assert_eq!(started.action, GlyphAction::Start);
    assert_eq!(started.outcome, GlyphOutcome::Applied);
    assert!(converge_rows(&room)
        .iter()
        .any(|s| s.glyph_key == "converge:app.service"
            && s.state == WalStepState::Done
            && s.inverse == Some(Inverse::Nothing)));
}

#[test]
fn a_running_declared_service_writes_no_step() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let bytes = manifest_bytes(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    let second = f.apply_manifest(&bytes).unwrap();

    assert!(converge_rows(&room).is_empty());
    let unchanged = line(&second, "systemd:app.service");
    assert_eq!(unchanged.action, GlyphAction::Noop);
    assert_eq!(unchanged.outcome, GlyphOutcome::Unchanged);
}

#[test]
fn removing_a_service_after_a_converge_still_stops_it() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let bytes = manifest_bytes(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    fake.stop_unit("app.service");
    f.apply_manifest(&bytes).unwrap();
    f.apply_manifest(&manifest_bytes(leaf("h1", vec![])))
        .unwrap();

    assert!(!fake.is_running("app.service"));
}

#[test]
fn a_failed_converge_is_retried_then_fails_its_unit() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let bytes = manifest_bytes(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    fake.stop_unit("app.service");
    fake.refuse_start("app.service");
    let second = f.apply_manifest(&bytes).unwrap();

    let failed = line(&second, "systemd:app.service");
    assert_eq!(failed.action, GlyphAction::Start);
    assert_eq!(failed.outcome, GlyphOutcome::Failed);
    assert_eq!(failed.attempts, 2);
    assert!(converge_rows(&room)
        .iter()
        .any(|s| s.glyph_key == "converge:app.service" && s.state == WalStepState::Failed));
}

#[test]
fn a_service_declared_by_two_units_is_converged_once() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let bytes = manifest_bytes(branch(
        "h1",
        vec![
            leaf("api", vec![service("app.service")]),
            leaf("worker", vec![service("app.service")]),
        ],
    ));

    f.apply_manifest(&bytes).unwrap();
    fake.stop_unit("app.service");
    let second = f.apply_manifest(&bytes).unwrap();

    assert_eq!(fake.converge_calls(), 1);
    let starts = lines(&second, "systemd:app.service")
        .filter(|g| g.action == GlyphAction::Start)
        .count();
    assert_eq!(starts, 1);
}

#[test]
fn a_converge_fires_no_notifies() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let mut app = leaf("app", vec![service("app.service")]);
    app.notifies = vec!["other.service".into()];
    let bytes = manifest_bytes(branch("h1", vec![app]));

    f.apply_manifest(&bytes).unwrap();
    fake.stop_unit("app.service");
    let second = f.apply_manifest(&bytes).unwrap();

    assert_eq!(
        line(&second, "systemd:app.service").action,
        GlyphAction::Start
    );
    let reconcile_id = f.latest_reconcile_id().unwrap().unwrap();
    assert!(room
        .wal_steps_for(reconcile_id)
        .unwrap()
        .iter()
        .all(|s| s.action != WalAction::Reload));
}

#[test]
fn a_rebuilt_report_keys_a_converge_like_the_live_one() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let bytes = manifest_bytes(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    fake.stop_unit("app.service");
    let live = f.apply_manifest(&bytes).unwrap();
    let reconcile_id = f.latest_reconcile_id().unwrap().unwrap();
    let after_restart = foreman_over(room.clone(), FakeReconciler::new());

    let projection = after_restart
        .progress_projection(reconcile_id, 0)
        .unwrap()
        .unwrap();

    let live_line = line(&live, "systemd:app.service");
    let rebuilt = projection
        .report
        .expect("a settled attempt carries a report");
    let rebuilt_line = line(&rebuilt, "systemd:app.service");
    assert_eq!(rebuilt_line.action, live_line.action);
    assert_eq!(rebuilt_line.outcome, live_line.outcome);
    assert!(projection
        .units
        .iter()
        .flat_map(|u| u.glyphs.iter())
        .any(|g| g.glyph_key == "systemd:app.service" && g.action == "start"));
}

#[test]
fn a_converge_streams_its_events_under_the_service_key() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let bytes = manifest_bytes(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    fake.stop_unit("app.service");
    f.apply_manifest(&bytes).unwrap();
    let reconcile_id = f.latest_reconcile_id().unwrap().unwrap();

    let projection = f.progress_projection(reconcile_id, 0).unwrap().unwrap();

    let cmd_keys: Vec<&str> = projection
        .events
        .iter()
        .filter(|e| e.kind == EventKind::Cmd)
        .map(|e| e.glyph_key.as_str())
        .collect();
    assert_eq!(cmd_keys, vec!["systemd:app.service"]);
    assert!(projection
        .events
        .iter()
        .all(|e| !e.glyph_key.starts_with("converge:")));
}

#[test]
fn a_crash_during_a_converge_starts_the_unit_on_recovery() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let glyph = service("app.service");
    let cid = scroll_format::content_id_of_glyph(&glyph);
    foreman_over(room.clone(), fake.clone())
        .apply_manifest(&manifest_bytes(leaf("h1", vec![glyph.clone()])))
        .unwrap();
    fake.stop_unit("app.service");
    let crashed = room.open_attempt(Some(cid)).unwrap().reconcile_id;
    room.set_attempt_phase(crashed, AttemptPhase::Enacting)
        .unwrap();
    room.append_wal_step(
        crashed,
        0,
        "converge:app.service",
        WalAction::Converge,
        WalStepState::Intended,
        &GlyphOp::Noop { cid, glyph },
        Some(&Inverse::Nothing),
        None,
        &["h1".into()],
    )
    .unwrap();

    let _recovered = foreman_over(room.clone(), fake.clone());

    assert!(fake.is_running("app.service"));
    assert!(room
        .wal_steps_for(crashed)
        .unwrap()
        .iter()
        .any(|s| s.action == WalAction::Converge && s.state == WalStepState::Done));
}
