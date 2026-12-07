use std::os::unix::fs::MetadataExt;
use std::sync::Arc;

use golem_usersd::testing::FakeHost;
use golem_usersd::{AccountCommand, AccountHost, Usersd};
use golemd::foreman::Foreman;
use golemd::planroom::MemoryPlanRoom;
use golemd::reconcilers::HostReconciler;
use golemd::report::UnitOutcome;
use scroll_format::{to_bytes, Contents, Entry, Glyph, Manifest, Perms, Scroll, Text};
use usersd_wire::{ClientError, Request, Response, UsersdClient};

struct InProcess(Arc<Usersd>);

impl UsersdClient for InProcess {
    fn call(&self, request: &Request) -> Result<Response, ClientError> {
        match request {
            Request::Sync => Ok(Response::Sync(self.0.sync())),
            Request::Check => Ok(Response::Check(self.0.check())),
            other => Err(ClientError(format!("not served here: {other:?}"))),
        }
    }
}

fn manifest(declaration: &str) -> Vec<u8> {
    let accounts = Scroll {
        name: "accounts".to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Glyphs(vec![Glyph::Filesystem {
            path: declaration.to_string(),
            entry: Entry::File {
                contents: Text::Plain(
                    "kind = \"user\"\nname = \"alice\"\ngroups = []\n".to_string(),
                ),
                perms: Perms {
                    mode: 0o644,
                    owner: None,
                    group: None,
                },
            },
        }]),
    };
    let host = Scroll {
        name: "h1".to_string(),
        policy: None,
        notifies: vec![],
        poll_secs: None,
        contents: Contents::Groups(vec![accounts]),
    };
    to_bytes(&Manifest::from_scrolls(vec![host], "test"))
}

#[test]
fn a_managed_user_deleted_by_hand_is_recreated_by_the_next_apply_with_no_manifest_change() {
    let root = tempfile::tempdir().unwrap();
    let declaration_dir = root.path().join("users.d");
    std::fs::create_dir(&declaration_dir).unwrap();
    let owner = std::fs::metadata(&declaration_dir).unwrap().uid();
    let host = Arc::new(FakeHost::new());
    let usersd = Arc::new(
        Usersd::new(&declaration_dir, root.path().join("state"), host.clone())
            .with_declaration_owner(owner),
    );
    let foreman = Foreman::new(
        "h1".into(),
        Box::new(Arc::new(MemoryPlanRoom::new())),
        Box::new(
            HostReconciler::system()
                .with_usersd(Arc::new(InProcess(usersd)), declaration_dir.clone()),
        ),
    );
    let declaration = declaration_dir.join("user-alice.toml");
    let bytes = manifest(declaration.to_str().unwrap());
    foreman.apply_manifest(&bytes).unwrap();
    let created = host.user("alice").expect("the first apply creates alice");
    host.run(&AccountCommand::DeleteUser {
        name: "alice".to_string(),
    })
    .unwrap();
    assert!(host.user("alice").is_none());

    let report = foreman.apply_manifest(&bytes).unwrap();

    assert!(report
        .units
        .iter()
        .all(|unit| unit.outcome == UnitOutcome::Settled));
    let recreated = host.user("alice").expect("the next apply recreates alice");
    assert_eq!(recreated.uid, created.uid);
}
