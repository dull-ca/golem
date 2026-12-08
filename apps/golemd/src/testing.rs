use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use scroll_format::testing::{branch, manifest_bytes, quadlet_path};
use scroll_format::{content_id, ContentId, Entry, Glyph, Perms, Scroll, Text};

use crate::config::{OnExhaustConfig, RetryConfig};
use crate::foreman::{Foreman, ForemanError, HostBusyReason, PlanScope};
use crate::host::CommandSink;
use crate::image_tags::{TagError, TagLister};
use crate::journal::{
    AppliedState, AttemptPhase, GlyphOp, Inverse, Outcome, ReconcileAttempt, Revision, StepFailure,
    WalAction, WalStep, WalStepState,
};
use crate::observe::{Observation, Observations, Unknowable};
use crate::planroom::{MemoryPlanRoom, PlanRoom};
use crate::reconciler::{inverse_of, EnactError, EnactResult, Reconciler};
use crate::report::{
    FailClassReport, FailPhase, GlyphLine, GlyphOutcome, ReconcileReport, UnitOutcome, UnitReport,
};
use crate::secrets::Keyring;

pub use scroll_format::testing::{sealed, FLEET_KEY};

pub fn fleet_keyring() -> Keyring {
    let key_dir = tempfile::tempdir().unwrap();
    let key_file = key_dir.path().join("fleet.key");
    std::fs::write(&key_file, FLEET_KEY).unwrap();
    Keyring::from_key_file(&key_file).unwrap()
}

pub async fn serve(foreman: Arc<Foreman>, required_token: Option<&str>) -> String {
    let app = crate::http::router(crate::http::AppState {
        foreman,
        required_token: required_token.map(|token| Arc::new(token.to_string())),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

pub async fn serve_fresh(host: &str, required_token: Option<&str>) -> String {
    let foreman = Foreman::new(
        host.to_string(),
        Box::new(MemoryPlanRoom::new()),
        Box::new(crate::fake_reconciler::FakeReconciler::new()),
    );
    serve(Arc::new(foreman), required_token).await
}

pub fn foreman_over<R: Reconciler + 'static>(room: Arc<MemoryPlanRoom>, reconciler: R) -> Foreman {
    Foreman::new("h1".into(), Box::new(room), Box::new(reconciler))
        .with_retry_config(rollback_on_exhaust(2))
}

pub fn one_attempt_foreman_over<R: Reconciler + 'static>(
    room: Arc<MemoryPlanRoom>,
    reconciler: R,
) -> Foreman {
    foreman_over(room, reconciler).with_retry_config(rollback_on_exhaust(1))
}

pub fn rollback_on_exhaust(max_attempts: u32) -> RetryConfig {
    RetryConfig {
        max_attempts,
        base_delay_ms: 0,
        on_exhaust: OnExhaustConfig::Rollback,
        ..Default::default()
    }
}

pub fn keep_on_exhaust(max_attempts: u32) -> RetryConfig {
    RetryConfig {
        max_attempts,
        base_delay_ms: 0,
        on_exhaust: OnExhaustConfig::Keep,
        ..Default::default()
    }
}

pub fn foreman_with_registry<R: Reconciler + 'static>(
    reconciler: R,
    registry: impl TagLister + 'static,
) -> Foreman {
    foreman_with_registry_over(Arc::new(MemoryPlanRoom::new()), reconciler, registry)
}

pub fn foreman_with_registry_over<R: Reconciler + 'static>(
    room: Arc<MemoryPlanRoom>,
    reconciler: R,
    registry: impl TagLister + 'static,
) -> Foreman {
    foreman_over(room, reconciler).with_tag_lister(Box::new(registry))
}

pub fn h1_manifest(units: Vec<Scroll>) -> Vec<u8> {
    manifest_bytes(branch("h1", units))
}

pub fn install_op(glyph: &Glyph) -> GlyphOp {
    GlyphOp::Install {
        cid: crate::reconcile::glyph_content_id(glyph),
        glyph: glyph.clone(),
    }
}

pub fn remove_op(glyph: &Glyph) -> GlyphOp {
    GlyphOp::Remove {
        cid: crate::reconcile::glyph_content_id(glyph),
        glyph: glyph.clone(),
    }
}

pub fn unit_path(name: &str) -> Vec<String> {
    vec!["h1".to_string(), name.to_string()]
}

pub fn lines<'a, 'k>(
    report: &'a ReconcileReport,
    glyph_key: &'k str,
) -> impl Iterator<Item = &'a GlyphLine> + use<'a, 'k> {
    report
        .units
        .iter()
        .flat_map(|u| u.glyphs.iter())
        .filter(move |g| g.glyph_key == glyph_key)
}

pub fn line<'a>(report: &'a ReconcileReport, glyph_key: &str) -> &'a GlyphLine {
    lines(report, glyph_key)
        .next()
        .unwrap_or_else(|| panic!("no report line for {glyph_key}"))
}

pub fn unit_report<'a>(report: &'a ReconcileReport, name: &str) -> &'a UnitReport {
    report
        .units
        .iter()
        .find(|unit| unit.unit_path == unit_path(name))
        .unwrap_or_else(|| panic!("no report for unit {name}"))
}

pub fn rebuilt_latest_report(room: Arc<MemoryPlanRoom>) -> ReconcileReport {
    let restarted = one_attempt_foreman_over(room, MemoryHost::new());
    let reconcile_id = restarted.latest_reconcile_id().unwrap().unwrap();
    restarted
        .progress_projection(reconcile_id, 0)
        .unwrap()
        .unwrap()
        .report
        .expect("a settled attempt carries a report")
}

#[derive(Debug, PartialEq)]
pub struct FailedUnitView {
    pub unit_path: Vec<String>,
    pub outcome: UnitOutcome,
    pub undone_glyphs: Vec<UndoneGlyphView>,
    pub failures: Vec<FailureView>,
}

#[derive(Debug, PartialEq)]
pub struct UndoneGlyphView {
    pub glyph_key: String,
    pub outcome: GlyphOutcome,
    pub attempts: u32,
    pub message: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct FailureView {
    pub glyph_key: String,
    pub phase: FailPhase,
    pub class: FailClassReport,
    pub attempts: u32,
    pub message: String,
    pub rolled_back: bool,
    pub details: Option<String>,
}

pub fn failed_units(report: &ReconcileReport) -> Vec<FailedUnitView> {
    report
        .units
        .iter()
        .filter(|unit| unit.outcome != UnitOutcome::Settled)
        .map(|unit| {
            let mut undone_glyphs: Vec<_> = unit
                .glyphs
                .iter()
                .filter(|line| {
                    matches!(
                        line.outcome,
                        GlyphOutcome::Failed | GlyphOutcome::RolledBack
                    )
                })
                .map(|line| UndoneGlyphView {
                    glyph_key: line.glyph_key.clone(),
                    outcome: line.outcome,
                    attempts: line.attempts,
                    message: line.message.clone(),
                })
                .collect();
            undone_glyphs.sort_by(|a, b| a.glyph_key.cmp(&b.glyph_key));
            let mut failures: Vec<_> = unit
                .failures
                .iter()
                .map(|failure| FailureView {
                    glyph_key: failure.glyph_key.clone(),
                    phase: failure.phase,
                    class: failure.class,
                    attempts: failure.attempts,
                    message: failure.message.clone(),
                    rolled_back: failure.rolled_back,
                    details: failure.details.clone(),
                })
                .collect();
            failures.sort_by(|a, b| a.glyph_key.cmp(&b.glyph_key));
            FailedUnitView {
                unit_path: unit.unit_path.clone(),
                outcome: unit.outcome,
                undone_glyphs,
                failures,
            }
        })
        .collect()
}

#[derive(Default)]
struct RegistryState {
    tags: Mutex<BTreeMap<String, Vec<String>>>,
    unreachable: Mutex<BTreeSet<String>>,
    listed: Mutex<Vec<String>>,
    panics_on_next_listing: AtomicBool,
    write_lock_probe: OnceLock<(Weak<Foreman>, Vec<u8>)>,
    probing_the_write_lock: AtomicBool,
    listed_under_the_write_lock: AtomicUsize,
}

#[derive(Clone, Default)]
pub struct FakeRegistry(Arc<RegistryState>);

impl FakeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn publish(&self, image: &str, tags: &[&str]) {
        self.0
            .tags
            .lock()
            .unwrap()
            .entry(image.to_string())
            .or_default()
            .extend(tags.iter().map(|tag| tag.to_string()));
    }

    pub fn retire(&self, image: &str, tag: &str) {
        if let Some(tags) = self.0.tags.lock().unwrap().get_mut(image) {
            tags.retain(|listed| listed != tag);
        }
    }

    pub fn go_dark(&self, image: &str) {
        self.0.unreachable.lock().unwrap().insert(image.to_string());
    }

    pub fn come_back(&self, image: &str) {
        self.0.unreachable.lock().unwrap().remove(image);
    }

    pub fn listed(&self) -> Vec<String> {
        self.0.listed.lock().unwrap().clone()
    }

    pub fn forget_listings(&self) {
        self.0.listed.lock().unwrap().clear();
    }

    pub fn panic_on_next_listing(&self) {
        self.0.panics_on_next_listing.store(true, Ordering::SeqCst);
    }

    pub fn probe_the_write_lock_of(&self, foreman: &Arc<Foreman>, manifest: Vec<u8>) {
        if self
            .0
            .write_lock_probe
            .set((Arc::downgrade(foreman), manifest))
            .is_err()
        {
            panic!("the registry already probes a foreman's write lock");
        }
    }

    pub fn listings_under_the_write_lock(&self) -> usize {
        self.0.listed_under_the_write_lock.load(Ordering::SeqCst)
    }

    fn write_lock_held(&self) -> bool {
        let Some((foreman, manifest)) = self.0.write_lock_probe.get() else {
            return false;
        };
        let Some(foreman) = foreman.upgrade() else {
            return false;
        };
        self.0.probing_the_write_lock.store(true, Ordering::SeqCst);
        let held = matches!(
            foreman.plan_manifest_scoped(manifest, PlanScope::JournalAndHost),
            Err(ForemanError::HostBusy(HostBusyReason::LockHeld))
        );
        self.0.probing_the_write_lock.store(false, Ordering::SeqCst);
        held
    }
}

impl TagLister for FakeRegistry {
    fn list_tags(&self, image: &str) -> Result<Vec<String>, TagError> {
        if self.0.panics_on_next_listing.swap(false, Ordering::SeqCst) {
            panic!("registry client panicked listing {image}");
        }
        if self.0.probing_the_write_lock.load(Ordering::SeqCst) {
            return Err(TagError::NoRegistry {
                image: image.to_string(),
                reason: "probing the write lock".to_string(),
            });
        }
        self.0.listed.lock().unwrap().push(image.to_string());
        if self.write_lock_held() {
            self.0
                .listed_under_the_write_lock
                .fetch_add(1, Ordering::SeqCst);
        }
        if self.0.unreachable.lock().unwrap().contains(image) {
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

pub struct CrashedAttempt<'r> {
    room: &'r MemoryPlanRoom,
    pub reconcile_id: u64,
}

pub fn crashed_attempt<'r>(room: &'r MemoryPlanRoom, host: &Scroll) -> CrashedAttempt<'r> {
    let reconcile_id = room
        .open_attempt(Some(content_id(host)))
        .unwrap()
        .reconcile_id;
    room.set_attempt_phase(reconcile_id, AttemptPhase::Enacting)
        .unwrap();
    CrashedAttempt { room, reconcile_id }
}

impl CrashedAttempt<'_> {
    pub fn applied(
        &self,
        step_ord: u64,
        op: &GlyphOp,
        inverse: &Inverse,
        unit_path: &[&str],
    ) -> &Self {
        for (state, changed) in [
            (WalStepState::Intended, None),
            (WalStepState::Done, Some(true)),
        ] {
            self.append(
                step_ord,
                &op.key(),
                WalAction::Apply,
                state,
                op,
                Some(inverse),
                changed,
                unit_path,
            );
        }
        self
    }

    pub fn intended(
        &self,
        step_ord: u64,
        glyph_key: &str,
        action: WalAction,
        op: &GlyphOp,
        inverse: Option<&Inverse>,
        unit_path: &[&str],
    ) -> &Self {
        self.append(
            step_ord,
            glyph_key,
            action,
            WalStepState::Intended,
            op,
            inverse,
            None,
            unit_path,
        );
        self
    }

    #[allow(clippy::too_many_arguments)]
    fn append(
        &self,
        step_ord: u64,
        glyph_key: &str,
        action: WalAction,
        state: WalStepState,
        op: &GlyphOp,
        inverse: Option<&Inverse>,
        changed: Option<bool>,
        unit_path: &[&str],
    ) {
        let unit_path: Vec<String> = unit_path
            .iter()
            .map(|segment| segment.to_string())
            .collect();
        self.room
            .append_wal_step(
                self.reconcile_id,
                step_ord,
                glyph_key,
                action,
                state,
                op,
                inverse,
                changed,
                &unit_path,
            )
            .unwrap();
    }
}

#[derive(Default)]
pub struct MemoryFiles(Mutex<BTreeMap<String, String>>);

impl MemoryFiles {
    pub fn read(&self, path: &str) -> Option<String> {
        self.0.lock().unwrap().get(path).cloned()
    }

    pub fn any_holds(&self, needle: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .values()
            .any(|contents| contents.contains(needle))
    }

    pub fn snapshot(&self) -> BTreeMap<String, String> {
        self.0.lock().unwrap().clone()
    }

    pub fn write(
        &self,
        path: &str,
        contents: &Text,
        perms: &Perms,
    ) -> EnactResult<(Inverse, bool)> {
        let written = contents
            .plain()
            .ok_or_else(|| EnactError::Fatal(format!("unresolved contents for {path}")))?
            .to_string();
        let prior = self
            .0
            .lock()
            .unwrap()
            .insert(path.to_string(), written.clone());
        let inverse = match prior {
            Some(prior) if prior == written => return Ok((Inverse::Nothing, false)),
            Some(prior) => Inverse::RestoreFile {
                path: path.to_string(),
                contents: prior.into(),
                perms: perms.clone(),
            },
            None => Inverse::DeleteFile {
                path: path.to_string(),
            },
        };
        Ok((inverse, true))
    }

    pub fn reverse(&self, inverse: &Inverse) {
        match inverse {
            Inverse::RestoreFile { path, contents, .. } => {
                self.0
                    .lock()
                    .unwrap()
                    .insert(path.clone(), contents.to_string());
            }
            Inverse::DeleteFile { path } => {
                self.0.lock().unwrap().remove(path);
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restart {
    pub unit: String,
    pub quadlet: Option<String>,
    pub succeeded: bool,
}

impl Restart {
    pub fn of(unit: &str, quadlet: &str, succeeded: bool) -> Self {
        Self {
            unit: unit.to_string(),
            quadlet: Some(quadlet.to_string()),
            succeeded,
        }
    }
}

struct RecordedRestart {
    unit: String,
    files: BTreeMap<String, String>,
    succeeded: bool,
}

struct HeldPackage {
    entered: Sender<()>,
    release: Receiver<()>,
}

/// A host model that applies files and services, remembers what is present so a
/// re-apply reads back its real inverse, records every restart, and captures the
/// inverse each `reverse` receives. A service key can be scripted to fail every
/// apply so a `keep` unit is left with a failed service while its config file
/// applied.
#[derive(Default)]
pub struct MemoryHost {
    files: MemoryFiles,
    services: Mutex<BTreeMap<String, ContentId>>,
    restarts: Mutex<Vec<RecordedRestart>>,
    held_package: Mutex<Option<HeldPackage>>,
    reversed: Mutex<Vec<(String, Inverse)>>,
    failing_applies: Mutex<Vec<String>>,
    failing_reverses: Mutex<Vec<String>>,
    failing_restarts: Mutex<BTreeMap<String, String>>,
    crashing_restarts: Mutex<BTreeMap<String, String>>,
    failing_starts: Mutex<BTreeMap<String, String>>,
    stopped: Mutex<BTreeSet<String>>,
    failed_restarts_take: Mutex<Option<(Arc<Mutex<Instant>>, Duration)>>,
}

impl MemoryHost {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn file(&self, path: &str) -> Option<String> {
        self.files.read(path)
    }

    pub fn restarts(&self) -> Vec<String> {
        self.restarts
            .lock()
            .unwrap()
            .iter()
            .map(|restart| restart.unit.clone())
            .collect()
    }

    pub fn file_at_each_restart(&self, path: &str) -> Vec<Option<String>> {
        self.restarts
            .lock()
            .unwrap()
            .iter()
            .map(|restart| restart.files.get(path).cloned())
            .collect()
    }

    pub fn restart_attempts(&self) -> Vec<Restart> {
        self.restarts
            .lock()
            .unwrap()
            .iter()
            .map(|restart| Restart {
                unit: restart.unit.clone(),
                quadlet: restart
                    .unit
                    .strip_suffix(".service")
                    .and_then(|name| restart.files.get(&quadlet_path(name)).cloned()),
                succeeded: restart.succeeded,
            })
            .collect()
    }

    pub fn hold_the_next_package(&self) -> (Receiver<()>, Sender<()>) {
        let (entered, entered_rx) = channel();
        let (release_tx, release) = channel();
        *self.held_package.lock().unwrap() = Some(HeldPackage { entered, release });
        (entered_rx, release_tx)
    }

    pub fn reversed_keys(&self) -> Vec<String> {
        self.reversed
            .lock()
            .unwrap()
            .iter()
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub fn reversed_inverse_of(&self, glyph_key: &str) -> Option<Inverse> {
        self.reversed
            .lock()
            .unwrap()
            .iter()
            .find(|(key, _)| key == glyph_key)
            .map(|(_, inverse)| inverse.clone())
    }

    pub fn fail_every_apply_of(&self, glyph_key: &str) {
        self.failing_applies
            .lock()
            .unwrap()
            .push(glyph_key.to_string());
    }

    pub fn fail_every_reverse_of(&self, glyph_key: &str) {
        self.failing_reverses
            .lock()
            .unwrap()
            .push(glyph_key.to_string());
    }

    pub fn fail_restart_of(&self, unit: &str, while_a_file_holds: &str) {
        self.failing_restarts
            .lock()
            .unwrap()
            .insert(unit.to_string(), while_a_file_holds.to_string());
    }

    pub fn crash_restart_of(&self, unit: &str, while_a_file_holds: &str) {
        self.crashing_restarts
            .lock()
            .unwrap()
            .insert(unit.to_string(), while_a_file_holds.to_string());
    }

    pub fn stop_crashing(&self) {
        self.crashing_restarts.lock().unwrap().clear();
    }

    pub fn fail_start_of(&self, unit: &str, while_a_file_holds: &str) {
        self.failing_starts
            .lock()
            .unwrap()
            .insert(unit.to_string(), while_a_file_holds.to_string());
    }

    pub fn let_failed_restarts_take(&self, clock: Arc<Mutex<Instant>>, spent: Duration) {
        *self.failed_restarts_take.lock().unwrap() = Some((clock, spent));
    }

    pub fn stop_unit(&self, unit: &str) {
        self.stopped.lock().unwrap().insert(unit.to_string());
    }

    pub fn is_running(&self, unit: &str) -> bool {
        !self.stopped.lock().unwrap().contains(unit)
    }

    fn scripted_to_fail(&self, failing: &Mutex<BTreeMap<String, String>>, unit: &str) -> bool {
        failing
            .lock()
            .unwrap()
            .get(unit)
            .is_some_and(|needle| self.files.any_holds(needle))
    }

    fn enable(&self, glyph: &Glyph, cid: ContentId) -> (Inverse, bool) {
        let enabled_before = self.services.lock().unwrap().insert(glyph.key(), cid);
        if enabled_before == Some(cid) {
            (Inverse::Nothing, false)
        } else {
            (inverse_of(glyph), true)
        }
    }
}

impl Reconciler for MemoryHost {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        let key = glyph.key();
        if self.failing_applies.lock().unwrap().contains(&key) {
            return Err(EnactError::Retryable(format!("scripted fail for {key}")));
        }
        let (inverse, changed) = match glyph {
            Glyph::Filesystem {
                path,
                entry: Entry::File { contents, perms },
            } => self.files.write(path, contents, perms)?,
            Glyph::SystemdService { .. } => self.enable(glyph, cid),
            Glyph::LineInFile { line, .. } if line.plain().is_none() => {
                return Err(EnactError::Fatal("unresolved line".to_string()))
            }
            Glyph::AptPackage { .. } => {
                let held = self.held_package.lock().unwrap().take();
                if let Some(held) = held {
                    held.entered.send(()).unwrap();
                    held.release.recv().unwrap();
                }
                (inverse_of(glyph), true)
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
        let key = outcome.op.key();
        if self.failing_reverses.lock().unwrap().contains(&key) {
            return Err(EnactError::Fatal(format!(
                "scripted reverse fail for {key}"
            )));
        }
        self.reversed
            .lock()
            .unwrap()
            .push((key.clone(), outcome.inverse.clone()));
        self.services.lock().unwrap().remove(&key);
        self.files.reverse(&outcome.inverse);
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
                        Some(wanted) if self.files.read(path).as_deref() == Some(wanted) => {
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
        if self.scripted_to_fail(&self.crashing_restarts, unit) {
            panic!("golemd died restarting {unit}");
        }
        let fails = self.scripted_to_fail(&self.failing_restarts, unit);
        self.restarts.lock().unwrap().push(RecordedRestart {
            unit: unit.to_string(),
            files: self.files.snapshot(),
            succeeded: !fails,
        });
        if fails {
            if let Some((clock, spent)) = self.failed_restarts_take.lock().unwrap().as_ref() {
                *clock.lock().unwrap() += *spent;
            }
            return Err(EnactError::Retryable(format!(
                "{unit} failed to restart: image not found"
            )));
        }
        Ok(())
    }

    fn converge_service(&self, unit: &str, _sink: &mut CommandSink<'_>) -> EnactResult<bool> {
        if self.scripted_to_fail(&self.failing_starts, unit) {
            return Err(EnactError::Retryable(format!("{unit} failed to start")));
        }
        Ok(self.stopped.lock().unwrap().remove(unit))
    }
}

#[derive(Clone)]
pub struct Tripwire(Arc<AtomicBool>);

impl Tripwire {
    pub fn armed() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }

    pub fn disarmed() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn arm(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn trip(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }
}

type RoomHook = Box<dyn Fn(&MemoryPlanRoom) + Send + Sync>;
type WalAppendHook = Box<dyn Fn(&WalStep) + Send + Sync>;

pub struct HookedPlanRoom {
    inner: MemoryPlanRoom,
    before_latest_revision_id: Option<RoomHook>,
    before_latest_attempt: Option<RoomHook>,
    before_wal_steps: Option<RoomHook>,
    after_wal_append: Option<WalAppendHook>,
}

impl HookedPlanRoom {
    pub fn new() -> Self {
        Self {
            inner: MemoryPlanRoom::new(),
            before_latest_revision_id: None,
            before_latest_attempt: None,
            before_wal_steps: None,
            after_wal_append: None,
        }
    }

    pub fn before_latest_revision_id(
        mut self,
        hook: impl Fn(&MemoryPlanRoom) + Send + Sync + 'static,
    ) -> Self {
        self.before_latest_revision_id = Some(Box::new(hook));
        self
    }

    pub fn before_latest_attempt(
        mut self,
        hook: impl Fn(&MemoryPlanRoom) + Send + Sync + 'static,
    ) -> Self {
        self.before_latest_attempt = Some(Box::new(hook));
        self
    }

    pub fn before_wal_steps(
        mut self,
        hook: impl Fn(&MemoryPlanRoom) + Send + Sync + 'static,
    ) -> Self {
        self.before_wal_steps = Some(Box::new(hook));
        self
    }

    pub fn after_wal_append(mut self, hook: impl Fn(&WalStep) + Send + Sync + 'static) -> Self {
        self.after_wal_append = Some(Box::new(hook));
        self
    }

    fn run(&self, hook: &Option<RoomHook>) {
        if let Some(hook) = hook {
            hook(&self.inner);
        }
    }
}

impl Default for HookedPlanRoom {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanRoom for HookedPlanRoom {
    fn applied_state(&self) -> anyhow::Result<Option<AppliedState>> {
        self.inner.applied_state()
    }
    fn put_applied_state(&self, state: &AppliedState) -> anyhow::Result<()> {
        self.inner.put_applied_state(state)
    }
    fn revisions(&self) -> anyhow::Result<Vec<Revision>> {
        self.inner.revisions()
    }
    fn revision(&self, id: u64) -> anyhow::Result<Option<Revision>> {
        self.inner.revision(id)
    }
    fn latest_revision_id(&self) -> anyhow::Result<Option<u64>> {
        self.run(&self.before_latest_revision_id);
        self.inner.latest_revision_id()
    }
    fn open_attempt(
        &self,
        scroll_content_id: Option<ContentId>,
    ) -> anyhow::Result<ReconcileAttempt> {
        self.inner.open_attempt(scroll_content_id)
    }
    fn set_attempt_phase(&self, reconcile_id: u64, phase: AttemptPhase) -> anyhow::Result<()> {
        self.inner.set_attempt_phase(reconcile_id, phase)
    }
    fn latest_attempt(&self) -> anyhow::Result<Option<ReconcileAttempt>> {
        self.run(&self.before_latest_attempt);
        self.inner.latest_attempt()
    }
    fn attempts(&self) -> anyhow::Result<Vec<ReconcileAttempt>> {
        self.inner.attempts()
    }
    fn append_wal_step_with_failure(
        &self,
        reconcile_id: u64,
        step_ord: u64,
        glyph_key: &str,
        action: WalAction,
        state: WalStepState,
        op: &GlyphOp,
        inverse: Option<&Inverse>,
        changed: Option<bool>,
        unit_path: &[String],
        failure: Option<&StepFailure>,
    ) -> anyhow::Result<WalStep> {
        let step = self.inner.append_wal_step_with_failure(
            reconcile_id,
            step_ord,
            glyph_key,
            action,
            state,
            op,
            inverse,
            changed,
            unit_path,
            failure,
        )?;
        if let Some(hook) = &self.after_wal_append {
            hook(&step);
        }
        Ok(step)
    }
    fn wal_steps(&self) -> anyhow::Result<Vec<WalStep>> {
        self.run(&self.before_wal_steps);
        self.inner.wal_steps()
    }
    fn wal_steps_for(&self, reconcile_id: u64) -> anyhow::Result<Vec<WalStep>> {
        self.inner.wal_steps_for(reconcile_id)
    }
    fn record_push(
        &self,
        hook: &str,
        version: &str,
        at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        self.inner.record_push(hook, version, at)
    }
    fn recorded_push(&self, hook: &str) -> anyhow::Result<Option<crate::planroom::RecordedPush>> {
        self.inner.recorded_push(hook)
    }
    fn mark_push_deployed(
        &self,
        hook: &str,
        image: &str,
        version: &str,
        tag: &str,
    ) -> anyhow::Result<()> {
        self.inner.mark_push_deployed(hook, image, version, tag)
    }
}
