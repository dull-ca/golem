use std::sync::{Arc, Mutex};

use golemd::config::{OnExhaustConfig, RetryConfig};
use golemd::foreman::Foreman;
use golemd::journal::{AttemptPhase, GlyphOp, Inverse, Outcome, WalAction, WalStepState};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::reconciler::{inverse_of, EnactError, EnactResult, Reconciler};
use golemd::report::{GlyphAction, GlyphOutcome, UnitOutcome};
use scroll_format::{ContentId, Contents, Entry, Glyph, Manifest, Perms, Policy, Scroll};

/// A host model that applies files and services, remembers what is present so a
/// re-apply reads back its real inverse, records every restart, and captures the
/// inverse each `reverse` receives. A service key can be scripted to fail every
/// apply so a `keep` unit is left with a failed service while its config file
/// applied.
#[derive(Default)]
struct RestartHost {
    files: Mutex<std::collections::BTreeMap<String, String>>,
    services: Mutex<std::collections::BTreeMap<String, ContentId>>,
    restarts: Mutex<Vec<String>>,
    reversed_inverses: Mutex<Vec<(String, Inverse)>>,
    fail_service: Mutex<Vec<String>>,
    files_at_each_restart: Mutex<Vec<std::collections::BTreeMap<String, String>>>,
    restart_fails_while_a_file_holds: Mutex<Option<String>>,
    restart_crashes_while_a_file_holds: Mutex<Option<String>>,
}

impl RestartHost {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn fail_service_always(self: Arc<Self>, key: &str) -> Arc<Self> {
        self.fail_service.lock().unwrap().push(key.into());
        self
    }
    fn restarts(&self) -> Vec<String> {
        self.restarts.lock().unwrap().clone()
    }
    fn fail_restart_while_a_file_holds(&self, needle: &str) {
        *self.restart_fails_while_a_file_holds.lock().unwrap() = Some(needle.into());
    }
    fn crash_restart_while_a_file_holds(&self, needle: &str) {
        *self.restart_crashes_while_a_file_holds.lock().unwrap() = Some(needle.into());
    }
    fn stop_crashing(&self) {
        *self.restart_crashes_while_a_file_holds.lock().unwrap() = None;
    }
    fn file(&self, path: &str) -> Option<String> {
        self.files.lock().unwrap().get(path).cloned()
    }
    fn file_at_each_restart(&self, path: &str) -> Vec<Option<String>> {
        self.files_at_each_restart
            .lock()
            .unwrap()
            .iter()
            .map(|files| files.get(path).cloned())
            .collect()
    }
    fn a_file_holds(&self, needle: &Mutex<Option<String>>) -> bool {
        let Some(needle) = needle.lock().unwrap().clone() else {
            return false;
        };
        self.files
            .lock()
            .unwrap()
            .values()
            .any(|contents| contents.contains(&needle))
    }
    fn inverse_for(&self, key: &str) -> Option<Inverse> {
        self.reversed_inverses
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, i)| i.clone())
    }
}

impl Reconciler for RestartHost {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        let key = glyph.key();
        if self.fail_service.lock().unwrap().iter().any(|k| k == &key) {
            return Err(EnactError::Retryable(format!("scripted fail for {key}")));
        }
        match glyph {
            Glyph::Filesystem {
                path,
                entry: Entry::File { contents, perms },
            } => {
                let prior = self.files.lock().unwrap().get(path).cloned();
                if prior.as_deref() == contents.plain() {
                    return Ok(Outcome {
                        op: GlyphOp::Install {
                            cid,
                            glyph: glyph.clone(),
                        },
                        cid,
                        inverse: Inverse::Nothing,
                        changed: false,
                    });
                }
                self.files
                    .lock()
                    .unwrap()
                    .insert(path.clone(), contents.to_string());
                let inverse = match prior {
                    Some(p) => Inverse::RestoreFile {
                        path: path.clone(),
                        contents: p.into(),
                        perms: perms.clone(),
                    },
                    None => Inverse::DeleteFile { path: path.clone() },
                };
                Ok(Outcome {
                    op: GlyphOp::Install {
                        cid,
                        glyph: glyph.clone(),
                    },
                    cid,
                    inverse,
                    changed: true,
                })
            }
            Glyph::SystemdService { .. } => {
                let already = self.services.lock().unwrap().get(&key) == Some(&cid);
                self.services.lock().unwrap().insert(key.clone(), cid);
                Ok(Outcome {
                    op: GlyphOp::Install {
                        cid,
                        glyph: glyph.clone(),
                    },
                    cid,
                    inverse: if already {
                        Inverse::Nothing
                    } else {
                        inverse_of(glyph)
                    },
                    changed: !already,
                })
            }
            _ => Ok(Outcome {
                op: GlyphOp::Install {
                    cid,
                    glyph: glyph.clone(),
                },
                cid,
                inverse: inverse_of(glyph),
                changed: true,
            }),
        }
    }

    fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
        self.reversed_inverses
            .lock()
            .unwrap()
            .push((outcome.op.key(), outcome.inverse.clone()));
        self.services.lock().unwrap().remove(&outcome.op.key());
        let mut files = self.files.lock().unwrap();
        match &outcome.inverse {
            Inverse::RestoreFile { path, contents, .. } => {
                files.insert(path.clone(), contents.to_string());
            }
            _ => {
                files.remove(&file_path_of(&outcome.op));
            }
        }
        Ok(())
    }

    fn restart_unit(&self, unit: &str) -> EnactResult<()> {
        if self.a_file_holds(&self.restart_crashes_while_a_file_holds) {
            panic!("golemd died restarting {unit}");
        }
        self.restarts.lock().unwrap().push(unit.to_string());
        let files = self.files.lock().unwrap().clone();
        self.files_at_each_restart.lock().unwrap().push(files);
        if self.a_file_holds(&self.restart_fails_while_a_file_holds) {
            return Err(EnactError::Retryable(format!(
                "{unit} failed to start: image not found"
            )));
        }
        Ok(())
    }
}

fn file_path_of(op: &GlyphOp) -> String {
    match op.glyph() {
        Glyph::Filesystem { path, .. } => path.clone(),
        _ => String::new(),
    }
}

fn service(unit: &str) -> Glyph {
    Glyph::SystemdService { unit: unit.into() }
}

fn service_file(path: &str, contents: &str) -> Glyph {
    Glyph::Filesystem {
        path: path.into(),
        entry: Entry::File {
            contents: contents.into(),
            perms: Perms {
                mode: 0o644,
                owner: None,
                group: None,
            },
        },
    }
}

fn keep_leaf(name: &str, glyphs: Vec<Glyph>) -> Scroll {
    Scroll {
        name: name.into(),
        policy: Some(Policy {
            on_exhaust: Some(scroll_format::OnExhaust::Keep),
            ..Policy::default()
        }),
        notifies: vec![],
        contents: Contents::Glyphs(glyphs),
    }
}

fn leaf(name: &str, glyphs: Vec<Glyph>) -> Scroll {
    Scroll {
        name: name.into(),
        policy: None,
        notifies: vec![],
        contents: Contents::Glyphs(glyphs),
    }
}

fn manifest(scroll: Scroll) -> Vec<u8> {
    scroll_format::to_bytes(&Manifest::from_scrolls(vec![scroll], "test"))
}

fn foreman(rec: Arc<RestartHost>) -> Foreman {
    foreman_over(Arc::new(MemoryPlanRoom::new()), rec)
}

fn foreman_over(room: Arc<MemoryPlanRoom>, rec: Arc<RestartHost>) -> Foreman {
    Foreman::new("h1".into(), Box::new(room), Box::new(rec)).with_retry_config(RetryConfig {
        max_attempts: 1,
        base_delay_ms: 0,
        on_exhaust: OnExhaustConfig::Rollback,
        ..Default::default()
    })
}

const QUADLET: &str = "/etc/containers/systemd/app.container";
const GOOD_IMAGE: &str = "Image=reg/app:1.4.2";
const MISTYPED_IMAGE: &str = "Image=reg/app:1.4.2-typo";

fn app_with_image(image: &str) -> Vec<u8> {
    manifest(leaf(
        "h1",
        vec![service_file(QUADLET, image), service("app.service")],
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
    let rec = RestartHost::new();
    let f = foreman(rec.clone());
    f.apply_manifest(&app_with_image(GOOD_IMAGE)).unwrap();
    let restarts_before = rec.restarts().len();

    rec.fail_restart_while_a_file_holds(MISTYPED_IMAGE);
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
    let rec = RestartHost::new();
    let f = foreman(rec.clone());
    f.apply_manifest(&app_with_image(GOOD_IMAGE)).unwrap();

    rec.fail_restart_while_a_file_holds("Image=reg/app:");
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
    let with_drop_in = manifest(leaf(
        "h1",
        vec![
            service_file(QUADLET, GOOD_IMAGE),
            service_file(DROP_IN, "BrokenOverride=1"),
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
        let rec = RestartHost::new();
        let f = foreman(rec.clone());
        if let Some(before) = before {
            f.apply_manifest(&before).unwrap();
        }
        let restarts_before = rec.restarts().len();

        rec.fail_restart_while_a_file_holds(failing);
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
        manifest(Scroll {
            name: "h1".into(),
            policy: None,
            notifies: vec![],
            contents: Contents::Groups(vec![
                leaf("config", vec![service_file(QUADLET, image)]),
                leaf("app", vec![service("app.service")]),
            ]),
        })
    };
    let rec = RestartHost::new();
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
            let mut glyphs = vec![service_file(QUADLET, image), service("app.service")];
            if service_first {
                glyphs.reverse();
            }
            manifest(leaf("h1", glyphs))
        };
        let rec = RestartHost::new();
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
    let rec = RestartHost::new();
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
    let rec = RestartHost::new();
    foreman_over(room.clone(), rec.clone())
        .apply_manifest(&app_with_image(GOOD_IMAGE))
        .unwrap();

    let restarts_before = rec.restarts().len();
    rec.crash_restart_while_a_file_holds(MISTYPED_IMAGE);
    let crashing = foreman_over(room.clone(), rec.clone());
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crashing.apply_manifest(&app_with_image(MISTYPED_IMAGE))
    }));
    assert!(crashed.is_err());
    drop(crashing);
    rec.stop_crashing();

    let _recovered = foreman_over(room.clone(), rec.clone());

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
    let rec = RestartHost::new().fail_service_always("systemd:app.service");
    let f = foreman(rec.clone());
    let scroll = Scroll {
        name: "h1".into(),
        policy: None,
        notifies: vec![],
        contents: Contents::Groups(vec![keep_leaf(
            "app",
            vec![
                service_file("/etc/systemd/system/app.service", "v1"),
                service("app.service"),
            ],
        )]),
    };
    let bytes = manifest(scroll);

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
    let rec = RestartHost::new();
    let f = foreman(rec.clone());

    f.apply_manifest(&manifest(leaf(
        "h1",
        vec![
            service_file("/etc/systemd/system/app.service", "v1"),
            service("app.service"),
        ],
    )))
    .unwrap();

    rec.restarts.lock().unwrap().clear();
    f.apply_manifest(&manifest(leaf(
        "h1",
        vec![
            service_file("/etc/systemd/system/app.service", "v2"),
            service("app.service"),
        ],
    )))
    .unwrap();
    assert_eq!(
        rec.restarts(),
        vec!["app.service".to_string()],
        "the config-only change restarts the mapped service"
    );

    f.apply_manifest(&manifest(leaf(
        "h1",
        vec![service_file("/etc/systemd/system/app.service", "v2")],
    )))
    .unwrap();

    let inverse = rec
        .inverse_for("systemd:app.service")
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
    let apply_op = GlyphOp::Install {
        cid,
        glyph: glyph.clone(),
    };
    let restart_op = GlyphOp::Noop {
        cid,
        glyph: glyph.clone(),
    };

    room.open_attempt(Some(cid)).unwrap();
    room.set_attempt_phase(1, AttemptPhase::Enacting).unwrap();
    room.append_wal_step(
        1,
        0,
        "systemd:app.service",
        WalAction::Apply,
        WalStepState::Intended,
        &apply_op,
        Some(&inverse_of(&glyph)),
        None,
        &["h1".into()],
    )
    .unwrap();
    room.append_wal_step(
        1,
        0,
        "systemd:app.service",
        WalAction::Apply,
        WalStepState::Done,
        &apply_op,
        Some(&inverse_of(&glyph)),
        Some(true),
        &["h1".into()],
    )
    .unwrap();
    room.append_wal_step(
        1,
        1,
        "restart:app.service",
        WalAction::Restart,
        WalStepState::Intended,
        &restart_op,
        Some(&Inverse::Nothing),
        None,
        &["h1".into(), "<reloads>".into()],
    )
    .unwrap();

    let rec = RestartHost::new();
    let _f = Foreman::new("h1".into(), Box::new(room.clone()), Box::new(rec.clone()))
        .with_retry_config(RetryConfig {
            max_attempts: 1,
            base_delay_ms: 0,
            ..Default::default()
        });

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
    let inverses = rec.reversed_inverses.lock().unwrap();
    assert!(
        inverses.iter().all(|(k, _)| k != "restart:app.service"),
        "a Restart step is never reversed"
    );
    assert!(
        inverses.iter().any(|(k, _)| k == "systemd:app.service"),
        "the unsettled attempt's applied service is rolled back"
    );
}
