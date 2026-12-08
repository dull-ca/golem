use std::sync::Arc;

use golemd::foreman::Foreman;
use golemd::journal::{AttemptPhase, GlyphOp, Inverse, WalAction};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::reconciler::inverse_of;
use golemd::report::{FailPhase, GlyphAction, GlyphOutcome, ReconcileReport, UnitOutcome};
use golemd::testing::{crashed_attempt, one_attempt_foreman_over, MemoryHost};
use scroll_format::testing::{branch, file, leaf, manifest_bytes, service};
use scroll_format::{OnExhaust, Policy};

fn foreman(host: Arc<MemoryHost>) -> Foreman {
    one_attempt_foreman_over(Arc::new(MemoryPlanRoom::new()), host)
}

const QUADLET: &str = "/etc/containers/systemd/app.container";
const GOOD_IMAGE: &str = "Image=reg/app:1.4.2";
const MISTYPED_IMAGE: &str = "Image=reg/app:1.4.2-typo";

fn app_with_image(image: &str) -> Vec<u8> {
    manifest_bytes(leaf(
        "h1",
        vec![file(QUADLET, image), service("app.service")],
    ))
}

fn line<'a>(
    unit: &'a golemd::report::UnitReport,
    glyph_key: &str,
) -> Option<&'a golemd::report::GlyphLine> {
    unit.glyphs.iter().find(|line| line.glyph_key == glyph_key)
}

fn unit_paths(report: &golemd::report::ReconcileReport) -> Vec<Vec<String>> {
    report
        .units
        .iter()
        .map(|unit| unit.unit_path.clone())
        .collect()
}

#[test]
fn a_mistyped_image_that_fails_to_start_rolls_the_quadlet_back_and_restarts_the_old_image() {
    let rec = MemoryHost::new();
    let f = foreman(rec.clone());
    f.apply_manifest(&app_with_image(GOOD_IMAGE)).unwrap();
    let restarts_before = rec.restarts().len();

    rec.fail_restart_of("app.service", MISTYPED_IMAGE);
    let report = f.apply_manifest(&app_with_image(MISTYPED_IMAGE)).unwrap();

    let app = &report.units[0];
    assert_eq!(app.outcome, UnitOutcome::RolledBack);
    assert_eq!(unit_paths(&report), [vec!["h1".to_string()]]);
    assert_eq!(rec.file(QUADLET).as_deref(), Some(GOOD_IMAGE));
    assert_eq!(
        rec.file_at_each_restart(QUADLET)[restarts_before..],
        [Some(MISTYPED_IMAGE.into()), Some(GOOD_IMAGE.into())]
    );
    let failure = app
        .failures
        .iter()
        .find(|failure| failure.glyph_key == "restart:app.service")
        .unwrap();
    assert!(
        failure.message.contains("image not found"),
        "{}",
        failure.message
    );
    assert!(failure.rolled_back);
    let restored = line(app, "restart-restored:app.service").unwrap();
    assert_eq!(restored.outcome, GlyphOutcome::Applied);
}

#[test]
fn a_restart_that_also_fails_on_the_old_image_is_reported_as_a_failure_of_the_rollback() {
    let rec = MemoryHost::new();
    let f = foreman(rec.clone());
    f.apply_manifest(&app_with_image(GOOD_IMAGE)).unwrap();

    rec.fail_restart_of("app.service", "Image=reg/app:");
    let report = f.apply_manifest(&app_with_image(MISTYPED_IMAGE)).unwrap();

    let app = &report.units[0];
    assert_eq!(app.outcome, UnitOutcome::RolledBack);
    let failure = app
        .failures
        .iter()
        .find(|failure| failure.glyph_key == "restart-restored:app.service")
        .unwrap();
    assert!(
        failure.message.contains("image not found"),
        "{}",
        failure.message
    );
}

struct RollbackCase {
    case: &'static str,
    before: Option<Vec<u8>>,
    after: Vec<u8>,
    failing: &'static str,
    restarts_on_restored: bool,
}

#[test]
fn a_rollback_restarts_the_unit_on_the_restored_files_only_when_the_unit_still_exists() {
    const DROP_IN: &str = "/etc/systemd/system/app.service.d/override.conf";
    let with_drop_in = manifest_bytes(leaf(
        "h1",
        vec![
            file(QUADLET, GOOD_IMAGE),
            file(DROP_IN, "BrokenOverride=1"),
            service("app.service"),
        ],
    ));
    let cases = [
        RollbackCase {
            case: "a new drop-in is rolled back",
            before: Some(app_with_image(GOOD_IMAGE)),
            after: with_drop_in,
            failing: "BrokenOverride",
            restarts_on_restored: true,
        },
        RollbackCase {
            case: "a fresh unit is rolled back",
            before: None,
            after: app_with_image(MISTYPED_IMAGE),
            failing: MISTYPED_IMAGE,
            restarts_on_restored: false,
        },
    ];
    for RollbackCase {
        case,
        before,
        after,
        failing,
        restarts_on_restored,
    } in cases
    {
        let rec = MemoryHost::new();
        let f = foreman(rec.clone());
        if let Some(before) = before {
            f.apply_manifest(&before).unwrap();
        }
        let restarts_before = rec.restarts().len();

        rec.fail_restart_of("app.service", failing);
        let report = f.apply_manifest(&after).unwrap();

        let app = &report.units[0];
        assert_eq!(app.outcome, UnitOutcome::RolledBack, "{case}");
        assert_eq!(
            line(app, "restart-restored:app.service").is_some(),
            restarts_on_restored,
            "{case}"
        );
        assert_eq!(
            rec.restarts().len() - restarts_before,
            1 + usize::from(restarts_on_restored),
            "{case}"
        );
    }
}

#[test]
fn a_unit_file_in_one_leaf_and_its_service_in_another_restarts_at_the_end_of_the_apply() {
    let split = |image: &str| {
        manifest_bytes(branch(
            "h1",
            vec![
                leaf("config", vec![file(QUADLET, image)]),
                leaf("app", vec![service("app.service")]),
            ],
        ))
    };
    let rec = MemoryHost::new();
    let f = foreman(rec.clone());
    f.apply_manifest(&split(GOOD_IMAGE)).unwrap();
    let restarts_before = rec.restarts().len();

    let report = f.apply_manifest(&split("Image=reg/app:1.4.3")).unwrap();

    assert_eq!(rec.restarts()[restarts_before..], ["app.service"]);
    let path = |segment: &str| vec!["h1".to_string(), segment.to_string()];
    assert_eq!(
        unit_paths(&report),
        [path("config"), path("app"), path("<reloads>")]
    );
    let reloads = report.units.last().unwrap();
    assert!(line(reloads, "restart:app.service").is_some());
    assert!(report.units[..2]
        .iter()
        .all(|unit| line(unit, "restart:app.service").is_none()));
}

#[test]
fn a_new_image_that_starts_settles_with_one_restart_inside_its_leaf_whichever_glyph_comes_first() {
    const NEW_IMAGE: &str = "Image=reg/app:1.4.3";
    for (case, service_first) in [("config file first", false), ("service first", true)] {
        let app_with = |image: &str| {
            let mut glyphs = vec![file(QUADLET, image), service("app.service")];
            if service_first {
                glyphs.reverse();
            }
            manifest_bytes(leaf("h1", glyphs))
        };
        let rec = MemoryHost::new();
        let f = foreman(rec.clone());
        f.apply_manifest(&app_with(GOOD_IMAGE)).unwrap();
        let restarts_before = rec.restarts().len();

        let report = f.apply_manifest(&app_with(NEW_IMAGE)).unwrap();

        assert_eq!(unit_paths(&report), [vec!["h1".to_string()]], "{case}");
        let app = &report.units[0];
        assert_eq!(app.outcome, UnitOutcome::Settled, "{case}");
        assert_eq!(
            rec.file_at_each_restart(QUADLET)[restarts_before..],
            [Some(NEW_IMAGE.into())],
            "{case}"
        );
        let restart = line(app, "restart:app.service").unwrap();
        assert_eq!(restart.outcome, GlyphOutcome::Applied, "{case}");
    }
}

#[test]
fn the_plan_shows_a_declared_units_restart_under_its_leaf_and_not_at_the_end() {
    let rec = MemoryHost::new();
    let f = foreman(rec);
    f.apply_manifest(&app_with_image(GOOD_IMAGE)).unwrap();

    let plan = f
        .plan_manifest(&app_with_image("Image=reg/app:1.4.3"))
        .unwrap();

    let ops: Vec<(&str, GlyphAction)> = plan
        .ops
        .iter()
        .map(|op| (op.glyph_key.as_str(), op.action))
        .collect();
    assert_eq!(
        ops,
        [
            (
                "file:/etc/containers/systemd/app.container",
                GlyphAction::Replace
            ),
            ("systemd:app.service", GlyphAction::Noop),
            ("restart:app.service", GlyphAction::Restart),
        ]
    );
    assert!(plan.reloads.is_empty(), "{:?}", plan.reloads.len());
}

#[test]
fn a_crash_during_a_declared_restart_recovers_by_restarting_the_old_image() {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = MemoryHost::new();
    one_attempt_foreman_over(room.clone(), rec.clone())
        .apply_manifest(&app_with_image(GOOD_IMAGE))
        .unwrap();

    let restarts_before = rec.restarts().len();
    rec.crash_restart_of("app.service", MISTYPED_IMAGE);
    let crashing = one_attempt_foreman_over(room.clone(), rec.clone());
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crashing.apply_manifest(&app_with_image(MISTYPED_IMAGE))
    }));
    assert!(crashed.is_err());
    drop(crashing);
    rec.stop_crashing();

    let _recovered = one_attempt_foreman_over(room.clone(), rec.clone());

    let attempt = room.latest_attempt().unwrap().unwrap();
    assert_eq!(attempt.phase, AttemptPhase::RolledBack);
    assert_eq!(rec.file(QUADLET).as_deref(), Some(GOOD_IMAGE));
    assert_eq!(
        rec.file_at_each_restart(QUADLET)[restarts_before..],
        [Some(GOOD_IMAGE.into())]
    );
}

/// A unit under `keep` whose service glyph fails every round while its config
/// file applies. The failed service's config-restart bracket must not register
/// the service as applied, so the SECOND reconcile of the same manifest must
/// plan an attempt for the failed service again — reported partial, not settled.
#[test]
fn a_failed_service_is_not_masked_by_its_config_restart_bracket() {
    let rec = MemoryHost::new();
    rec.fail_every_apply_of("systemd:app.service");
    let f = foreman(rec.clone());
    let keep = Policy {
        on_exhaust: Some(OnExhaust::Keep),
        ..Policy::default()
    };
    let scroll = branch(
        "h1",
        vec![leaf(
            "app",
            vec![
                file("/etc/systemd/system/app.service", "v1"),
                service("app.service"),
            ],
        )
        .with_policy(keep)],
    );
    let bytes = manifest_bytes(scroll);

    let first = f.apply_manifest(&bytes).unwrap();
    assert_eq!(first.units[0].outcome, UnitOutcome::Partial);
    assert!(first.units[0]
        .failures
        .iter()
        .any(|x| x.glyph_key == "systemd:app.service"));

    let second = f.apply_manifest(&bytes).unwrap();
    let unit = &second.units[0];
    assert_eq!(
        unit.outcome,
        UnitOutcome::Partial,
        "the second reconcile must re-attempt the failed service, not report it settled"
    );
    assert!(
        unit.failures
            .iter()
            .any(|x| x.glyph_key == "systemd:app.service"),
        "the failed service must show as failed again, not masked to Noop"
    );
    let service_line = line(unit, "systemd:app.service").unwrap();
    assert_eq!(
        service_line.outcome,
        GlyphOutcome::Failed,
        "the service must diff as an attempt (Failed), never Unchanged"
    );
}

/// A healthy service and its config file both apply; a config-only change fires a
/// propagate restart; then a manifest dropping the service must reverse it with
/// the REAL recorded inverse (`DisableSystemdService`), not the restart bracket's
/// `Inverse::Nothing`.
#[test]
fn dropping_a_restarted_service_reverses_with_the_real_inverse() {
    let rec = MemoryHost::new();
    let f = foreman(rec.clone());

    f.apply_manifest(&manifest_bytes(leaf(
        "h1",
        vec![
            file("/etc/systemd/system/app.service", "v1"),
            service("app.service"),
        ],
    )))
    .unwrap();

    let restarts_before = rec.restarts().len();
    f.apply_manifest(&manifest_bytes(leaf(
        "h1",
        vec![
            file("/etc/systemd/system/app.service", "v2"),
            service("app.service"),
        ],
    )))
    .unwrap();
    assert_eq!(
        rec.restarts()[restarts_before..],
        ["app.service"],
        "the config-only change restarts the mapped service"
    );

    f.apply_manifest(&manifest_bytes(leaf(
        "h1",
        vec![file("/etc/systemd/system/app.service", "v2")],
    )))
    .unwrap();

    let inverse = rec
        .reversed_inverse_of("systemd:app.service")
        .expect("the dropped service is reversed");
    assert!(
        matches!(inverse, Inverse::DisableSystemdService { .. }),
        "reverse must receive the service's real recorded inverse, not the restart bracket's Nothing: got {inverse:?}"
    );
}

/// An attempt interrupted after a `Restart` Intended row recovers cleanly: the
/// restart is a non-reversible operational record, so recovery re-runs the
/// idempotent try-restart (never reverses it) and rolls the unsettled attempt
/// back to its last committed set.
#[test]
fn a_crash_after_a_restart_intended_recovers_cleanly() {
    let room = Arc::new(MemoryPlanRoom::new());
    let glyph = service("app.service");
    let cid = scroll_format::content_id_of_glyph(&glyph);
    crashed_attempt(&room, &leaf("h1", vec![glyph.clone()]))
        .applied(
            0,
            &GlyphOp::Install {
                cid,
                glyph: glyph.clone(),
            },
            &inverse_of(&glyph),
            &["h1"],
        )
        .intended(
            1,
            "restart:app.service",
            WalAction::Restart,
            &GlyphOp::Noop {
                cid,
                glyph: glyph.clone(),
            },
            Some(&Inverse::Nothing),
            &["h1", "<reloads>"],
        );

    let rec = MemoryHost::new();
    let _f = one_attempt_foreman_over(room.clone(), rec.clone());

    let settled = room.latest_attempt().unwrap().unwrap();
    assert_eq!(
        settled.phase,
        AttemptPhase::RolledBack,
        "recovery settles the crashed attempt"
    );
    assert_eq!(
        rec.restarts(),
        vec!["app.service".to_string()],
        "the interrupted restart's try-restart is re-run idempotently, not reversed"
    );
    let reversed = rec.reversed_keys();
    assert!(
        !reversed.contains(&"restart:app.service".to_string()),
        "a Restart step is never reversed"
    );
    assert!(
        reversed.contains(&"systemd:app.service".to_string()),
        "the unsettled attempt's applied service is rolled back"
    );
}

type BreakHost = dyn Fn(&MemoryHost);

type FailedUnitView = (
    Vec<String>,
    UnitOutcome,
    Vec<(String, GlyphOutcome)>,
    Vec<(String, FailPhase, bool)>,
);

fn failed_units(report: &ReconcileReport) -> Vec<FailedUnitView> {
    report
        .units
        .iter()
        .filter(|unit| unit.outcome != UnitOutcome::Settled)
        .map(|unit| {
            let mut undone: Vec<_> = unit
                .glyphs
                .iter()
                .filter(|line| {
                    matches!(
                        line.outcome,
                        GlyphOutcome::Failed | GlyphOutcome::RolledBack
                    )
                })
                .map(|line| (line.glyph_key.clone(), line.outcome))
                .collect();
            undone.sort_by(|a, b| a.0.cmp(&b.0));
            let mut failures: Vec<_> = unit
                .failures
                .iter()
                .map(|f| (f.glyph_key.clone(), f.phase, f.rolled_back))
                .collect();
            failures.sort_by(|a, b| a.0.cmp(&b.0));
            (unit.unit_path.clone(), unit.outcome, undone, failures)
        })
        .collect()
}

struct RebuildCase<'a> {
    case: &'static str,
    before: Option<Vec<u8>>,
    after: Vec<u8>,
    break_host: &'a BreakHost,
}

#[test]
fn a_rebuilt_report_shows_a_unit_rollback_like_the_live_one() {
    const UNIT_FILE: &str = "/etc/systemd/system/app.service";
    let cases = [
        RebuildCase {
            case: "a failed install",
            before: None,
            after: manifest_bytes(leaf(
                "h1",
                vec![file(UNIT_FILE, "v1"), service("app.service")],
            )),
            break_host: &|rec| rec.fail_every_apply_of("systemd:app.service"),
        },
        RebuildCase {
            case: "a failed install with nothing to reverse",
            before: None,
            after: manifest_bytes(leaf("h1", vec![service("app.service")])),
            break_host: &|rec| rec.fail_every_apply_of("systemd:app.service"),
        },
        RebuildCase {
            case: "a failed declared restart",
            before: Some(app_with_image(GOOD_IMAGE)),
            after: app_with_image(MISTYPED_IMAGE),
            break_host: &|rec| rec.fail_restart_of("app.service", MISTYPED_IMAGE),
        },
        RebuildCase {
            case: "a failed restart onto the restored config",
            before: Some(app_with_image(GOOD_IMAGE)),
            after: app_with_image(MISTYPED_IMAGE),
            break_host: &|rec| rec.fail_restart_of("app.service", "Image=reg/app:"),
        },
        RebuildCase {
            case: "a failed remove",
            before: Some(manifest_bytes(leaf(
                "h1",
                vec![
                    file(UNIT_FILE, "v1"),
                    file("/etc/app.conf", "v1"),
                    service("app.service"),
                ],
            ))),
            after: manifest_bytes(leaf("h1", vec![file(UNIT_FILE, "v1")])),
            break_host: &|rec| rec.fail_every_reverse_of("systemd:app.service"),
        },
    ];
    for RebuildCase {
        case,
        before,
        after,
        break_host,
    } in cases
    {
        let room = Arc::new(MemoryPlanRoom::new());
        let rec = MemoryHost::new();
        let f = one_attempt_foreman_over(room.clone(), rec.clone());
        if let Some(before) = before {
            f.apply_manifest(&before).unwrap();
        }
        break_host(&rec);

        let live = f.apply_manifest(&after).unwrap();
        let reconcile_id = f.latest_reconcile_id().unwrap().unwrap();
        let rebuilt = one_attempt_foreman_over(room, MemoryHost::new())
            .progress_projection(reconcile_id, 0)
            .unwrap()
            .unwrap()
            .report
            .expect("a settled attempt carries a report");

        assert!(
            live.units
                .iter()
                .any(|unit| unit.outcome == UnitOutcome::RolledBack),
            "{case}"
        );
        assert_eq!(failed_units(&rebuilt), failed_units(&live), "{case}");
        let live_keys: Vec<&str> = live
            .units
            .iter()
            .flat_map(|unit| unit.glyphs.iter())
            .map(|line| line.glyph_key.as_str())
            .collect();
        for unit in &rebuilt.units {
            for line in &unit.glyphs {
                assert!(
                    live_keys.contains(&line.glyph_key.as_str()),
                    "{case}: the rebuilt report shows {} and the live one does not",
                    line.glyph_key
                );
            }
        }
    }
}

#[test]
fn a_rollback_decision_leaves_the_applied_set_as_it_was() {
    const UNIT_FILE: &str = "/etc/systemd/system/app.service";
    let rec = MemoryHost::new();
    let f = foreman(rec.clone());
    let unit_file = |contents: &str| {
        manifest_bytes(leaf(
            "h1",
            vec![file(UNIT_FILE, contents), service("app.service")],
        ))
    };
    let applied = |f: &Foreman| f.applied_state().unwrap().unwrap().outcomes;
    f.apply_manifest(&unit_file("v1")).unwrap();
    let before = applied(&f);

    rec.fail_every_apply_of(&format!("file:{UNIT_FILE}"));
    f.apply_manifest(&unit_file("v2")).unwrap();

    assert_eq!(applied(&f), before);
}
