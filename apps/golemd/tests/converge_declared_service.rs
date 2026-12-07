use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use golemd::config::{OnExhaustConfig, RetryConfig};
use golemd::fake_reconciler::FakeReconciler;
use golemd::foreman::Foreman;
use golemd::host::CommandSink;
use golemd::journal::{GlyphOp, Inverse, Outcome, WalAction, WalStepState};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::reconciler::{EnactError, EnactResult, Reconciler};
use golemd::report::{GlyphAction, GlyphLine, GlyphOutcome, ReconcileReport, UnitOutcome};
use scroll_format::{ContentId, Contents, Entry, Glyph, Manifest, Perms, Scroll};

#[derive(Clone, Copy, Debug, PartialEq)]
struct UnitState {
    enabled: bool,
    active: bool,
}

const PRISTINE: UnitState = UnitState {
    enabled: false,
    active: false,
};

const RUNNING: UnitState = UnitState {
    enabled: true,
    active: true,
};

#[derive(Default)]
struct ServiceHost {
    units: Mutex<BTreeMap<String, UnitState>>,
    refuses_start: Mutex<Vec<String>>,
}

impl ServiceHost {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn state_of(&self, unit: &str) -> UnitState {
        self.units
            .lock()
            .unwrap()
            .get(unit)
            .copied()
            .unwrap_or(PRISTINE)
    }

    fn stop(&self, unit: &str) {
        let mut units = self.units.lock().unwrap();
        let state = units.entry(unit.into()).or_insert(PRISTINE);
        state.active = false;
    }

    fn refuse_start(&self, unit: &str) {
        self.refuses_start.lock().unwrap().push(unit.into());
    }
}

impl Reconciler for ServiceHost {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        let inverse = match glyph {
            Glyph::SystemdService { unit } => {
                let prior = self.state_of(unit);
                self.units.lock().unwrap().insert(unit.clone(), RUNNING);
                Inverse::DisableSystemdService {
                    unit: unit.clone(),
                    prior_enabled: prior.enabled,
                    prior_active: prior.active,
                    started_only: false,
                }
            }
            _ => Inverse::Nothing,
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

    fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
        if let Inverse::DisableSystemdService {
            unit,
            prior_enabled,
            prior_active,
            ..
        } = &outcome.inverse
        {
            self.units.lock().unwrap().insert(
                unit.clone(),
                UnitState {
                    enabled: *prior_enabled,
                    active: *prior_active,
                },
            );
        }
        Ok(())
    }

    fn converge_service(&self, unit: &str, _sink: &mut CommandSink<'_>) -> EnactResult<bool> {
        if self.state_of(unit) == RUNNING {
            return Ok(false);
        }
        if self.refuses_start.lock().unwrap().iter().any(|u| u == unit) {
            return Err(EnactError::Retryable(format!("{unit} refused to start")));
        }
        self.units.lock().unwrap().insert(unit.into(), RUNNING);
        Ok(true)
    }
}

fn service(unit: &str) -> Glyph {
    Glyph::SystemdService { unit: unit.into() }
}

fn config_file(path: &str, contents: &str) -> Glyph {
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

fn leaf(name: &str, glyphs: Vec<Glyph>) -> Scroll {
    Scroll {
        name: name.into(),
        policy: None,
        notifies: vec![],
        contents: Contents::Glyphs(glyphs),
    }
}

fn host_of_units(units: Vec<Scroll>) -> Scroll {
    Scroll {
        name: "h1".into(),
        policy: None,
        notifies: vec![],
        contents: Contents::Groups(units),
    }
}

fn manifest(scroll: Scroll) -> Vec<u8> {
    scroll_format::to_bytes(&Manifest::from_scrolls(vec![scroll], "test"))
}

fn foreman_over<R: Reconciler + 'static>(room: Arc<MemoryPlanRoom>, reconciler: R) -> Foreman {
    Foreman::new("h1".into(), Box::new(room), Box::new(reconciler)).with_retry_config(RetryConfig {
        max_attempts: 2,
        base_delay_ms: 0,
        on_exhaust: OnExhaustConfig::Rollback,
        ..Default::default()
    })
}

fn line<'a>(report: &'a ReconcileReport, glyph_key: &str) -> &'a GlyphLine {
    report
        .units
        .iter()
        .flat_map(|u| u.glyphs.iter())
        .find(|g| g.glyph_key == glyph_key)
        .unwrap_or_else(|| panic!("no report line for {glyph_key}"))
}

fn converge_rows(room: &MemoryPlanRoom) -> Vec<golemd::journal::WalStep> {
    room.wal_steps()
        .unwrap()
        .into_iter()
        .filter(|s| s.glyph_key.starts_with("converge:"))
        .collect()
}

#[test]
fn a_stopped_declared_service_is_started_by_the_next_apply() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let bytes = manifest(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    fake.stop_unit("app.service");
    let second = f.apply_manifest(&bytes).unwrap();

    let started = line(&second, "systemd:app.service");
    assert_eq!(started.action, GlyphAction::Start);
    assert_eq!(started.outcome, GlyphOutcome::Applied);
    let mut sink = |_: golemd::progress::EventLevel, _: &str| {};
    assert!(
        !fake.converge_service("app.service", &mut sink).unwrap(),
        "the apply left the unit running"
    );
    let rows = converge_rows(&room);
    assert!(rows.iter().any(|s| s.glyph_key == "converge:app.service"
        && s.action == WalAction::Converge
        && s.state == WalStepState::Done
        && s.inverse == Some(Inverse::Nothing)));
}

#[test]
fn a_running_declared_service_writes_no_step() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let bytes = manifest(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    let second = f.apply_manifest(&bytes).unwrap();

    assert!(converge_rows(&room).is_empty());
    let unchanged = line(&second, "systemd:app.service");
    assert_eq!(unchanged.action, GlyphAction::Noop);
    assert_eq!(unchanged.outcome, GlyphOutcome::Unchanged);
}

#[test]
fn converge_keeps_the_install_inverse() {
    let host = ServiceHost::new();
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), host.clone());
    let bytes = manifest(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    host.stop("app.service");
    f.apply_manifest(&bytes).unwrap();
    assert_eq!(host.state_of("app.service"), RUNNING);
    f.apply_manifest(&manifest(leaf("h1", vec![]))).unwrap();

    assert_eq!(host.state_of("app.service"), PRISTINE);
}

#[test]
fn a_failed_converge_fails_its_unit_and_spares_siblings() {
    let host = ServiceHost::new();
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), host.clone());
    let fleet = |web_config: &str| {
        manifest(host_of_units(vec![
            leaf("app", vec![service("app.service")]),
            leaf(
                "web",
                vec![
                    config_file("/etc/web.conf", web_config),
                    service("web.service"),
                ],
            ),
        ]))
    };

    f.apply_manifest(&fleet("v1")).unwrap();
    host.stop("app.service");
    host.refuse_start("app.service");
    let second = f.apply_manifest(&fleet("v2")).unwrap();

    let app = second
        .units
        .iter()
        .find(|u| u.unit_path.last().map(String::as_str) == Some("app"))
        .unwrap();
    assert_ne!(app.outcome, UnitOutcome::Settled);
    let failed = line(&second, "systemd:app.service");
    assert_eq!(failed.outcome, GlyphOutcome::Failed);
    assert_eq!(failed.action, GlyphAction::Start);
    assert_eq!(failed.attempts, 2);
    let web = second
        .units
        .iter()
        .find(|u| u.unit_path.last().map(String::as_str) == Some("web"))
        .unwrap();
    assert_eq!(web.outcome, UnitOutcome::Settled);
    assert_eq!(
        line(&second, "file:/etc/web.conf").outcome,
        GlyphOutcome::Applied
    );
    assert_eq!(host.state_of("web.service"), RUNNING);
    assert!(converge_rows(&room)
        .iter()
        .any(|s| s.glyph_key == "converge:app.service" && s.state == WalStepState::Failed));
}

struct AlwaysDownHost {
    converges: Mutex<usize>,
}

impl Reconciler for AlwaysDownHost {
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

    fn converge_service(&self, _unit: &str, _sink: &mut CommandSink<'_>) -> EnactResult<bool> {
        *self.converges.lock().unwrap() += 1;
        Ok(true)
    }
}

#[test]
fn a_service_declared_by_two_units_is_converged_once() {
    let host = Arc::new(AlwaysDownHost {
        converges: Mutex::new(0),
    });
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), host.clone());
    let bytes = manifest(host_of_units(vec![
        leaf("api", vec![service("app.service")]),
        leaf("worker", vec![service("app.service")]),
    ]));

    f.apply_manifest(&bytes).unwrap();
    *host.converges.lock().unwrap() = 0;
    let second = f.apply_manifest(&bytes).unwrap();

    let done_rows = converge_rows(&room)
        .into_iter()
        .filter(|s| s.state == WalStepState::Done)
        .count();
    assert_eq!(done_rows, 1);
    let lines: Vec<&GlyphLine> = second
        .units
        .iter()
        .flat_map(|u| u.glyphs.iter())
        .filter(|g| g.glyph_key == "systemd:app.service")
        .collect();
    assert_eq!(
        lines
            .iter()
            .filter(|g| g.action == GlyphAction::Start)
            .count(),
        1
    );
    assert!(lines
        .iter()
        .any(|g| g.action == GlyphAction::Noop && g.outcome == GlyphOutcome::Unchanged));
    assert_eq!(*host.converges.lock().unwrap(), 1);
}

#[test]
fn a_converge_fires_no_notifies() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let mut app = leaf("app", vec![service("app.service")]);
    app.notifies = vec!["other.service".into()];
    let bytes = manifest(host_of_units(vec![app]));

    f.apply_manifest(&bytes).unwrap();
    fake.stop_unit("app.service");
    let reload_rows_before = room
        .wal_steps()
        .unwrap()
        .iter()
        .filter(|s| s.action == WalAction::Reload)
        .count();
    let second = f.apply_manifest(&bytes).unwrap();

    assert_eq!(
        line(&second, "systemd:app.service").action,
        GlyphAction::Start
    );
    let reload_rows_after = room
        .wal_steps()
        .unwrap()
        .iter()
        .filter(|s| s.action == WalAction::Reload)
        .count();
    assert_eq!(reload_rows_after, reload_rows_before);
    assert!(second
        .units
        .iter()
        .all(|u| u.unit_path.last().map(String::as_str) != Some("<reloads>")));
}

#[test]
fn a_rebuilt_report_keys_a_converge_like_the_live_one() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), fake.clone());
    let bytes = manifest(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    fake.stop_unit("app.service");
    let live = f.apply_manifest(&bytes).unwrap();
    let reconcile_id = room
        .attempts()
        .unwrap()
        .iter()
        .map(|a| a.reconcile_id)
        .max()
        .unwrap();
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

struct NarratingHost;

impl Reconciler for NarratingHost {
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

    fn converge_service(&self, unit: &str, sink: &mut CommandSink<'_>) -> EnactResult<bool> {
        sink(
            golemd::progress::EventLevel::Info,
            &format!("systemctl enable --now {unit}"),
        );
        Ok(true)
    }
}

#[test]
fn a_converge_streams_its_events_under_the_service_key() {
    let room = Arc::new(MemoryPlanRoom::new());
    let f = foreman_over(room.clone(), NarratingHost);
    let bytes = manifest(leaf("h1", vec![service("app.service")]));

    f.apply_manifest(&bytes).unwrap();
    f.apply_manifest(&bytes).unwrap();
    let reconcile_id = room
        .attempts()
        .unwrap()
        .iter()
        .map(|a| a.reconcile_id)
        .max()
        .unwrap();

    let projection = f.progress_projection(reconcile_id, 0).unwrap().unwrap();

    let cmd_keys: Vec<&str> = projection
        .events
        .iter()
        .filter(|e| e.kind == golemd::progress::EventKind::Cmd)
        .map(|e| e.glyph_key.as_str())
        .collect();
    assert_eq!(cmd_keys, vec!["systemd:app.service"]);
    assert!(projection
        .events
        .iter()
        .all(|e| !e.glyph_key.starts_with("converge:")));
}
