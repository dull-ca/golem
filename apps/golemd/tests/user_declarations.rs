use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use golem_usersd::testing::{user_declaration, InProcess, Recorded};
use golem_usersd::{AccountCommand, AccountHost};
use golemd::config::{OnExhaustConfig, RetryConfig};
use golemd::foreman::Foreman;
use golemd::journal::{
    AttemptPhase, GlyphOp, Inverse, Outcome, StepFailureClass, WalAction, WalStepState,
};
use golemd::planroom::{MemoryPlanRoom, PlanRoom};
use golemd::reconciler::{EnactResult, PrepareOutcome, Reconciler};
use golemd::reconcilers::HostReconciler;
use golemd::report::{ReconcileReport, UnitOutcome, UnitReport};
use golemd::testing::keep_on_exhaust;
use scroll_format::testing::{branch, directory, file, leaf, manifest_bytes};
use scroll_format::{ContentId, Glyph, Scroll, Text};
use usersd_wire::{SocketClient, UsersdClient};

const WWW_DATA_IS_NOT_OURS: &str =
    "user www-data already exists and golem-usersd did not create it";

fn host(units: Vec<Scroll>) -> Vec<u8> {
    manifest_bytes(branch("h1", units))
}

fn alice() -> String {
    user_declaration("alice", &[])
}

fn daemon(
    room: Arc<MemoryPlanRoom>,
    usersd: Arc<dyn UsersdClient>,
    declarations: &Path,
) -> Foreman {
    Foreman::new(
        "h1".into(),
        Box::new(room),
        Box::new(HostReconciler::system().with_usersd(usersd, declarations.to_path_buf())),
    )
    .with_retry_config(RetryConfig {
        max_attempts: 1,
        base_delay_ms: 0,
        on_exhaust: OnExhaustConfig::Rollback,
        ..Default::default()
    })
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
    let inner = InProcess::new();
    let alice_path = inner.declaration("user-alice.toml");
    let site = inner.elsewhere("site.conf");
    let usersd = Arc::new(Recorded::new(inner).watching(&[&alice_path, &site]));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        &usersd.declarations,
    );

    let report = f
        .apply_manifest(&host(vec![
            leaf("site", vec![file(&site, "site")]),
            leaf("accounts", vec![file(&alice_path, alice())]),
        ]))
        .unwrap();

    assert_eq!(usersd.syncs(), 1);
    assert!(usersd.seen_at_sync(0, &alice_path));
    assert!(!usersd.seen_at_sync(0, &site));
    assert_eq!(unit_report(&report, "site").outcome, UnitOutcome::Settled);
    assert_eq!(
        unit_report(&report, "accounts").outcome,
        UnitOutcome::Settled
    );
    assert!(usersd.host.user("alice").is_some());
    assert!(Path::new(&site).exists());
}

#[test]
fn a_failed_declaration_fails_only_its_unit_with_the_usersd_reason() {
    let usersd = Arc::new(Recorded::new(InProcess::new()));
    usersd.host.add_user("www-data", 33, 33);
    let www = usersd.declaration("user-www-data.toml");
    let bob = usersd.declaration("user-bob.toml");
    let room = Arc::new(MemoryPlanRoom::new());

    let report = daemon(room.clone(), usersd.clone(), &usersd.declarations)
        .apply_manifest(&host(vec![
            leaf("web", vec![file(&www, user_declaration("www-data", &[]))]),
            leaf("bob", vec![file(&bob, user_declaration("bob", &[]))]),
        ]))
        .unwrap();

    let web = unit_report(&report, "web");
    assert_eq!(web.outcome, UnitOutcome::RolledBack);
    assert_eq!(web.failures.len(), 1);
    let message = &web.failures[0].message;
    assert!(message.contains("golem-usersd"), "{message}");
    assert!(message.contains(WWW_DATA_IS_NOT_OURS), "{message}");
    assert_eq!(unit_report(&report, "bob").outcome, UnitOutcome::Settled);
    assert!(!Path::new(&www).exists());
    assert!(usersd.host.user("bob").is_some());
    let failed = room
        .wal_steps()
        .unwrap()
        .into_iter()
        .find(|step| step.glyph_key == format!("file:{www}") && step.state == WalStepState::Failed)
        .unwrap();
    let failure = failed.failure.unwrap();
    assert_eq!(failure.class, StepFailureClass::Fatal);
    assert_eq!(&failure.reason, message);
}

#[test]
fn usersd_down_fails_only_units_that_own_declarations() {
    let root = tempfile::tempdir().unwrap();
    let declarations = root.path().join("users.d");
    let alice_path = declarations.join("user-alice.toml");
    let alice_path = alice_path.to_str().unwrap();
    let site = root.path().join("site.conf");
    let socket = root.path().join("usersd.sock");
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        Arc::new(SocketClient::new(&socket)),
        &declarations,
    );

    let report = f
        .apply_manifest(&host(vec![
            leaf("accounts", vec![file(alice_path, alice())]),
            leaf("site", vec![file(site.to_str().unwrap(), "site")]),
        ]))
        .unwrap();

    let accounts = unit_report(&report, "accounts");
    assert_eq!(accounts.outcome, UnitOutcome::RolledBack);
    assert_eq!(accounts.failures.len(), 1);
    let message = &accounts.failures[0].message;
    assert!(message.contains("golem-usersd"), "{message}");
    assert!(message.contains(socket.to_str().unwrap()), "{message}");
    assert!(!Path::new(alice_path).exists());
    assert_eq!(unit_report(&report, "site").outcome, UnitOutcome::Settled);
    assert!(site.exists());
}

#[test]
fn a_rolled_back_declaration_is_reversed_and_synced_again() {
    let inner = InProcess::new();
    let alice_path = inner.declaration("user-alice.toml");
    let blocked = inner.elsewhere("blocked");
    std::fs::write(&blocked, "not a directory").unwrap();
    let usersd = Arc::new(Recorded::new(inner).watching(&[&alice_path]));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        &usersd.declarations,
    );

    let report = f
        .apply_manifest(&host(vec![leaf(
            "accounts",
            vec![file(&alice_path, alice()), directory(&blocked)],
        )]))
        .unwrap();

    assert_eq!(
        unit_report(&report, "accounts").outcome,
        UnitOutcome::RolledBack
    );
    assert!(!Path::new(&alice_path).exists());
    assert_eq!(usersd.syncs(), 2);
    assert!(usersd.seen_at_sync(0, &alice_path));
    assert!(!usersd.seen_at_sync(1, &alice_path));
    assert!(usersd.host.user("alice").is_none());
}

#[test]
fn removing_a_declaration_syncs_after_the_remove_phase() {
    let inner = InProcess::new();
    let alice_path = inner.declaration("user-alice.toml");
    let site = inner.elsewhere("site.conf");
    let usersd = Arc::new(Recorded::new(inner).watching(&[&alice_path]));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        &usersd.declarations,
    );
    f.apply_manifest(&host(vec![
        leaf("accounts", vec![file(&alice_path, alice())]),
        leaf("site", vec![file(&site, "site")]),
    ]))
    .unwrap();
    assert_eq!(usersd.syncs(), 1);

    let report = f
        .apply_manifest(&host(vec![leaf("site", vec![file(&site, "site")])]))
        .unwrap();

    assert!(report
        .units
        .iter()
        .all(|unit| unit.outcome == UnitOutcome::Settled));
    assert!(!Path::new(&alice_path).exists());
    assert_eq!(usersd.syncs(), 2);
    assert!(!usersd.seen_at_sync(1, &alice_path));
    assert!(usersd.host.user("alice").is_none());
}

#[test]
fn a_rewritten_declaration_journals_its_real_inverse() {
    let usersd = Arc::new(Recorded::new(InProcess::new()));
    usersd.host.add_group("ops", 4000);
    let alice_path = usersd.declaration("user-alice.toml");
    let room = Arc::new(MemoryPlanRoom::new());
    let f = daemon(room.clone(), usersd.clone(), &usersd.declarations);
    let first = alice();
    let second = user_declaration("alice", &["ops"]);
    f.apply_manifest(&host(vec![leaf(
        "accounts",
        vec![file(&alice_path, first.as_str())],
    )]))
    .unwrap();

    let report = f
        .apply_manifest(&host(vec![leaf(
            "accounts",
            vec![file(&alice_path, second.as_str())],
        )]))
        .unwrap();

    assert_eq!(
        unit_report(&report, "accounts").outcome,
        UnitOutcome::Settled
    );
    assert_eq!(std::fs::read_to_string(&alice_path).unwrap(), second);
    assert_eq!(usersd.syncs(), 2);
    let reconcile_id = f.latest_reconcile_id().unwrap().unwrap();
    let done = room
        .wal_steps()
        .unwrap()
        .into_iter()
        .find(|step| {
            step.reconcile_id == reconcile_id
                && step.glyph_key == format!("file:{alice_path}")
                && step.action == WalAction::Apply
                && step.state == WalStepState::Done
        })
        .unwrap();
    assert_eq!(done.changed, Some(true));
    match done.inverse.unwrap() {
        Inverse::RestoreFile { path, contents, .. } => {
            assert_eq!(path, alice_path);
            assert_eq!(contents, Text::Plain(first));
        }
        other => panic!("expected the prior contents restored, got {other:?}"),
    }
}

#[test]
fn a_failed_declaration_under_keep_is_taken_back_and_retried_by_the_next_reconcile() {
    let inner = InProcess::new();
    inner.host.add_user("www-data", 33, 33);
    let www = inner.declaration("user-www-data.toml");
    let site = inner.elsewhere("site.conf");
    let usersd = Arc::new(Recorded::new(inner).watching(&[&www]));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        &usersd.declarations,
    )
    .with_retry_config(keep_on_exhaust(1));
    let bytes = host(vec![leaf(
        "web",
        vec![
            file(&www, user_declaration("www-data", &[])),
            file(&site, "site"),
        ],
    )]);

    let first = f.apply_manifest(&bytes).unwrap();

    assert_eq!(unit_report(&first, "web").outcome, UnitOutcome::Partial);
    assert!(Path::new(&site).exists());
    assert!(!Path::new(&www).exists());
    assert_eq!(usersd.syncs(), 2);
    assert!(!usersd.seen_at_sync(1, &www));
    assert!(f
        .applied_state()
        .unwrap()
        .unwrap()
        .outcomes
        .iter()
        .all(|outcome| outcome.op.key() != format!("file:{www}")));

    usersd
        .host
        .run(&AccountCommand::DeleteUser {
            name: "www-data".to_string(),
        })
        .unwrap();
    let second = f.apply_manifest(&bytes).unwrap();

    assert_eq!(unit_report(&second, "web").outcome, UnitOutcome::Settled);
    assert!(Path::new(&www).exists());
    assert!(usersd.seen_at_sync(2, &www));
}

#[test]
fn a_short_lived_pre_pass_write_failure_is_not_blamed_on_usersd() {
    let inner = InProcess::new();
    let alice_path = inner.declaration("user-alice.toml");
    let bob = inner.declaration("user-bob.toml");
    std::fs::create_dir(&alice_path).unwrap();
    let obstacle = alice_path.clone();
    let usersd = Arc::new(Recorded::new(inner).before_each_sync(move || {
        let _ = std::fs::remove_dir(&obstacle);
    }));
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        &usersd.declarations,
    );

    let report = f
        .apply_manifest(&host(vec![
            leaf("accounts", vec![file(&alice_path, alice())]),
            leaf("bob", vec![file(&bob, user_declaration("bob", &[]))]),
        ]))
        .unwrap();

    assert_eq!(usersd.syncs(), 1);
    assert_eq!(unit_report(&report, "bob").outcome, UnitOutcome::Settled);
    let accounts = unit_report(&report, "accounts");
    assert_eq!(
        accounts.outcome,
        UnitOutcome::Settled,
        "{:?}",
        accounts.failures
    );
    assert_eq!(std::fs::read_to_string(&alice_path).unwrap(), alice());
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
    let inner = InProcess::new();
    inner.host.add_user("www-data", 33, 33);
    let www = inner.declaration("user-www-data.toml");
    let usersd = Arc::new(Recorded::new(inner).watching(&[&www]));
    let room = Arc::new(MemoryPlanRoom::new());
    let crashing = Crashing {
        inner: HostReconciler::system().with_usersd(usersd.clone(), usersd.declarations.clone()),
        key: format!("file:{www}"),
        after_taking_back,
        armed: AtomicBool::new(true),
    };
    let crashed = Foreman::new("h1".into(), Box::new(room.clone()), Box::new(crashing))
        .with_retry_config(keep_on_exhaust(1));
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
        crashed.apply_manifest(&host(vec![leaf(
            "web",
            vec![file(&www, user_declaration("www-data", &[]))],
        )]))
    }));
    assert!(outcome.is_err(), "the reconcile crashed");
    drop(crashed);
    assert_eq!(Path::new(&www).exists(), !after_taking_back);

    let recovered = daemon(room.clone(), usersd.clone(), &usersd.declarations);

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
    let last = usersd.syncs() - 1;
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
    let usersd = Arc::new(Recorded::new(InProcess::new()));
    let alice_path = usersd.declaration("user-alice.toml");
    let site = usersd.elsewhere("site.conf");
    let room = Arc::new(MemoryPlanRoom::new());
    let f = daemon(room.clone(), usersd.clone(), &usersd.declarations);
    let bytes = host(vec![
        leaf("accounts", vec![file(&alice_path, alice())]),
        leaf("site", vec![file(&site, "site")]),
    ]);
    f.apply_manifest(&bytes).unwrap();
    let alice_uid = usersd.host.user("alice").unwrap().uid;
    usersd
        .host
        .run(&AccountCommand::DeleteUser {
            name: "alice".to_string(),
        })
        .unwrap();
    usersd.host.add_user("squatter", alice_uid, 100);

    let report = f.apply_manifest(&bytes).unwrap();

    assert_eq!(usersd.syncs(), 2);
    let accounts = unit_report(&report, "accounts");
    assert_ne!(accounts.outcome, UnitOutcome::Settled);
    assert_eq!(accounts.failures.len(), 1);
    let message = &accounts.failures[0].message;
    assert!(message.contains("golem-usersd"), "{message}");
    assert!(
        message.contains(&format!("UID {alice_uid} is not unique")),
        "{message}"
    );
    assert_eq!(unit_report(&report, "site").outcome, UnitOutcome::Settled);
    assert_eq!(std::fs::read_to_string(&alice_path).unwrap(), alice());
    let reconcile_id = f.latest_reconcile_id().unwrap().unwrap();
    let failed = room
        .wal_steps()
        .unwrap()
        .into_iter()
        .find(|step| {
            step.reconcile_id == reconcile_id
                && step.glyph_key == format!("file:{alice_path}")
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
        .any(|outcome| outcome.op.key() == format!("file:{alice_path}")));
}

#[test]
fn an_apply_with_no_declarations_sends_no_sync() {
    let usersd = Arc::new(Recorded::new(InProcess::new()));
    let site = usersd.elsewhere("site.conf");
    let f = daemon(
        Arc::new(MemoryPlanRoom::new()),
        usersd.clone(),
        &usersd.declarations,
    );
    let bytes = host(vec![leaf("site", vec![file(&site, "site")])]);

    f.apply_manifest(&bytes).unwrap();
    f.apply_manifest(&bytes).unwrap();

    assert!(usersd.requests().is_empty());
}
