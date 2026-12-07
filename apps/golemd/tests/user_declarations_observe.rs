use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use golemd::fake_reconciler::FakeReconciler;
use golemd::foreman::{Foreman, PlanScope};
use golemd::journal::GlyphOp;
use golemd::observe::{Observation, Unknowable};
use golemd::plan_report::{Observed, Unobservable};
use golemd::planroom::MemoryPlanRoom;
use golemd::reconciler::Reconciler;
use golemd::reconcilers::HostReconciler;
use scroll_format::{
    content_id_of_glyph, to_bytes, Contents, Entry, Glyph, Manifest, Perms, Scroll, Text,
};
use usersd_wire::{CheckAnswer, CheckVerdict, ClientError, Request, Response, UsersdClient};

struct Checking {
    answer: Result<Response, ClientError>,
    requests: Mutex<Vec<Request>>,
}

impl Checking {
    fn verdicts(verdicts: &[(&str, CheckVerdict)]) -> Arc<Self> {
        let verdicts: BTreeMap<String, CheckVerdict> = verdicts
            .iter()
            .map(|(name, verdict)| (name.to_string(), verdict.clone()))
            .collect();
        Arc::new(Self {
            answer: Ok(Response::Check(CheckAnswer { verdicts })),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn unreachable() -> Arc<Self> {
        Arc::new(Self {
            answer: Err(ClientError("connection refused".to_string())),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn checks(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| **request == Request::Check)
            .count()
    }
}

impl UsersdClient for Checking {
    fn call(&self, request: &Request) -> Result<Response, ClientError> {
        self.requests.lock().unwrap().push(request.clone());
        self.answer.clone()
    }
}

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "golemd_declaration_observe_{tag}_{}_{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Dir(path)
    }

    fn declaration(&self, name: &str, contents: &str) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, contents).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .unwrap();
        path.to_str().unwrap().to_string()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn declaration_glyph(path: &str, contents: &str) -> Glyph {
    Glyph::Filesystem {
        path: path.to_string(),
        entry: Entry::File {
            contents: Text::Plain(contents.to_string()),
            perms: Perms {
                mode: 0o644,
                owner: None,
                group: None,
            },
        },
    }
}

fn install(glyph: Glyph) -> GlyphOp {
    GlyphOp::Install {
        cid: content_id_of_glyph(&glyph),
        glyph,
    }
}

fn reconciler(
    dir: &Dir,
    usersd: Arc<Checking>,
) -> HostReconciler<golemd::host::SystemCommandRunner> {
    HostReconciler::system().with_usersd(usersd, dir.0.clone())
}

#[test]
fn a_matching_file_and_a_matching_verdict_observe_as_realized() {
    let dir = Dir::new("matches");
    let path = dir.declaration("user-alice.toml", "alice");
    let usersd = Checking::verdicts(&[("user-alice.toml", CheckVerdict::Matches)]);
    let op = install(declaration_glyph(&path, "alice"));
    let observations = reconciler(&dir, usersd).observe(std::slice::from_ref(&op));
    assert_eq!(observations.get(&op.key()), Observation::Realized);
    assert_eq!(observations.detail(&op.key()), None);
}

#[test]
fn a_drifted_verdict_observes_as_divergent_and_carries_what_drifted() {
    let dir = Dir::new("drifted");
    let path = dir.declaration("user-alice.toml", "alice");
    let usersd = Checking::verdicts(&[(
        "user-alice.toml",
        CheckVerdict::Drifted {
            what: "shell is /bin/sh, declared /bin/zsh".to_string(),
        },
    )]);
    let op = install(declaration_glyph(&path, "alice"));
    let observations = reconciler(&dir, usersd).observe(std::slice::from_ref(&op));
    assert_eq!(observations.get(&op.key()), Observation::Divergent);
    assert_eq!(
        observations.detail(&op.key()),
        Some("shell is /bin/sh, declared /bin/zsh")
    );
}

#[test]
fn a_missing_verdict_observes_as_absent() {
    let dir = Dir::new("missing");
    let path = dir.declaration("user-alice.toml", "alice");
    let usersd = Checking::verdicts(&[("user-alice.toml", CheckVerdict::Missing)]);
    let op = install(declaration_glyph(&path, "alice"));
    let observations = reconciler(&dir, usersd).observe(std::slice::from_ref(&op));
    assert_eq!(observations.get(&op.key()), Observation::Absent);
}

#[test]
fn a_failed_verdict_observes_as_unknown_with_the_reason() {
    let dir = Dir::new("failed");
    let path = dir.declaration("user-alice.toml", "alice");
    let usersd = Checking::verdicts(&[(
        "user-alice.toml",
        CheckVerdict::Failed {
            reason: "passwd is locked".to_string(),
        },
    )]);
    let op = install(declaration_glyph(&path, "alice"));
    let observations = reconciler(&dir, usersd).observe(std::slice::from_ref(&op));
    assert_eq!(
        observations.get(&op.key()),
        Observation::Unknown(Unknowable::Unreadable)
    );
    assert!(observations
        .detail(&op.key())
        .unwrap()
        .contains("passwd is locked"));
}

#[test]
fn an_unreachable_usersd_observes_as_unknown_with_the_reason() {
    let dir = Dir::new("down");
    let path = dir.declaration("user-alice.toml", "alice");
    let op = install(declaration_glyph(&path, "alice"));
    let observations = reconciler(&dir, Checking::unreachable()).observe(std::slice::from_ref(&op));
    assert_eq!(
        observations.get(&op.key()),
        Observation::Unknown(Unknowable::Unreadable)
    );
    assert!(observations
        .detail(&op.key())
        .unwrap()
        .contains("connection refused"));
}

#[test]
fn a_file_that_differs_wins_over_a_matching_verdict() {
    let dir = Dir::new("file_differs");
    let path = dir.declaration("user-alice.toml", "stale");
    let usersd = Checking::verdicts(&[("user-alice.toml", CheckVerdict::Matches)]);
    let op = install(declaration_glyph(&path, "alice"));
    let observations = reconciler(&dir, usersd.clone()).observe(std::slice::from_ref(&op));
    assert_eq!(observations.get(&op.key()), Observation::Divergent);
    assert_eq!(usersd.checks(), 0);
}

#[test]
fn several_declarations_cost_one_check() {
    let dir = Dir::new("once");
    let alice = dir.declaration("user-alice.toml", "alice");
    let bob = dir.declaration("user-bob.toml", "bob");
    let usersd = Checking::verdicts(&[
        ("user-alice.toml", CheckVerdict::Matches),
        ("user-bob.toml", CheckVerdict::Matches),
    ]);
    let ops = [
        install(declaration_glyph(&alice, "alice")),
        install(declaration_glyph(&bob, "bob")),
    ];
    reconciler(&dir, usersd.clone()).observe(&ops);
    assert_eq!(usersd.checks(), 1);
}

#[test]
fn a_plan_without_declarations_never_calls_check() {
    let dir = Dir::new("none");
    let usersd = Checking::verdicts(&[]);
    let elsewhere = dir.0.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let plain = elsewhere.join("motd");
    std::fs::write(&plain, "hi").unwrap();
    std::fs::set_permissions(&plain, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    let op = install(declaration_glyph(plain.to_str().unwrap(), "hi"));
    reconciler(&dir, usersd.clone()).observe(&[op]);
    assert_eq!(usersd.checks(), 0);
}

#[test]
fn a_fake_reconciler_observes_a_declaration_as_a_plain_file() {
    let glyph = declaration_glyph("/etc/golem/users.d/user-alice.toml", "alice");
    let op = install(glyph);
    let fake = FakeReconciler::new();
    assert_eq!(
        fake.observe(std::slice::from_ref(&op)).get(&op.key()),
        Observation::Absent
    );
}

#[test]
fn a_plan_over_a_drifted_declaration_carries_the_drift_on_its_op() {
    let dir = Dir::new("plan");
    let path = dir.declaration("user-alice.toml", "alice");
    let usersd = Checking::verdicts(&[(
        "user-alice.toml",
        CheckVerdict::Drifted {
            what: "group wheel missing".to_string(),
        },
    )]);
    let host = Scroll {
        name: "h1".into(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Glyphs(vec![declaration_glyph(&path, "alice")]),
    };
    let bytes = to_bytes(&Manifest::from_scrolls(vec![host], "test"));
    let foreman = Foreman::new(
        "h1".into(),
        Box::new(MemoryPlanRoom::new()),
        Box::new(reconciler(&dir, usersd)),
    );
    let report = foreman
        .plan_manifest_scoped(&bytes, PlanScope::JournalAndHost)
        .unwrap();
    let op = &report.ops[0];
    assert_eq!(op.observed, Some(Observed::Divergent));
    assert_eq!(op.detail.as_deref(), Some("group wheel missing"));
    assert_eq!(op.unobservable, None::<Unobservable>);
    let json = serde_json::to_value(op).unwrap();
    assert_eq!(json["detail"], "group wheel missing");
}
