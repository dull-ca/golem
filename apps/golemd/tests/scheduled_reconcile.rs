use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use golemd::config::{OnExhaustConfig, RetryConfig};
use golemd::fake_reconciler::FakeReconciler;
use golemd::foreman::{Foreman, ForemanError};
use golemd::image_tags::{TagError, TagLister};
use golemd::journal::{GlyphOp, Inverse, Outcome, WalAction, WalStepState};
use golemd::observe::{Observation, Observations};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::reconciler::{inverse_of, EnactError, EnactResult, Reconciler};
use golemd::report::{GlyphAction, ImagePick, UnitOutcome};
use scroll_format::{
    Chunk, ContentId, Contents, Entry, Glyph, HostValue, Manifest, Perms, Scroll, TagSource, Text,
};

#[derive(Default)]
struct Registry {
    tags: Mutex<BTreeMap<String, Vec<String>>>,
    unreachable: Mutex<Vec<String>>,
    listed: Mutex<Vec<String>>,
    panics_once: AtomicBool,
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

    fn panic_on_next_listing(&self) {
        self.panics_once.store(true, Ordering::SeqCst);
    }

    fn forget_listings(&self) {
        self.listed.lock().unwrap().clear();
    }

    fn listed(&self) -> Vec<String> {
        self.listed.lock().unwrap().clone()
    }
}

struct SharedRegistry(Arc<Registry>);

impl TagLister for SharedRegistry {
    fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError> {
        if self.0.panics_once.swap(false, Ordering::SeqCst) {
            panic!("registry client panicked listing {image}");
        }
        self.0.listed.lock().unwrap().push(image.to_string());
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
    restart_fails_while_quadlet_holds: Mutex<Option<String>>,
    restarts: Mutex<Vec<RestartAttempt>>,
    failed_restart_takes: Mutex<Option<(Arc<Mutex<Instant>>, Duration)>>,
}

#[derive(Debug, Clone, PartialEq)]
struct RestartAttempt {
    unit: String,
    quadlet: Option<String>,
    succeeded: bool,
}

fn quadlet_of(unit: &str) -> String {
    format!(
        "/etc/containers/systemd/{}.container",
        unit.trim_end_matches(".service")
    )
}

impl ContainerHost {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn file(&self, path: &str) -> Option<String> {
        self.files.lock().unwrap().get(path).cloned()
    }

    fn fail_restart_while_quadlet_holds(&self, needle: &str) {
        *self.restart_fails_while_quadlet_holds.lock().unwrap() = Some(needle.to_string());
    }

    fn let_failed_restarts_take(&self, clock: Arc<Mutex<Instant>>, spent: Duration) {
        *self.failed_restart_takes.lock().unwrap() = Some((clock, spent));
    }

    fn restarts(&self) -> Vec<RestartAttempt> {
        self.restarts.lock().unwrap().clone()
    }
}

impl Reconciler for ContainerHost {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        let (inverse, changed) = match glyph {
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
                let changed = prior.as_deref() != Some(written.as_str());
                let inverse = match prior {
                    Some(p) => Inverse::RestoreFile {
                        path: path.clone(),
                        contents: p.into(),
                        perms: perms.clone(),
                    },
                    None => Inverse::DeleteFile { path: path.clone() },
                };
                (inverse, changed)
            }
            _ => (inverse_of(glyph), true),
        };
        Ok(Outcome {
            op: GlyphOp::Install {
                cid,
                glyph: glyph.clone(),
            },
            cid,
            inverse,
            changed,
        })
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
        let mut observations = Observations::default();
        for op in ops {
            let observation = match op.glyph() {
                Glyph::Filesystem {
                    path,
                    entry: Entry::File { contents, .. },
                } if self.file(path).as_deref() != contents.plain() => Observation::Divergent,
                _ => Observation::Realized,
            };
            observations.record(op.key(), observation);
        }
        observations
    }

    fn restart_unit(&self, unit: &str) -> EnactResult<()> {
        let quadlet = self.file(&quadlet_of(unit));
        let needle = self
            .restart_fails_while_quadlet_holds
            .lock()
            .unwrap()
            .clone();
        let succeeded = !matches!(
            (&needle, &quadlet),
            (Some(needle), Some(contents)) if contents.contains(needle.as_str())
        );
        self.restarts.lock().unwrap().push(RestartAttempt {
            unit: unit.to_string(),
            quadlet,
            succeeded,
        });
        if succeeded {
            Ok(())
        } else {
            if let Some((clock, spent)) = self.failed_restart_takes.lock().unwrap().as_ref() {
                *clock.lock().unwrap() += *spent;
            }
            Err(EnactError::Retryable(format!("{unit} failed to restart")))
        }
    }
}

const APP_QUADLET: &str = "/etc/containers/systemd/app.container";
const WEB_QUADLET: &str = "/etc/containers/systemd/web.container";

fn quadlet(path: &str, image: &str, range: &str) -> Glyph {
    Glyph::Filesystem {
        path: path.to_string(),
        entry: Entry::File {
            contents: Text::composed(vec![
                Chunk::Lit(format!("Image={image}:")),
                Chunk::Resolve(HostValue::ImageTag {
                    image: image.to_string(),
                    range: range.to_string(),
                    source: TagSource::Registry,
                }),
            ]),
            perms: Perms {
                mode: 0o644,
                owner: None,
                group: None,
            },
        },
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

fn leaf(name: &str, poll_secs: Option<u64>, glyphs: Vec<Glyph>) -> Scroll {
    Scroll {
        name: name.to_string(),
        policy: None,
        notifies: vec![],
        poll_secs,
        contents: Contents::Glyphs(glyphs),
    }
}

fn host_scroll(units: Vec<Scroll>) -> Scroll {
    Scroll {
        name: "h1".to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Groups(units),
    }
}

fn host(units: Vec<Scroll>) -> Vec<u8> {
    scroll_format::to_bytes(&Manifest::from_scrolls(vec![host_scroll(units)], "test"))
}

fn app_unit(poll_secs: Option<u64>) -> Scroll {
    leaf(
        "app",
        poll_secs,
        vec![
            quadlet(APP_QUADLET, "reg/app", "^1.4"),
            service("app.service"),
        ],
    )
}

fn web_unit(poll_secs: Option<u64>) -> Scroll {
    leaf(
        "web",
        poll_secs,
        vec![
            quadlet(WEB_QUADLET, "reg/web", "^3"),
            service("web.service"),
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
    Foreman::new("h1".into(), Box::new(MemoryPlanRoom::new()), Box::new(rec))
        .with_retry_config(quiet_retry())
        .with_tag_lister(Box::new(SharedRegistry(registry)))
}

fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[test]
fn a_quiet_poll_opens_no_attempt() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec, registry);
    f.apply_manifest(&host(vec![app_unit(Some(60))])).unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);
    let reconcile_before = f.latest_reconcile_id().unwrap();
    let revisions_before = f.revisions().unwrap().len();

    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert_eq!(polled, None);
    assert_eq!(f.latest_reconcile_id().unwrap(), reconcile_before);
    assert_eq!(f.revisions().unwrap().len(), revisions_before);
}

#[test]
fn a_new_tag_is_deployed_by_the_poll_only_for_due_units() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit(Some(60)), web_unit(Some(3600))]))
        .unwrap();
    let cached_before = f.applied_state().unwrap().unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);

    registry.publish("reg/app", &["v1.4.3"]);
    registry.publish("reg/web", &["v3.2.0"]);
    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert!(polled.is_some());
    assert_eq!(polled, f.latest_reconcile_id().unwrap());
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.3")
    );
    assert_eq!(
        rec.file(WEB_QUADLET).as_deref(),
        Some("Image=reg/web:v3.1.0")
    );
    let cached_after = f.applied_state().unwrap().unwrap();
    assert_eq!(
        cached_after.scroll_content_id,
        cached_before.scroll_content_id
    );
    assert_eq!(cached_after.scroll, cached_before.scroll);
}

#[test]
fn a_stopped_service_is_started_by_the_poll() {
    let fake = Arc::new(FakeReconciler::new());
    let room = Arc::new(MemoryPlanRoom::new());
    let f = Foreman::new("h1".into(), Box::new(room.clone()), Box::new(fake.clone()))
        .with_retry_config(quiet_retry());
    f.apply_manifest(&host(vec![leaf(
        "app",
        Some(60),
        vec![apt("app"), service("app.service")],
    )]))
    .unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);

    fake.stop_unit("app.service");
    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap().unwrap();

    assert!(room.wal_steps().unwrap().iter().any(|step| {
        step.reconcile_id == polled
            && step.glyph_key == "converge:app.service"
            && step.action == WalAction::Converge
            && step.state == WalStepState::Done
    }));
    let mut sink = |_: golemd::progress::EventLevel, _: &str| {};
    assert!(!fake.converge_service("app.service", &mut sink).unwrap());
}

#[test]
fn a_poll_during_a_reconcile_skips_the_tick() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit(Some(60))]);
    f.apply_manifest(&bytes).unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);
    registry.publish("reg/app", &["v1.4.3"]);

    let (in_flight, selected) = f.ingest(&bytes).unwrap();
    let skipped = f.poll_tick(&|| t0 + secs(61)).unwrap();
    assert_eq!(skipped, None);
    assert_eq!(f.latest_reconcile_id().unwrap(), Some(in_flight));
    f.run_reconcile(in_flight, selected).unwrap();
    registry.publish("reg/app", &["v1.4.4"]);

    let polled = f.poll_tick(&|| t0 + secs(62)).unwrap();

    assert!(polled.is_some_and(|id| id > in_flight));
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.4")
    );
}

#[test]
fn a_rolled_back_tag_is_retried_next_interval() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit(Some(60))])).unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);
    let restarts_before_poll = rec.restarts().len();
    let attempt = |quadlet: &str, succeeded: bool| RestartAttempt {
        unit: "app.service".to_string(),
        quadlet: Some(quadlet.to_string()),
        succeeded,
    };

    registry.publish("reg/app", &["v1.4.3"]);
    rec.fail_restart_while_quadlet_holds("v1.4.3");
    let first = f.poll_tick(&|| t0 + secs(61)).unwrap().unwrap();

    let first_report = f
        .progress_projection(first, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();
    assert_eq!(first_report.units[0].outcome, UnitOutcome::RolledBack);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
    assert_eq!(
        rec.restarts()[restarts_before_poll..],
        [
            attempt("Image=reg/app:v1.4.3", false),
            attempt("Image=reg/app:v1.4.2", true),
        ]
    );
    assert_eq!(f.poll_tick(&|| t0 + secs(90)).unwrap(), None);
    assert_eq!(rec.restarts().len(), restarts_before_poll + 2);

    let second = f.poll_tick(&|| t0 + secs(122)).unwrap();

    assert!(second.is_some_and(|id| id > first));
    assert_eq!(
        rec.restarts()[restarts_before_poll + 2..],
        [
            attempt("Image=reg/app:v1.4.3", false),
            attempt("Image=reg/app:v1.4.2", true),
        ]
    );
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

#[test]
fn a_slow_failing_poll_leaves_an_idle_interval_before_the_next() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit(Some(60))])).unwrap();
    let t0 = Instant::now();
    let clock = Arc::new(Mutex::new(t0));
    let now = || *clock.lock().unwrap();
    let set_clock = |at: Instant| *clock.lock().unwrap() = at;
    assert_eq!(f.poll_tick(&now).unwrap(), None);
    registry.publish("reg/app", &["v1.4.3"]);
    rec.fail_restart_while_quadlet_holds("v1.4.3");
    rec.let_failed_restarts_take(clock.clone(), secs(120));

    set_clock(t0 + secs(61));
    assert!(f.poll_tick(&now).unwrap().is_some());
    assert_eq!(now(), t0 + secs(181));

    set_clock(t0 + secs(182));
    assert_eq!(f.poll_tick(&now).unwrap(), None);
    set_clock(t0 + secs(240));
    assert_eq!(f.poll_tick(&now).unwrap(), None);

    set_clock(t0 + secs(241));
    assert!(f.poll_tick(&now).unwrap().is_some());
}

#[test]
fn a_poll_report_names_the_deployed_tag() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec, registry.clone());
    f.apply_manifest(&host(vec![app_unit(Some(60)), web_unit(Some(3600))]))
        .unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);

    registry.publish("reg/app", &["v1.4.3"]);
    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap().unwrap();

    let report = f
        .progress_projection(polled, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();
    assert_eq!(
        report.picks,
        vec![ImagePick {
            unit_path: unit_path("app"),
            image: "reg/app".to_string(),
            range: "^1.4".to_string(),
            tag: "v1.4.3".to_string(),
        }]
    );
    assert_eq!(
        serde_json::to_value(&report).unwrap()["picks"],
        serde_json::json!([{
            "unit_path": ["h1", "app"],
            "image": "reg/app",
            "range": "^1.4",
            "tag": "v1.4.3",
        }])
    );
}

#[test]
fn a_report_without_image_ranges_serializes_no_picks() {
    let f = Foreman::new(
        "h1".into(),
        Box::new(MemoryPlanRoom::new()),
        Box::new(FakeReconciler::new()),
    );

    let report = f
        .apply_manifest(&host(vec![leaf("app", None, vec![apt("app")])]))
        .unwrap();

    assert!(serde_json::to_value(&report)
        .unwrap()
        .get("picks")
        .is_none());
}

#[test]
fn a_unit_without_poll_is_never_polled() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit(None)])).unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);

    registry.publish("reg/app", &["v1.4.3"]);
    let polled = f.poll_tick(&|| t0 + secs(10 * 365 * 24 * 3600)).unwrap();

    assert_eq!(polled, None);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

#[test]
fn a_poll_interval_at_the_largest_authorable_value_never_overflows() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit(Some(i64::MAX as u64))]))
        .unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);

    registry.publish("reg/app", &["v1.4.3"]);
    let polled = f.poll_tick(&|| t0 + secs(10 * 365 * 24 * 3600)).unwrap();

    assert_eq!(polled, None);
}

#[test]
fn requested_units_are_polled_on_the_next_tick_regardless_of_their_interval() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit(Some(60)), web_unit(None)]))
        .unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);
    registry.publish("reg/app", &["v1.4.3"]);
    registry.publish("reg/web", &["v3.2.0"]);

    f.request_units(vec![unit_path("web")]);
    let polled = f.poll_tick(&|| t0 + secs(1)).unwrap();

    assert!(polled.is_some());
    assert_eq!(
        rec.file(WEB_QUADLET).as_deref(),
        Some("Image=reg/web:v3.2.0")
    );
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.2")
    );
}

#[test]
fn a_request_made_while_an_attempt_is_in_flight_is_kept() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![web_unit(None)]);
    f.apply_manifest(&bytes).unwrap();
    registry.publish("reg/web", &["v3.2.0"]);

    let (in_flight, selected) = f.ingest(&bytes).unwrap();
    f.request_units(vec![unit_path("web")]);
    assert_eq!(f.poll_tick(&|| Instant::now()).unwrap(), None);
    f.run_reconcile(in_flight, selected).unwrap();
    registry.publish("reg/web", &["v3.3.0"]);

    let polled = f.poll_tick(&|| Instant::now()).unwrap();

    assert!(polled.is_some_and(|id| id > in_flight));
    assert_eq!(
        rec.file(WEB_QUADLET).as_deref(),
        Some("Image=reg/web:v3.3.0")
    );
}

#[test]
fn a_unit_scoped_reconcile_removes_nothing_and_keeps_the_cached_scroll() {
    let room = Arc::new(MemoryPlanRoom::new());
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = Foreman::new("h1".into(), Box::new(room.clone()), Box::new(rec.clone()))
        .with_retry_config(quiet_retry())
        .with_tag_lister(Box::new(SharedRegistry(registry.clone())));
    let app_with = |extra: Vec<Glyph>| {
        let mut glyphs = vec![quadlet(APP_QUADLET, "reg/app", "^1.4")];
        glyphs.extend(extra);
        leaf("app", None, glyphs)
    };
    f.apply_manifest(&host(vec![app_with(vec![apt("curl")]), web_unit(None)]))
        .unwrap();
    registry.go_dark("reg/app");
    f.apply_manifest(&host(vec![app_with(vec![]), web_unit(None)]))
        .unwrap();
    let cached_before = f.applied_state().unwrap().unwrap();
    registry.unreachable.lock().unwrap().clear();
    registry.publish("reg/app", &["v1.4.3"]);

    f.request_units(vec![unit_path("app")]);
    let polled = f.poll_tick(&|| Instant::now()).unwrap().unwrap();

    let report = f
        .progress_projection(polled, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();
    assert!(report
        .units
        .iter()
        .flat_map(|unit| &unit.glyphs)
        .all(|line| line.action != GlyphAction::Remove));
    assert!(!room
        .wal_steps()
        .unwrap()
        .iter()
        .any(|step| { step.reconcile_id == polled && step.glyph_key == "apt:curl" }));
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.3")
    );
    let cached_after = f.applied_state().unwrap().unwrap();
    assert_eq!(
        cached_after.scroll_content_id,
        cached_before.scroll_content_id
    );
    assert_eq!(cached_after.scroll, cached_before.scroll);
}

#[test]
fn a_panicking_plan_keeps_requested_units_due() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![web_unit(None)])).unwrap();
    registry.publish("reg/web", &["v3.2.0"]);
    f.request_units(vec![unit_path("web")]);
    registry.panic_on_next_listing();

    let panicked = f.poll_tick(&|| Instant::now());
    assert!(matches!(panicked, Err(ForemanError::Internal(_))));
    let polled = f.poll_tick(&|| Instant::now()).unwrap();

    assert!(polled.is_some());
    assert_eq!(
        rec.file(WEB_QUADLET).as_deref(),
        Some("Image=reg/web:v3.2.0")
    );
}

#[test]
fn a_poll_lists_only_the_due_units_images() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit(Some(60)), web_unit(Some(3600))]))
        .unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);
    registry.publish("reg/app", &["v1.4.3"]);
    registry.forget_listings();

    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert!(polled.is_some());
    let listed = registry.listed();
    assert!(!listed.is_empty());
    assert!(listed.iter().all(|image| image == "reg/app"), "{listed:?}");
}

#[test]
fn a_poll_that_finds_work_lists_each_image_once() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    registry.publish("reg/web", &["v3.1.0"]);
    let f = foreman(rec.clone(), registry.clone());
    f.apply_manifest(&host(vec![app_unit(Some(60)), web_unit(Some(60))]))
        .unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);
    registry.publish("reg/app", &["v1.4.3"]);
    registry.forget_listings();

    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert!(polled.is_some());
    let mut listed = registry.listed();
    listed.sort();
    assert_eq!(listed, ["reg/app", "reg/web"]);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.3")
    );
}

#[test]
fn an_apply_after_a_poll_lists_its_images_afresh() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec.clone(), registry.clone());
    let bytes = host(vec![app_unit(Some(60))]);
    f.apply_manifest(&bytes).unwrap();
    let t0 = Instant::now();
    registry.publish("reg/app", &["v1.4.3"]);
    assert!(f.poll_tick(&|| t0).unwrap().is_some());
    registry.publish("reg/app", &["v1.4.4"]);
    registry.forget_listings();

    f.apply_manifest(&bytes).unwrap();

    assert_eq!(registry.listed(), ["reg/app"]);
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.4")
    );
}

#[test]
fn a_held_only_poll_opens_no_attempt() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = foreman(rec, registry.clone());
    f.apply_manifest(&host(vec![app_unit(Some(60))])).unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);
    let reconcile_before = f.latest_reconcile_id().unwrap();

    registry.go_dark("reg/app");
    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert_eq!(polled, None);
    assert_eq!(f.latest_reconcile_id().unwrap(), reconcile_before);
    registry.forget_listings();
    assert_eq!(f.poll_tick(&|| t0 + secs(90)).unwrap(), None);
    assert!(registry.listed().is_empty());
}

#[test]
fn a_held_unit_with_a_stopped_service_still_opens_a_poll_attempt() {
    let fake = Arc::new(FakeReconciler::new());
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let f = Foreman::new(
        "h1".into(),
        Box::new(MemoryPlanRoom::new()),
        Box::new(fake.clone()),
    )
    .with_retry_config(quiet_retry())
    .with_tag_lister(Box::new(SharedRegistry(registry.clone())));
    f.apply_manifest(&host(vec![app_unit(Some(60))])).unwrap();
    let t0 = Instant::now();
    assert_eq!(f.poll_tick(&|| t0).unwrap(), None);

    registry.go_dark("reg/app");
    fake.stop_unit("app.service");
    let polled = f.poll_tick(&|| t0 + secs(61)).unwrap();

    assert!(polled.is_some());
    let mut sink = |_: golemd::progress::EventLevel, _: &str| {};
    assert!(!fake.converge_service("app.service", &mut sink).unwrap());
}

#[test]
fn a_restarted_daemon_polls_a_long_interval_unit_on_its_first_tick() {
    let rec = ContainerHost::new();
    let registry = Registry::new();
    registry.publish("reg/app", &["v1.4.2"]);
    let first_run = foreman(rec.clone(), registry.clone());
    first_run
        .apply_manifest(&host(vec![app_unit(Some(86400))]))
        .unwrap();
    registry.publish("reg/app", &["v1.4.3"]);

    let polled = first_run.poll_tick(&|| Instant::now()).unwrap();

    assert!(polled.is_some());
    assert_eq!(
        rec.file(APP_QUADLET).as_deref(),
        Some("Image=reg/app:v1.4.3")
    );
}
