use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use golemd::config::{OnExhaustConfig, RetryConfig};
use golemd::fake_reconciler::FakeReconciler;
use golemd::foreman::{Foreman, ForemanError, HostBusyReason, PlanScope};
use golemd::host::CommandSink;
use golemd::image_tags::{TagError, TagLister};
use golemd::journal::{GlyphOp, Inverse, Outcome, WalAction, WalStepState};
use golemd::observe::{Observation, Observations, Unknowable};
use golemd::plan_report::{Observed, Unobservable};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::reconciler::{inverse_of, EnactError, EnactResult, Reconciler};
use golemd::report::{FailClassReport, GlyphAction, GlyphOutcome, TopOutcome, UnitOutcome};
use scroll_format::{
    Chunk, ContentId, Contents, Entry, Glyph, HostValue, Manifest, Perms, Scroll, TagSource, Text,
};

#[derive(Default)]
struct Registry {
    tags: Mutex<BTreeMap<String, Vec<String>>>,
    unreachable: Mutex<Vec<String>>,
}

impl Registry {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn publish(&self, image: &str, tags: &[&str]) {
        self.tags
            .lock()
            .unwrap()
            .entry(image.to_string())
            .or_default()
            .extend(tags.iter().map(|tag| tag.to_string()));
    }

    fn go_dark(&self, image: &str) {
        self.unreachable.lock().unwrap().push(image.to_string());
    }
}

struct SharedRegistry(Arc<Registry>);

impl TagLister for SharedRegistry {
    fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError> {
        if self
            .0
            .unreachable
            .lock()
            .unwrap()
            .iter()
            .any(|i| i == image)
        {
            return Err(TagError::SkopeoFailed {
                image: image.to_string(),
                detail: "registry unreachable".to_string(),
            });
        }
        Ok(self
            .0
            .tags
            .lock()
            .unwrap()
            .get(image)
            .cloned()
            .unwrap_or_default())
    }
}

#[derive(Default)]
struct ContainerHost {
    files: Mutex<BTreeMap<String, String>>,
    lines: Mutex<Vec<String>>,
    restarts: Mutex<Vec<String>>,
    restarted_on: Mutex<Vec<Option<String>>>,
    start_fails_when_file_holds: Mutex<Option<String>>,
    restart_fails_when_file_holds: Mutex<Option<String>>,
    restart_crashes_when_file_holds: Mutex<Option<String>>,
}

impl ContainerHost {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn file(&self, path: &str) -> Option<String> {
        self.files.lock().unwrap().get(path).cloned()
    }

    fn restarts(&self) -> Vec<String> {
        self.restarts.lock().unwrap().clone()
    }

    fn fail_start_once_file_holds(&self, needle: &str) {
        *self.start_fails_when_file_holds.lock().unwrap() = Some(needle.to_string());
    }

    fn fail_restart_while_file_holds(&self, needle: &str) {
        *self.restart_fails_when_file_holds.lock().unwrap() = Some(needle.to_string());
    }

    fn crash_restart_while_file_holds(&self, needle: &str) {
        *self.restart_crashes_when_file_holds.lock().unwrap() = Some(needle.to_string());
    }

    fn stop_crashing(&self) {
        *self.restart_crashes_when_file_holds.lock().unwrap() = None;
    }

    fn quadlets_restarted_on(&self) -> Vec<Option<String>> {
        self.restarted_on.lock().unwrap().clone()
    }

    fn holds(&self, needle: &Mutex<Option<String>>) -> bool {
        let Some(needle) = needle.lock().unwrap().clone() else {
            return false;
        };
        self.files
            .lock()
            .unwrap()
            .values()
            .any(|contents| contents.contains(&needle))
    }

    fn receipt(glyph: &Glyph, cid: ContentId, inverse: Inverse, changed: bool) -> Outcome {
        Outcome {
            op: GlyphOp::Install {
                cid,
                glyph: glyph.clone(),
            },
            cid,
            inverse,
            changed,
        }
    }
}

impl Reconciler for ContainerHost {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        match glyph {
            Glyph::Filesystem {
                path,
                entry: Entry::File { contents, perms },
            } => {
                let written = contents
                    .plain()
                    .ok_or_else(|| EnactError::Fatal(format!("unresolved contents for {path}")))?
                    .to_string();
                let prior = self
                    .files
                    .lock()
                    .unwrap()
                    .insert(path.clone(), written.clone());
                let inverse = match &prior {
                    Some(p) => Inverse::RestoreFile {
                        path: path.clone(),
                        contents: p.clone().into(),
                        perms: perms.clone(),
                    },
                    None => Inverse::DeleteFile { path: path.clone() },
                };
                let changed = prior.as_deref() != Some(written.as_str());
                Ok(Self::receipt(glyph, cid, inverse, changed))
            }
            Glyph::LineInFile { line, .. } => {
                let written = line
                    .plain()
                    .ok_or_else(|| EnactError::Fatal("unresolved line".to_string()))?
                    .to_string();
                self.lines.lock().unwrap().push(written);
                Ok(Self::receipt(glyph, cid, inverse_of(glyph), true))
            }
            _ => Ok(Self::receipt(glyph, cid, inverse_of(glyph), true)),
        }
    }

    fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
        match &outcome.inverse {
            Inverse::RestoreFile { path, contents, .. } => {
                self.files
                    .lock()
                    .unwrap()
                    .insert(path.clone(), contents.to_string());
            }
            Inverse::DeleteFile { path } => {
                self.files.lock().unwrap().remove(path);
            }
            _ => {}
        }
        Ok(())
    }

    fn observe(&self, ops: &[GlyphOp]) -> Observations {
        ops.iter()
            .map(|op| {
                let observation = match op.glyph() {
                    Glyph::Filesystem {
                        path,
                        entry: Entry::File { contents, .. },
                    } => match contents.plain() {
                        None => Observation::Unknown(Unknowable::Sealed),
                        Some(wanted) if self.file(path).as_deref() == Some(wanted) => {
                            Observation::Realized
                        }
                        Some(_) => Observation::Divergent,
                    },
                    _ => Observation::Realized,
                };
                (op.key(), observation)
            })
            .collect()
    }

    fn restart_unit(&self, unit: &str) -> EnactResult<()> {
        if self.holds(&self.restart_crashes_when_file_holds) {
            panic!("golemd died restarting {unit}");
        }
        self.restarts.lock().unwrap().push(unit.to_string());
        self.restarted_on
            .lock()
            .unwrap()
            .push(self.file(APP_QUADLET));
        if self.holds(&self.restart_fails_when_file_holds) {
            return Err(EnactError::Retryable(format!(
                "{unit} failed to restart: image not found"
            )));
        }
        Ok(())
    }

    fn converge_service(&self, _unit: &str, _sink: &mut CommandSink<'_>) -> EnactResult<bool> {
        let needle = self.start_fails_when_file_holds.lock().unwrap().clone();
        let holds = |needle: &str| {
            self.files
                .lock()
                .unwrap()
                .values()
                .any(|contents| contents.contains(needle))
        };
        match needle {
            Some(needle) if holds(&needle) => Err(EnactError::Retryable(
                "app.service failed to start".to_string(),
            )),
            _ => Ok(false),
        }
    }
}

const APP_QUADLET: &str = "/etc/containers/systemd/app.container";
const WEB_QUADLET: &str = "/etc/containers/systemd/web.container";

fn image_tag(image: &str, range: &str) -> Chunk {
    Chunk::Resolve(HostValue::ImageTag {
        image: image.to_string(),
        range: range.to_string(),
        source: TagSource::Registry,
    })
}

fn quadlet(path: &str, image: &str, range: &str) -> Glyph {
    Glyph::Filesystem {
        path: path.to_string(),
        entry: Entry::File {
            contents: Text::composed(vec![
                Chunk::Lit(format!("Image={image}:")),
                image_tag(image, range),
            ]),
            perms: Perms {
                mode: 0o644,
                owner: None,
                group: None,
            },
        },
    }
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

fn service(unit: &str) -> Glyph {
    Glyph::SystemdService {
        unit: unit.to_string(),
    }
}

fn apt(name: &str) -> Glyph {
    Glyph::AptPackage {
        name: name.to_string(),
    }
}

fn leaf(name: &str, glyphs: Vec<Glyph>) -> Scroll {
    Scroll {
        name: name.to_string(),
        policy: None,
        notifies: vec![],
        contents: Contents::Glyphs(glyphs),
    }
}

fn host(units: Vec<Scroll>) -> Vec<u8> {
    let scroll = Scroll {
        name: "h1".to_string(),
        policy: None,
        notifies: vec![],
        contents: Contents::Groups(units),
    };
    scroll_format::to_bytes(&Manifest::from_scrolls(vec![scroll], "test"))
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

fn quiet_retry() -> RetryConfig {
    RetryConfig {
        max_attempts: 1,
        base_delay_ms: 0,
        on_exhaust: OnExhaustConfig::Rollback,
        ..Default::default()
    }
}

fn foreman(rec: Arc<ContainerHost>, registry: Arc<Registry>) -> Foreman {
    foreman_over(Arc::new(MemoryPlanRoom::new()), rec, registry)
}

fn foreman_over(
    room: Arc<MemoryPlanRoom>,
    rec: Arc<ContainerHost>,
    registry: Arc<Registry>,
) -> Foreman {
    Foreman::new("h1".into(), Box::new(room), Box::new(rec))
        .with_retry_config(quiet_retry())
        .with_tag_lister(Box::new(SharedRegistry(registry)))
}

fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

#[test]
fn first_apply_writes_the_highest_matching_tag() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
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
fn a_new_tag_replaces_the_file_and_restarts_the_unit() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    let restarts_before = rec.restarts().len();

    registry.publish("reg/app", &["v1.4.3"]);
    let report = f.apply_manifest(&bytes).unwrap();

    let quadlet_line = report
        .units
        .iter()
        .flat_map(|unit| &unit.glyphs)
        .find(|line| line.glyph_key == format!("file:{APP_QUADLET}"))
        .unwrap();
    assert_eq!(quadlet_line.action, GlyphAction::Replace);
    assert_eq!(quadlet_line.outcome, GlyphOutcome::Applied);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.3")
    );
    assert!(report
        .units
        .iter()
        .flat_map(|unit| &unit.glyphs)
        .any(|line| line.glyph_key == "restart:app.service"));
    assert_eq!(rec.restarts()[restarts_before..], ["app.service"]);
}

#[test]
fn rollback_restores_the_prior_tag() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();

    registry.publish("reg/app", &["v1.4.3"]);
    rec.fail_start_once_file_holds("v1.4.3");
    let report = f.apply_manifest(&bytes).unwrap();

    assert_eq!(report.units[0].outcome, UnitOutcome::RolledBack);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

fn report_units_named(report: &golemd::report::ReconcileReport) -> Vec<Vec<String>> {
    report
        .units
        .iter()
        .map(|unit| unit.unit_path.clone())
        .collect()
}

fn reloads_path() -> Vec<String> {
    unit_path("<reloads>")
}

#[test]
fn a_failed_restart_of_a_new_tag_rolls_the_unit_back() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    let restarts_before = rec.quadlets_restarted_on().len();

    registry.publish("reg/app", &["v1.4.3"]);
    rec.fail_restart_while_file_holds("v1.4.3");
    let report = f.apply_manifest(&bytes).unwrap();

    let app = report
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path("app"))
        .unwrap();
    assert_eq!(app.outcome, UnitOutcome::RolledBack);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
    assert_eq!(
        rec.quadlets_restarted_on()[restarts_before..],
        [
            Some("Image=reg/app:v1.4.3".to_string()),
            Some("Image=reg/app:v1.4.2".to_string()),
        ]
    );
    let failure = app
        .failures
        .iter()
        .find(|failure| failure.glyph_key == "restart:app.service")
        .unwrap();
    assert!(
        failure.message.contains("failed to restart"),
        "{}",
        failure.message
    );
    assert!(failure.rolled_back);
    assert!(!report_units_named(&report).contains(&reloads_path()));
}

#[test]
fn a_successful_restart_of_a_new_tag_restarts_once() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    let restarts_before = rec.restarts().len();

    registry.publish("reg/app", &["v1.4.3"]);
    let report = f.apply_manifest(&bytes).unwrap();

    assert_eq!(rec.restarts()[restarts_before..], ["app.service"]);
    let app = report
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path("app"))
        .unwrap();
    assert_eq!(app.outcome, UnitOutcome::Settled);
    let restart = app
        .glyphs
        .iter()
        .find(|line| line.glyph_key == "restart:app.service")
        .unwrap();
    assert_eq!(restart.action, GlyphAction::Restart);
    assert_eq!(restart.outcome, GlyphOutcome::Applied);
    assert!(!report_units_named(&report).contains(&reloads_path()));
}

#[test]
fn a_failed_restart_after_rollback_is_reported() {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman_over(room.clone(), rec.clone(), registry.clone());
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();

    registry.publish("reg/app", &["v1.4.3"]);
    rec.fail_restart_while_file_holds("Image=reg/app:");
    let live = f.apply_manifest(&bytes).unwrap();

    let restored_key = "restart-restored:app.service";
    let app = live
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path("app"))
        .unwrap();
    assert_eq!(app.outcome, UnitOutcome::RolledBack);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
    let failure = app
        .failures
        .iter()
        .find(|failure| failure.glyph_key == restored_key)
        .unwrap();
    assert!(failure.message.contains("restored"), "{}", failure.message);
    assert!(
        failure.message.contains("failed to restart"),
        "{}",
        failure.message
    );
    let line = app
        .glyphs
        .iter()
        .find(|line| line.glyph_key == restored_key)
        .unwrap();
    assert_eq!(
        (line.action, line.outcome),
        (GlyphAction::Restart, GlyphOutcome::Failed)
    );

    let reattached = foreman_over(room, rec, registry);
    let reconcile_id = reattached.latest_reconcile_id().unwrap().unwrap();
    let rebuilt = reattached
        .progress_projection(reconcile_id, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();
    let rebuilt_app = rebuilt
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path("app"))
        .unwrap();
    assert_ne!(rebuilt_app.outcome, UnitOutcome::Settled);
    assert!(rebuilt_app
        .glyphs
        .iter()
        .any(|line| line.glyph_key == restored_key && line.outcome == GlyphOutcome::Failed));
}

#[test]
fn a_rolled_back_new_drop_in_restarts_the_unit_on_the_restored_config() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry);
    f.apply_manifest(&host(vec![app_unit()])).unwrap();
    let restarts_before = rec.restarts().len();

    let drop_in = "/etc/systemd/system/app.service.d/override.conf";
    rec.fail_restart_while_file_holds("BrokenOverride");
    let report = f
        .apply_manifest(&host(vec![leaf(
            "app",
            vec![
                quadlet(APP_QUADLET, "reg/app", "^1.3"),
                Glyph::Filesystem {
                    path: drop_in.to_string(),
                    entry: Entry::File {
                        contents: Text::composed(vec![Chunk::Lit("BrokenOverride=1".into())]),
                        perms: Perms {
                            mode: 0o644,
                            owner: None,
                            group: None,
                        },
                    },
                },
                service("app.service"),
            ],
        )]))
        .unwrap();

    let app = &report.units[0];
    assert_eq!(app.outcome, UnitOutcome::RolledBack);
    assert_eq!(rec.file(drop_in), None);
    assert_eq!(
        rec.restarts()[restarts_before..],
        ["app.service", "app.service"]
    );
    let restored = app
        .glyphs
        .iter()
        .find(|line| line.glyph_key == "restart-restored:app.service")
        .unwrap();
    assert_eq!(restored.outcome, GlyphOutcome::Applied);
}

#[test]
fn a_rolled_back_fresh_unit_is_not_restarted_after_its_definition_is_removed() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry);
    rec.fail_restart_while_file_holds("v1.4.2");

    let report = f.apply_manifest(&host(vec![app_unit()])).unwrap();

    assert_eq!(report.units[0].outcome, UnitOutcome::RolledBack);
    assert_eq!(rec.file(APP_QUADLET), None);
    assert_eq!(rec.restarts(), ["app.service"]);
    assert!(report.units[0]
        .glyphs
        .iter()
        .all(|line| line.glyph_key != "restart-restored:app.service"));
}

#[test]
fn the_plan_shows_an_in_unit_restart_under_its_leaf() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec, registry.clone());
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();

    registry.publish("reg/app", &["v1.4.3"]);
    let plan = f.plan_manifest(&bytes).unwrap();

    let app_ops: Vec<(&str, GlyphAction)> = plan
        .ops
        .iter()
        .filter(|op| op.unit_path == unit_path("app"))
        .map(|op| (op.glyph_key.as_str(), op.action))
        .collect();
    assert_eq!(
        app_ops,
        vec![
            (
                "file:/etc/containers/systemd/app.container",
                GlyphAction::Replace
            ),
            ("systemd:app.service", GlyphAction::Noop),
            ("restart:app.service", GlyphAction::Restart),
        ]
    );
    assert!(plan.reloads.is_empty(), "{:?}", plan.reloads);
}

#[test]
fn an_undeclared_units_config_change_still_restarts_after_all_units() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![leaf(
        "web",
        vec![quadlet(WEB_QUADLET, "reg/web", "^3"), apt("curl")],
    )]);
    f.apply_manifest(&bytes).unwrap();
    let restarts_before = rec.restarts().len();

    registry.publish("reg/web", &["v3.2.0"]);
    let report = f.apply_manifest(&bytes).unwrap();

    assert_eq!(rec.restarts()[restarts_before..], ["web.service"]);
    assert_eq!(
        report_units_named(&report),
        vec![unit_path("web"), reloads_path()]
    );
    let reloads = report.units.last().unwrap();
    assert_eq!(reloads.glyphs[0].glyph_key, "restart:web.service");
    assert!(report.units[0]
        .glyphs
        .iter()
        .all(|line| line.action != GlyphAction::Restart));
}

#[test]
fn an_interrupted_in_unit_restart_is_rolled_back_and_restarted_on_the_restored_tag() {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let bytes = host(vec![app_unit()]);
    foreman_over(room.clone(), rec.clone(), registry.clone())
        .apply_manifest(&bytes)
        .unwrap();

    registry.publish("reg/app", &["v1.4.3"]);
    rec.crash_restart_while_file_holds("v1.4.3");
    let crashing = foreman_over(room.clone(), rec.clone(), registry.clone());
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crashing.apply_manifest(&bytes)
    }));
    assert!(crashed.is_err());
    drop(crashing);
    rec.stop_crashing();
    let restarts_before = rec.quadlets_restarted_on().len();

    let _recovered = foreman_over(room.clone(), rec.clone(), registry);

    let attempt = room.latest_attempt().unwrap().unwrap();
    assert_eq!(attempt.phase, golemd::journal::AttemptPhase::RolledBack);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
    assert_eq!(
        rec.quadlets_restarted_on()[restarts_before..],
        [Some("Image=reg/app:v1.4.2".to_string())]
    );
    let steps = room.wal_steps_for(attempt.reconcile_id).unwrap();
    let restart_rows: Vec<_> = steps
        .iter()
        .filter(|step| step.glyph_key == "restart:app.service")
        .map(|step| (step.unit_path.clone(), step.state))
        .collect();
    assert_eq!(
        restart_rows,
        vec![
            (unit_path("app"), WalStepState::Intended),
            (unit_path("app"), WalStepState::Failed),
        ]
    );
}

#[test]
fn an_unresolvable_unit_fails_alone_and_removes_nothing() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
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

    let app_report = report
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path("app"))
        .unwrap();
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

    let web_report = report
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path("web"))
        .unwrap();
    assert_eq!(web_report.outcome, UnitOutcome::Settled);
    assert!(web_report
        .glyphs
        .iter()
        .any(|line| line.glyph_key == "apt:curl" && line.outcome == GlyphOutcome::Applied));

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
fn the_applied_state_keeps_the_unresolved_scroll_so_the_next_reconcile_re_resolves() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();

    registry.publish("reg/app", &["v1.4.3"]);
    let applied = f.applied_state().unwrap().unwrap();
    assert!(applied.scroll.all_glyphs().iter().any(|glyph| matches!(
        glyph,
        Glyph::Filesystem { entry: Entry::File { contents, .. }, .. } if contents.plain().is_none()
    )));
    f.apply_manifest(&bytes).unwrap();

    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.3")
    );
}

#[test]
fn plan_lists_each_pick() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.3.0", "v1.4.2", "v2.0.0"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec, registry);
    let bytes = host(vec![
        app_unit(),
        leaf("web", vec![quadlet(WEB_QUADLET, "reg/web", "^3")]),
    ]);

    let plan = f.plan_manifest(&bytes).unwrap();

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
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry);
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
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/web", &["v3.1.0"]);
    registry.go_dark("reg/app");
    let f = foreman(rec, registry);
    let bytes = host(vec![
        app_unit(),
        leaf("web", vec![quadlet(WEB_QUADLET, "reg/web", "^3")]),
    ]);

    let plan = f
        .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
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
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry);
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    let restarts_before = rec.restarts().len();

    let report = f.apply_manifest(&bytes).unwrap();

    let quadlet_line = report
        .units
        .iter()
        .flat_map(|unit| &unit.glyphs)
        .find(|line| line.glyph_key == format!("file:{APP_QUADLET}"))
        .unwrap();
    assert_eq!(quadlet_line.action, GlyphAction::Noop);
    assert_eq!(quadlet_line.outcome, GlyphOutcome::Unchanged);
    assert_eq!(rec.restarts().len(), restarts_before);
}

#[test]
fn a_held_unit_fails_retryably() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.go_dark("reg/app");
    let f = foreman(rec, registry);

    let report = f.apply_manifest(&host(vec![app_unit()])).unwrap();

    assert!(!report.units[0].failures.is_empty());
    assert!(report.units[0]
        .failures
        .iter()
        .all(|failure| failure.class == FailClassReport::Retryable));
    let json = serde_json::to_value(&report.units[0].failures[0]).unwrap();
    assert_eq!(json["class"], "retryable");
}

#[test]
fn a_held_unit_still_starts_its_down_service() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = Foreman::new("h1".into(), Box::new(room.clone()), Box::new(fake.clone()))
        .with_retry_config(quiet_retry())
        .with_tag_lister(Box::new(SharedRegistry(registry.clone())));
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    registry.go_dark("reg/app");
    fake.stop_unit("app.service");

    let report = f.apply_manifest(&bytes).unwrap();

    let held_reconcile = f.latest_reconcile_id().unwrap().unwrap();
    let rows: Vec<_> = room
        .wal_steps()
        .unwrap()
        .into_iter()
        .filter(|step| step.reconcile_id == held_reconcile)
        .collect();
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
    let mut sink = |_: golemd::progress::EventLevel, _: &str| {};
    assert!(
        !fake.converge_service("app.service", &mut sink).unwrap(),
        "the held apply left the unit running"
    );
    assert_eq!(report.units[0].outcome, UnitOutcome::Partial);
    assert!(report.units[0]
        .glyphs
        .iter()
        .all(|line| line.outcome == GlyphOutcome::Failed));
}

#[test]
fn a_rebuilt_report_keeps_a_held_unit() {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/web", &["v3.1.0"]);
    registry.go_dark("reg/app");
    let bytes = host(vec![
        app_unit(),
        leaf("web", vec![quadlet(WEB_QUADLET, "reg/web", "^3")]),
    ]);
    let live = foreman_over(room.clone(), rec.clone(), registry.clone())
        .apply_manifest(&bytes)
        .unwrap();

    let restarted = foreman_over(room, rec, registry);
    let reconcile_id = restarted.latest_reconcile_id().unwrap().unwrap();
    let rebuilt = restarted
        .progress_projection(reconcile_id, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();

    assert_eq!(live.outcome, TopOutcome::Partial);
    assert_eq!(rebuilt.outcome, TopOutcome::Partial);
    let lines = |report: &golemd::report::ReconcileReport| {
        let mut units = report
            .units
            .iter()
            .map(|unit| {
                (
                    unit.unit_path.clone(),
                    unit.outcome,
                    unit.glyphs
                        .iter()
                        .map(|line| (line.glyph_key.clone(), line.action, line.outcome))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        units.sort_by(|left, right| left.0.cmp(&right.0));
        units
    };
    assert_eq!(lines(&rebuilt), lines(&live));
}

fn failed_units_json(report: &golemd::report::ReconcileReport) -> Vec<serde_json::Value> {
    let mut units: Vec<serde_json::Value> = report
        .units
        .iter()
        .filter(|unit| !unit.failures.is_empty())
        .map(|unit| {
            serde_json::json!({
                "unit_path": unit.unit_path,
                "outcome": unit.outcome,
                "failures": unit.failures,
                "failed_glyphs": unit
                    .glyphs
                    .iter()
                    .filter(|line| line.outcome == GlyphOutcome::Failed)
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    units.sort_by_key(|unit| unit["unit_path"].to_string());
    units
}

fn failures_json(report: &golemd::report::ReconcileReport) -> Vec<serde_json::Value> {
    failed_units_json(report)
        .into_iter()
        .flat_map(|unit| unit["failures"].as_array().cloned().unwrap_or_default())
        .collect()
}

fn keeping_foreman_over(
    room: Arc<MemoryPlanRoom>,
    rec: Arc<ContainerHost>,
    registry: Arc<Registry>,
) -> Foreman {
    Foreman::new("h1".into(), Box::new(room), Box::new(rec))
        .with_retry_config(RetryConfig {
            on_exhaust: OnExhaustConfig::Keep,
            ..quiet_retry()
        })
        .with_tag_lister(Box::new(SharedRegistry(registry)))
}

fn rebuilt_report(
    room: Arc<MemoryPlanRoom>,
    rec: Arc<ContainerHost>,
    registry: Arc<Registry>,
) -> golemd::report::ReconcileReport {
    let restarted = foreman_over(room, rec, registry);
    let reconcile_id = restarted.latest_reconcile_id().unwrap().unwrap();
    restarted
        .progress_projection(reconcile_id, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap()
}

fn live_and_rebuilt_held_reports(
    registry: Arc<Registry>,
) -> (
    golemd::report::ReconcileReport,
    golemd::report::ReconcileReport,
) {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let live = foreman_over(room.clone(), rec.clone(), registry.clone())
        .apply_manifest(&host(vec![app_unit()]))
        .unwrap();
    (live, rebuilt_report(room, rec, registry))
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_a_unit_held_by_an_unreachable_registry() {
    let registry = Registry::new();
    registry.go_dark("reg/app");

    let (live, rebuilt) = live_and_rebuilt_held_reports(registry);

    let failures = failures_json(&live);
    assert!(!failures.is_empty());
    assert!(failures
        .iter()
        .all(|failure| failure["class"] == "retryable"
            && failure["message"]
                .as_str()
                .unwrap()
                .contains("registry unreachable")));
    assert_eq!(failed_units_json(&rebuilt), failed_units_json(&live));
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_a_unit_held_because_no_tag_matched() {
    let registry = Registry::new();
    registry.publish("reg/app", &["v2.0.0"]);

    let (live, rebuilt) = live_and_rebuilt_held_reports(registry);

    let failures = failures_json(&live);
    assert!(!failures.is_empty());
    assert!(failures
        .iter()
        .all(|failure| failure["message"].as_str().unwrap().contains("^1.3")));
    assert_eq!(failed_units_json(&rebuilt), failed_units_json(&live));
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_a_failed_in_unit_restart() {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let bytes = host(vec![app_unit()]);
    let f = keeping_foreman_over(room.clone(), rec.clone(), registry.clone());
    f.apply_manifest(&bytes).unwrap();
    registry.publish("reg/app", &["v1.4.3"]);
    rec.fail_restart_while_file_holds("v1.4.3");

    let live = f.apply_manifest(&bytes).unwrap();
    let rebuilt = rebuilt_report(room, rec, registry);

    assert_eq!(failures_json(&live)[0]["glyph_key"], "restart:app.service");
    assert_eq!(failures_json(&live)[0]["class"], "retries-exhausted");
    assert_eq!(failed_units_json(&rebuilt), failed_units_json(&live));
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_a_failed_end_of_apply_restart() {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/web", &["v3.1.0"]);
    let bytes = host(vec![leaf(
        "web",
        vec![quadlet(WEB_QUADLET, "reg/web", "^3"), apt("curl")],
    )]);
    let f = keeping_foreman_over(room.clone(), rec.clone(), registry.clone());
    f.apply_manifest(&bytes).unwrap();
    registry.publish("reg/web", &["v3.2.0"]);
    rec.fail_restart_while_file_holds("v3.2.0");

    let live = f.apply_manifest(&bytes).unwrap();
    let rebuilt = rebuilt_report(room, rec, registry);

    assert_eq!(failures_json(&live)[0]["glyph_key"], "restart:web.service");
    assert_eq!(failures_json(&live)[0]["class"], "fatal");
    assert_eq!(failed_units_json(&rebuilt), failed_units_json(&live));
}

#[test]
fn a_rebuilt_report_keeps_the_class_reason_and_attempts_of_a_failed_restart_onto_the_restored_config(
) {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let bytes = host(vec![app_unit()]);
    let f = foreman_over(room.clone(), rec.clone(), registry.clone());
    f.apply_manifest(&bytes).unwrap();
    registry.publish("reg/app", &["v1.4.3"]);
    rec.fail_restart_while_file_holds("Image=reg/app");

    let live = f.apply_manifest(&bytes).unwrap();
    let rebuilt = rebuilt_report(room, rec, registry);

    let restored = |report: &golemd::report::ReconcileReport| {
        failures_json(report)
            .into_iter()
            .filter(|failure| failure["glyph_key"] == "restart-restored:app.service")
            .map(|failure| {
                (
                    failure["class"].clone(),
                    failure["attempts"].clone(),
                    failure["message"].clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(restored(&live).len(), 1);
    assert!(restored(&live)[0]
        .2
        .as_str()
        .unwrap()
        .contains("could not restart app.service onto the restored config"));
    assert_eq!(restored(&rebuilt), restored(&live));
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_a_failed_start() {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let bytes = host(vec![app_unit()]);
    let f = keeping_foreman_over(room.clone(), rec.clone(), registry.clone());
    f.apply_manifest(&bytes).unwrap();
    rec.fail_start_once_file_holds("v1.4.2");

    let live = f.apply_manifest(&bytes).unwrap();
    let rebuilt = rebuilt_report(room, rec, registry);

    assert_eq!(failures_json(&live)[0]["glyph_key"], "systemd:app.service");
    assert_eq!(failed_units_json(&rebuilt), failed_units_json(&live));
}

fn live_and_rebuilt_held_reports_after_a_first_apply(
    rec: Arc<ContainerHost>,
    on_second_apply: impl FnOnce(&ContainerHost),
) -> (
    golemd::report::ReconcileReport,
    golemd::report::ReconcileReport,
) {
    let room = Arc::new(MemoryPlanRoom::new());
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let bytes = host(vec![app_unit()]);
    let f = foreman_over(room.clone(), rec.clone(), registry.clone());
    f.apply_manifest(&bytes).unwrap();
    registry.go_dark("reg/app");
    on_second_apply(&rec);

    let live = f.apply_manifest(&bytes).unwrap();
    (live, rebuilt_report(room, rec, registry))
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_a_held_unit_whose_start_fails() {
    let (live, rebuilt) =
        live_and_rebuilt_held_reports_after_a_first_apply(ContainerHost::new(), |rec| {
            rec.fail_start_once_file_holds("v1.4.2")
        });

    let failures = failures_json(&live);
    assert!(!failures.is_empty());
    assert!(failures
        .iter()
        .all(|failure| failure["class"] == "retryable"));
    assert_eq!(failed_units_json(&rebuilt), failed_units_json(&live));
}

#[test]
fn a_rebuilt_report_matches_the_live_one_for_a_held_unit_whose_down_service_starts() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let foreman_over_fake = |room: Arc<MemoryPlanRoom>| {
        Foreman::new("h1".into(), Box::new(room), Box::new(fake.clone()))
            .with_retry_config(quiet_retry())
            .with_tag_lister(Box::new(SharedRegistry(registry.clone())))
    };
    let bytes = host(vec![app_unit()]);
    let f = foreman_over_fake(room.clone());
    f.apply_manifest(&bytes).unwrap();
    registry.go_dark("reg/app");
    fake.stop_unit("app.service");

    let live = f.apply_manifest(&bytes).unwrap();
    let restarted = foreman_over_fake(room);
    let reconcile_id = restarted.latest_reconcile_id().unwrap().unwrap();
    let rebuilt = restarted
        .progress_projection(reconcile_id, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();

    assert!(failures_json(&live)
        .iter()
        .any(|failure| failure["glyph_key"] == "systemd:app.service"));
    assert_eq!(failed_units_json(&rebuilt), failed_units_json(&live));
}

type ViewLine = (Vec<String>, String, serde_json::Value, serde_json::Value);

fn failed_unit_lines_in_report(report: &golemd::report::ReconcileReport) -> Vec<ViewLine> {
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

#[test]
fn the_progress_view_agrees_with_the_report_for_a_held_unit_whose_down_service_starts() {
    let fake = Arc::new(FakeReconciler::new());
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = Foreman::new(
        "h1".into(),
        Box::new(Arc::new(MemoryPlanRoom::new())),
        Box::new(fake.clone()),
    )
    .with_retry_config(quiet_retry())
    .with_tag_lister(Box::new(SharedRegistry(registry.clone())));
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    registry.go_dark("reg/app");
    fake.stop_unit("app.service");

    let report = f.apply_manifest(&bytes).unwrap();

    let report_lines = failed_unit_lines_in_report(&report);
    assert!(report_lines
        .iter()
        .any(|line| line.1 == "systemd:app.service" && line.3 == "failed"));
    assert_eq!(the_same_lines_in_progress(&f, &report_lines), report_lines);
}

#[test]
fn the_progress_view_agrees_with_the_report_for_a_held_unit_whose_start_fails() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit()]);
    f.apply_manifest(&bytes).unwrap();
    registry.go_dark("reg/app");
    rec.fail_start_once_file_holds("v1.4.2");

    let report = f.apply_manifest(&bytes).unwrap();

    let report_lines = failed_unit_lines_in_report(&report);
    assert!(report_lines
        .iter()
        .any(|line| line.1 == "systemd:app.service" && line.3 == "failed"));
    assert_eq!(the_same_lines_in_progress(&f, &report_lines), report_lines);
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
        Foreman::new(
            "h1".into(),
            Box::new(MemoryPlanRoom::new()),
            Box::new(ContainerHost::new()),
        )
        .with_retry_config(quiet_retry())
        .with_tag_lister(Box::new(ProbingRegistry(probe.clone()))),
    );
    probe.foreman.set(Arc::downgrade(&f)).unwrap();

    f.apply_manifest(&bytes).unwrap();

    assert_eq!(*probe.saw.lock().unwrap(), ["lock held"]);
}
