use std::path::Path;
use std::sync::Arc;

use golem_usersd::testing::{user_declaration, InProcess};
use golemd::foreman::{Foreman, PlanScope};
use golemd::host::SystemCommandRunner;
use golemd::journal::GlyphOp;
use golemd::observe::{Observation, Unknowable};
use golemd::plan_report::{Observed, Unobservable};
use golemd::planroom::MemoryPlanRoom;
use golemd::reconciler::Reconciler;
use golemd::reconcilers::HostReconciler;
use scroll_format::content_id_of_glyph;
use scroll_format::testing::{file, leaf, manifest_bytes};
use usersd_wire::testing::{Canned, Recorded};
use usersd_wire::{CheckVerdict, UsersdClient};

fn declared(dir: &Path, name: &str, contents: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    path.to_str().unwrap().to_string()
}

fn install(path: &str, contents: &str) -> GlyphOp {
    let glyph = file(path, contents);
    GlyphOp::Install {
        cid: content_id_of_glyph(&glyph),
        glyph,
    }
}

fn reconciler(dir: &Path, usersd: Arc<dyn UsersdClient>) -> HostReconciler<SystemCommandRunner> {
    HostReconciler::system().with_usersd(usersd, dir.to_path_buf())
}

#[test]
fn each_usersd_verdict_maps_to_its_observation() {
    let drift = "shell is /bin/sh, declared /bin/zsh";
    let unreadable = Observation::Unknown(Unknowable::Unreadable);
    let cases = [
        (
            Canned::check(&[("user-alice.toml", CheckVerdict::Matches)]),
            Observation::Realized,
            None,
        ),
        (
            Canned::check(&[(
                "user-alice.toml",
                CheckVerdict::Drifted {
                    what: drift.to_string(),
                },
            )]),
            Observation::Divergent,
            Some(drift),
        ),
        (
            Canned::check(&[("user-alice.toml", CheckVerdict::Missing)]),
            Observation::Absent,
            None,
        ),
        (
            Canned::check(&[(
                "user-alice.toml",
                CheckVerdict::Failed {
                    reason: "passwd is locked".to_string(),
                },
            )]),
            unreadable,
            Some("passwd is locked"),
        ),
        (
            Canned::unreachable(),
            unreadable,
            Some("Connection refused"),
        ),
    ];
    for (usersd, observation, detail) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = declared(dir.path(), "user-alice.toml", "alice");
        let op = install(&path, "alice");

        let observations =
            reconciler(dir.path(), Arc::new(usersd)).observe(std::slice::from_ref(&op));

        assert_eq!(observations.get(&op.key()), observation);
        match detail {
            None => assert_eq!(observations.detail(&op.key()), None, "{observation:?}"),
            Some(fragment) => {
                let detail = observations.detail(&op.key()).unwrap();
                assert!(detail.contains(fragment), "{detail}");
            }
        }
    }
}

#[test]
fn a_file_that_differs_wins_over_a_matching_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let path = declared(dir.path(), "user-alice.toml", "stale");
    let usersd = Arc::new(Recorded::new(Canned::check(&[(
        "user-alice.toml",
        CheckVerdict::Matches,
    )])));
    let op = install(&path, "alice");

    let observations = reconciler(dir.path(), usersd.clone()).observe(std::slice::from_ref(&op));

    assert_eq!(observations.get(&op.key()), Observation::Divergent);
    assert_eq!(usersd.checks(), 0);
}

#[test]
fn several_declarations_cost_one_check() {
    let dir = tempfile::tempdir().unwrap();
    let alice = declared(dir.path(), "user-alice.toml", "alice");
    let bob = declared(dir.path(), "user-bob.toml", "bob");
    let usersd = Arc::new(Recorded::new(Canned::check(&[
        ("user-alice.toml", CheckVerdict::Matches),
        ("user-bob.toml", CheckVerdict::Matches),
    ])));

    reconciler(dir.path(), usersd.clone())
        .observe(&[install(&alice, "alice"), install(&bob, "bob")]);

    assert_eq!(usersd.checks(), 1);
}

#[test]
fn a_plan_without_declarations_never_calls_check() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let plain = declared(&elsewhere, "motd", "hi");
    let usersd = Arc::new(Recorded::new(Canned::check(&[])));

    reconciler(dir.path(), usersd.clone()).observe(&[install(&plain, "hi")]);

    assert_eq!(usersd.checks(), 0);
}

#[test]
fn a_plan_over_a_drifted_declaration_carries_the_drift_on_its_op() {
    let usersd = Arc::new(InProcess::new());
    usersd.declare_user("alice", &[]);
    usersd.usersd.sync();
    usersd
        .host
        .drift_user("alice", 2000, 2000, "/home/alice", "/bin/sh");
    let path = usersd.declaration("user-alice.toml");
    let bytes = manifest_bytes(leaf(
        "h1",
        vec![file(&path, user_declaration("alice", &[]))],
    ));
    let foreman = Foreman::new(
        "h1".into(),
        Box::new(MemoryPlanRoom::new()),
        Box::new(reconciler(&usersd.declarations.clone(), usersd)),
    );

    let report = foreman
        .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
        .unwrap();

    let op = &report.ops[0];
    assert_eq!(op.observed, Some(Observed::Divergent));
    let detail = op.detail.as_deref().unwrap();
    assert!(detail.contains("shell"), "{detail}");
    assert_eq!(op.unobservable, None::<Unobservable>);
    assert_eq!(serde_json::to_value(op).unwrap()["detail"], detail);
}
