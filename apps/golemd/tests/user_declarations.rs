use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use golemd::config::{OnExhaustConfig, RetryConfig};
use golemd::foreman::Foreman;
use golemd::journal::{
    AttemptPhase, GlyphOp, Inverse, Outcome, StepFailureClass, WalAction, WalStepState,
};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::reconciler::{EnactResult, PrepareOutcome, Reconciler};
use golemd::reconcilers::HostReconciler;
use golemd::report::{ReconcileReport, UnitOutcome, UnitReport};
use scroll_format::{to_bytes, ContentId, Contents, Entry, Glyph, Manifest, Perms, Scroll, Text};
use usersd_wire::{
    ClientError, DeclarationResult, Request, Response, SocketClient, SyncAnswer, UsersdClient,
};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "golemd_user_declarations_{tag}_{}_{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("users.d")).unwrap();
        Fixture { root }
    }

    fn declaration_dir(&self) -> PathBuf {
        self.root.join("users.d")
    }

    fn declaration(&self, name: &str) -> String {
        self.declaration_dir()
            .join(name)
            .to_str()
            .unwrap()
            .to_string()
    }

    fn path(&self, rel: &str) -> String {
        self.root.join(rel).to_str().unwrap().to_string()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct SyncSeen {
    present: BTreeMap<String, bool>,
}

struct Usersd {
    dir: PathBuf,
    watched: Vec<String>,
    failing: Mutex<BTreeMap<String, String>>,
    cleared_at_sync: Option<PathBuf>,
    syncs: Mutex<Vec<SyncSeen>>,
    requests: Mutex<Vec<Request>>,
}

impl Usersd {
    fn new(dir: PathBuf, watched: &[&str]) -> Self {
        Self {
            dir,
            watched: watched.iter().map(|path| path.to_string()).collect(),
            failing: Mutex::new(BTreeMap::new()),
            cleared_at_sync: None,
            syncs: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn failing(self, file_name: &str, reason: &str) -> Self {
        self.failing
            .lock()
            .unwrap()
            .insert(file_name.to_string(), reason.to_string());
        self
    }

    fn clearing_at_sync(mut self, obstacle: &str) -> Self {
        self.cleared_at_sync = Some(PathBuf::from(obstacle));
        self
    }

    fn start_failing(&self, file_name: &str, reason: &str) {
        self.failing
            .lock()
            .unwrap()
            .insert(file_name.to_string(), reason.to_string());
    }

    fn stop_failing(&self) {
        self.failing.lock().unwrap().clear();
    }

    fn sync_count(&self) -> usize {
        self.syncs.lock().unwrap().len()
    }

    fn seen_at_sync(&self, sync: usize, path: &str) -> bool {
        self.syncs.lock().unwrap()[sync].present[path]
    }
}

impl UsersdClient for Usersd {
    fn call(&self, request: &Request) -> Result<Response, ClientError> {
        self.requests.lock().unwrap().push(request.clone());
        if *request != Request::Sync {
            return Ok(Response::Error {
                reason: "only syncs are served here".to_string(),
            });
        }
        let present = self
            .watched
            .iter()
            .map(|path| (path.clone(), Path::new(path).exists()))
            .collect();
        self.syncs.lock().unwrap().push(SyncSeen { present });
        if let Some(obstacle) = &self.cleared_at_sync {
            let _ = std::fs::remove_dir(obstacle);
        }
        let failing = self.failing.lock().unwrap();
        let mut results = BTreeMap::new();
        for entry in std::fs::read_dir(&self.dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            let result = match failing.get(&name) {
                Some(reason) => DeclarationResult::Failed {
                    reason: reason.clone(),
                },
                None => DeclarationResult::Applied,
            };
            results.insert(name, result);
        }
        results.insert("user-gone.toml".to_string(), DeclarationResult::Applied);
        Ok(Response::Sync(SyncAnswer { results }))
    }
}

fn perms() -> Perms {
    Perms {
        mode: 0o644,
        owner: None,
        group: None,
    }
}

fn file(path: &str, contents: &str) -> Glyph {
    Glyph::Filesystem {
        path: path.to_string(),
        entry: Entry::File {
            contents: Text::Plain(contents.to_string()),
            perms: perms(),
        },
    }
}

fn directory(path: &str) -> Glyph {
    Glyph::Filesystem {
        path: path.to_string(),
        entry: Entry::Directory { perms: perms() },
    }
}

fn leaf(name: &str, glyphs: Vec<Glyph>) -> Scroll {
    Scroll {
        name: name.to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Glyphs(glyphs),
    }
}

fn host(units: Vec<Scroll>) -> Vec<u8> {
    let scroll = Scroll {
        name: "h1".to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Groups(units),
    };
    to_bytes(&Manifest::from_scrolls(vec![scroll], "test"))
}

fn rollback_retry() -> RetryConfig {
    RetryConfig {
        max_attempts: 1,
        base_delay_ms: 0,
        on_exhaust: OnExhaustConfig::Rollback,
        ..Default::default()
    }
}

fn keep_retry() -> RetryConfig {
    RetryConfig {
        on_exhaust: OnExhaustConfig::Keep,
        ..rollback_retry()
    }
}

fn daemon(
    room: Arc<MemoryPlanRoom>,
    usersd: Arc<dyn UsersdClient>,
    declaration_dir: PathBuf,
) -> Foreman {
    Foreman::new(
        "h1".into(),
        Box::new(room),
        Box::new(HostReconciler::system().with_usersd(usersd, declaration_dir)),
    )
    .with_retry_config(rollback_retry())
}

fn unit_report<'a>(report: &'a ReconcileReport, name: &str) -> &'a UnitReport {
    report
        .units
        .iter()
        .find(|unit| unit.unit_path == vec!["h1".to_string(), name.to_string()])
        .unwrap()
}

#[test]
fn declarations_are_written_and_synced_before_any_unit_runs() {
    let fixture = Fixture::new("before");
    let alice = fixture.declaration("user-alice.toml");
    let site = fixture.path("site.conf");
    let usersd = Arc::new(Usersd::new(fixture.declaration_dir(), &[&alice, &site]));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        fixture.declaration_dir(),
    );

    let report = f
        .apply_manifest(&host(vec![
            leaf("site", vec![file(&site, "site")]),
            leaf("accounts", vec![file(&alice, "name = \"alice\"\n")]),
        ]))
        .unwrap();

    assert_eq!(usersd.sync_count(), 1);
    assert!(usersd.seen_at_sync(0, &alice));
    assert!(!usersd.seen_at_sync(0, &site));
    assert_eq!(unit_report(&report, "site").outcome, UnitOutcome::Settled);
    assert_eq!(
        unit_report(&report, "accounts").outcome,
        UnitOutcome::Settled
    );
    assert_eq!(
        std::fs::read_to_string(&alice).unwrap(),
        "name = \"alice\"\n"
    );
    assert!(Path::new(&site).exists());
}

#[test]
fn a_failed_declaration_fails_only_its_unit_with_the_usersd_reason() {
    let fixture = Fixture::new("failed");
    let www = fixture.declaration("user-www-data.toml");
    let bob = fixture.declaration("user-bob.toml");
    let usersd = Arc::new(
        Usersd::new(fixture.declaration_dir(), &[&www, &bob]).failing(
            "user-www-data.toml",
            "www-data exists and usersd did not create it",
        ),
    );
    let room = Arc::new(MemoryPlanRoom::new());
    let bytes = host(vec![
        leaf("web", vec![file(&www, "name = \"www-data\"\n")]),
        leaf("bob", vec![file(&bob, "name = \"bob\"\n")]),
    ]);
    let live = daemon(room.clone(), usersd.clone(), fixture.declaration_dir())
        .apply_manifest(&bytes)
        .unwrap();

    let web = unit_report(&live, "web");
    assert_eq!(web.outcome, UnitOutcome::RolledBack);
    assert_eq!(web.failures.len(), 1);
    let message = &web.failures[0].message;
    assert!(message.contains("golem-usersd"), "{message}");
    assert!(
        message.contains("www-data exists and usersd did not create it"),
        "{message}"
    );
    assert_eq!(unit_report(&live, "bob").outcome, UnitOutcome::Settled);
    assert!(!Path::new(&www).exists());
    assert!(Path::new(&bob).exists());

    let failed = room
        .wal_steps()
        .unwrap()
        .into_iter()
        .find(|step| step.glyph_key == format!("file:{www}") && step.state == WalStepState::Failed)
        .unwrap();
    let failure = failed.failure.unwrap();
    assert_eq!(failure.class, StepFailureClass::Fatal);
    assert_eq!(&failure.reason, message);

    let restarted = daemon(room, usersd, fixture.declaration_dir());
    let reconcile_id = restarted.latest_reconcile_id().unwrap().unwrap();
    let rebuilt = restarted
        .progress_projection(reconcile_id, 0)
        .unwrap()
        .unwrap()
        .report
        .unwrap();
    let failures = |report: &ReconcileReport| {
        unit_report(report, "web")
            .failures
            .iter()
            .map(|failure| {
                let stored = serde_json::to_value(failure).unwrap();
                (
                    stored["message"].clone(),
                    stored["class"].clone(),
                    stored["attempts"].clone(),
                    stored["phase"].clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(failures(&rebuilt), failures(&live));
}

#[test]
fn usersd_down_fails_only_units_that_own_declarations() {
    let fixture = Fixture::new("down");
    let alice = fixture.declaration("user-alice.toml");
    let site = fixture.path("site.conf");
    let socket = fixture.path("usersd.sock");
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        Arc::new(SocketClient::new(&socket)),
        fixture.declaration_dir(),
    );

    let report = f
        .apply_manifest(&host(vec![
            leaf("accounts", vec![file(&alice, "name = \"alice\"\n")]),
            leaf("site", vec![file(&site, "site")]),
        ]))
        .unwrap();

    let accounts = unit_report(&report, "accounts");
    assert_eq!(accounts.outcome, UnitOutcome::RolledBack);
    assert_eq!(accounts.failures.len(), 1);
    let message = &accounts.failures[0].message;
    assert!(message.contains("golem-usersd"), "{message}");
    assert!(message.contains(&socket), "{message}");
    assert!(!Path::new(&alice).exists());
    assert_eq!(unit_report(&report, "site").outcome, UnitOutcome::Settled);
    assert!(Path::new(&site).exists());
}

#[test]
fn a_rolled_back_declaration_is_reversed_and_synced_again() {
    let fixture = Fixture::new("rollback");
    let alice = fixture.declaration("user-alice.toml");
    let blocked = fixture.path("blocked");
    std::fs::write(&blocked, "not a directory").unwrap();
    let usersd = Arc::new(Usersd::new(fixture.declaration_dir(), &[&alice]));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        fixture.declaration_dir(),
    );

    let report = f
        .apply_manifest(&host(vec![leaf(
            "accounts",
            vec![file(&alice, "name = \"alice\"\n"), directory(&blocked)],
        )]))
        .unwrap();

    assert_eq!(
        unit_report(&report, "accounts").outcome,
        UnitOutcome::RolledBack
    );
    assert!(!Path::new(&alice).exists());
    assert_eq!(usersd.sync_count(), 2);
    assert!(usersd.seen_at_sync(0, &alice));
    assert!(!usersd.seen_at_sync(1, &alice));
}

#[test]
fn removing_a_declaration_syncs_after_the_remove_phase() {
    let fixture = Fixture::new("remove");
    let alice = fixture.declaration("user-alice.toml");
    let site = fixture.path("site.conf");
    let usersd = Arc::new(Usersd::new(fixture.declaration_dir(), &[&alice, &site]));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        fixture.declaration_dir(),
    );
    f.apply_manifest(&host(vec![
        leaf("accounts", vec![file(&alice, "name = \"alice\"\n")]),
        leaf("site", vec![file(&site, "site")]),
    ]))
    .unwrap();
    assert_eq!(usersd.sync_count(), 1);

    let report = f
        .apply_manifest(&host(vec![leaf("site", vec![file(&site, "site")])]))
        .unwrap();

    assert!(report
        .units
        .iter()
        .all(|unit| unit.outcome == UnitOutcome::Settled));
    assert!(!Path::new(&alice).exists());
    assert_eq!(usersd.sync_count(), 2);
    assert!(!usersd.seen_at_sync(1, &alice));
}

#[test]
fn a_rewritten_declaration_journals_its_real_inverse() {
    let fixture = Fixture::new("rewrite");
    let alice = fixture.declaration("user-alice.toml");
    let usersd = Arc::new(Usersd::new(fixture.declaration_dir(), &[&alice]));
    let room = Arc::new(MemoryPlanRoom::new());
    let f = daemon(room.clone(), usersd.clone(), fixture.declaration_dir());
    let first = "name = \"alice\"\n";
    let second = "name = \"alice\"\ngroups = [\"ops\"]\n";
    f.apply_manifest(&host(vec![leaf("accounts", vec![file(&alice, first)])]))
        .unwrap();

    let report = f
        .apply_manifest(&host(vec![leaf("accounts", vec![file(&alice, second)])]))
        .unwrap();

    assert_eq!(
        unit_report(&report, "accounts").outcome,
        UnitOutcome::Settled
    );
    assert_eq!(std::fs::read_to_string(&alice).unwrap(), second);
    assert_eq!(usersd.sync_count(), 2);
    let reconcile_id = f.latest_reconcile_id().unwrap().unwrap();
    let done = room
        .wal_steps()
        .unwrap()
        .into_iter()
        .find(|step| {
            step.reconcile_id == reconcile_id
                && step.glyph_key == format!("file:{alice}")
                && step.action == WalAction::Apply
                && step.state == WalStepState::Done
        })
        .unwrap();
    assert_eq!(done.changed, Some(true));
    match done.inverse.unwrap() {
        Inverse::RestoreFile { path, contents, .. } => {
            assert_eq!(path, alice);
            assert_eq!(contents, Text::Plain(first.to_string()));
        }
        other => panic!("expected the prior contents restored, got {other:?}"),
    }
}

#[test]
fn a_failed_declaration_under_keep_is_taken_back_and_retried_by_the_next_reconcile() {
    let fixture = Fixture::new("keep");
    let www = fixture.declaration("user-www-data.toml");
    let site = fixture.path("site.conf");
    let usersd = Arc::new(Usersd::new(fixture.declaration_dir(), &[&www]).failing(
        "user-www-data.toml",
        "www-data exists and usersd did not create it",
    ));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        fixture.declaration_dir(),
    )
    .with_retry_config(keep_retry());
    let bytes = host(vec![leaf(
        "web",
        vec![file(&www, "name = \"www-data\"\n"), file(&site, "site")],
    )]);

    let first = f.apply_manifest(&bytes).unwrap();

    assert_eq!(unit_report(&first, "web").outcome, UnitOutcome::Partial);
    assert!(Path::new(&site).exists());
    assert!(!Path::new(&www).exists());
    assert_eq!(usersd.sync_count(), 2);
    assert!(!usersd.seen_at_sync(1, &www));
    assert!(f
        .applied_state()
        .unwrap()
        .unwrap()
        .outcomes
        .iter()
        .all(|outcome| outcome.op.key() != format!("file:{www}")));

    usersd.stop_failing();
    let second = f.apply_manifest(&bytes).unwrap();

    assert_eq!(unit_report(&second, "web").outcome, UnitOutcome::Settled);
    assert!(Path::new(&www).exists());
    assert!(usersd.seen_at_sync(2, &www));
}

#[test]
fn a_short_lived_pre_pass_write_failure_is_not_blamed_on_usersd() {
    let fixture = Fixture::new("short_lived");
    let alice = fixture.declaration("user-alice.toml");
    let bob = fixture.declaration("user-bob.toml");
    std::fs::create_dir(&alice).unwrap();
    let usersd =
        Arc::new(Usersd::new(fixture.declaration_dir(), &[&alice]).clearing_at_sync(&alice));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        fixture.declaration_dir(),
    );

    let report = f
        .apply_manifest(&host(vec![
            leaf("accounts", vec![file(&alice, "name = \"alice\"\n")]),
            leaf("bob", vec![file(&bob, "name = \"bob\"\n")]),
        ]))
        .unwrap();

    assert_eq!(usersd.sync_count(), 1);
    assert_eq!(unit_report(&report, "bob").outcome, UnitOutcome::Settled);
    let accounts = unit_report(&report, "accounts");
    assert_eq!(
        accounts.outcome,
        UnitOutcome::Settled,
        "{:?}",
        accounts.failures
    );
    assert_eq!(
        std::fs::read_to_string(&alice).unwrap(),
        "name = \"alice\"\n"
    );
}

struct Crashing {
    inner: HostReconciler<golemd::host::SystemCommandRunner>,
    key: String,
    after_taking_back: bool,
    armed: AtomicBool,
}

impl Crashing {
    fn crash_if_armed(&self, outcome: &Outcome) {
        if outcome.op.key() == self.key && self.armed.swap(false, Ordering::SeqCst) {
            panic!("simulated crash while taking back {}", self.key);
        }
    }
}

impl Reconciler for Crashing {
    fn apply(&self, glyph: &Glyph, cid: ContentId) -> EnactResult<Outcome> {
        self.inner.apply(glyph, cid)
    }
    fn reverse(&self, outcome: &Outcome) -> EnactResult<()> {
        if !self.after_taking_back {
            self.crash_if_armed(outcome);
        }
        let reversed = self.inner.reverse(outcome);
        self.crash_if_armed(outcome);
        reversed
    }
    fn prepare(&self, ops: &[GlyphOp]) -> EnactResult<PrepareOutcome> {
        self.inner.prepare(ops)
    }
    fn resync_user_declarations(&self, changed: &[Glyph]) {
        self.inner.resync_user_declarations(changed)
    }
}

fn crash_while_taking_back_a_failed_declaration(after_taking_back: bool) {
    let fixture = Fixture::new(if after_taking_back {
        "crash_after"
    } else {
        "crash_before"
    });
    let www = fixture.declaration("user-www-data.toml");
    let usersd = Arc::new(Usersd::new(fixture.declaration_dir(), &[&www]).failing(
        "user-www-data.toml",
        "www-data exists and usersd did not create it",
    ));
    let room = Arc::new(MemoryPlanRoom::new());
    let crashing = Crashing {
        inner: HostReconciler::system().with_usersd(usersd.clone(), fixture.declaration_dir()),
        key: format!("file:{www}"),
        after_taking_back,
        armed: AtomicBool::new(true),
    };
    let crashed = Foreman::new("h1".into(), Box::new(room.clone()), Box::new(crashing))
        .with_retry_config(keep_retry());
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
        crashed.apply_manifest(&host(vec![leaf(
            "web",
            vec![file(&www, "name = \"www-data\"\n")],
        )]))
    }));
    assert!(outcome.is_err(), "the reconcile crashed");
    drop(crashed);
    assert_eq!(Path::new(&www).exists(), !after_taking_back);

    let recovered = daemon(room.clone(), usersd.clone(), fixture.declaration_dir());

    assert!(!Path::new(&www).exists());
    let attempt = room.latest_attempt().unwrap().unwrap();
    assert_eq!(attempt.phase, AttemptPhase::RolledBack);
    let applied = recovered
        .applied_state()
        .unwrap()
        .map(|state| state.outcomes)
        .unwrap_or_default();
    assert!(applied
        .iter()
        .all(|outcome| outcome.op.key() != format!("file:{www}")));
    let last = usersd.sync_count() - 1;
    assert!(!usersd.seen_at_sync(last, &www));
}

#[test]
fn a_crash_before_a_failed_declaration_is_taken_back_recovers_with_the_file_reversed() {
    crash_while_taking_back_a_failed_declaration(false);
}

#[test]
fn a_crash_after_a_failed_declaration_is_taken_back_recovers_with_the_file_reversed() {
    crash_while_taking_back_a_failed_declaration(true);
}

#[test]
fn an_unchanged_declaration_whose_sync_fails_fails_its_unit_and_keeps_its_file() {
    let fixture = Fixture::new("noop_failed");
    let alice = fixture.declaration("user-alice.toml");
    let site = fixture.path("site.conf");
    let usersd = Arc::new(Usersd::new(fixture.declaration_dir(), &[&alice]));
    let room = Arc::new(MemoryPlanRoom::new());
    let f = daemon(room.clone(), usersd.clone(), fixture.declaration_dir());
    let contents = "name = \"alice\"\n";
    let bytes = host(vec![
        leaf("accounts", vec![file(&alice, contents)]),
        leaf("site", vec![file(&site, "site")]),
    ]);
    f.apply_manifest(&bytes).unwrap();
    usersd.start_failing("user-alice.toml", "useradd: UID 2000 is not unique");

    let report = f.apply_manifest(&bytes).unwrap();

    assert_eq!(usersd.sync_count(), 2);
    let accounts = unit_report(&report, "accounts");
    assert_ne!(accounts.outcome, UnitOutcome::Settled);
    assert_eq!(accounts.failures.len(), 1);
    let message = &accounts.failures[0].message;
    assert!(message.contains("golem-usersd"), "{message}");
    assert!(
        message.contains("useradd: UID 2000 is not unique"),
        "{message}"
    );
    assert_eq!(unit_report(&report, "site").outcome, UnitOutcome::Settled);
    assert_eq!(std::fs::read_to_string(&alice).unwrap(), contents);
    let reconcile_id = f.latest_reconcile_id().unwrap().unwrap();
    let failed = room
        .wal_steps()
        .unwrap()
        .into_iter()
        .find(|step| {
            step.reconcile_id == reconcile_id
                && step.glyph_key == format!("file:{alice}")
                && step.state == WalStepState::Failed
        })
        .unwrap();
    assert_eq!(&failed.failure.unwrap().reason, message);
    assert!(f
        .applied_state()
        .unwrap()
        .unwrap()
        .outcomes
        .iter()
        .any(|outcome| outcome.op.key() == format!("file:{alice}")));
}

#[test]
fn an_apply_with_no_declarations_sends_no_sync() {
    let fixture = Fixture::new("no_declarations");
    let site = fixture.path("site.conf");
    let usersd = Arc::new(Usersd::new(fixture.declaration_dir(), &[]));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        fixture.declaration_dir(),
    );
    let bytes = host(vec![leaf("site", vec![file(&site, "site")])]);

    f.apply_manifest(&bytes).unwrap();
    f.apply_manifest(&bytes).unwrap();

    assert!(usersd.requests.lock().unwrap().is_empty());
}
