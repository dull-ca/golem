use std::sync::Arc;

use golem_usersd::testing::{user_declaration, InProcess};
use golem_usersd::{AccountCommand, AccountHost};
use golemd::foreman::Foreman;
use golemd::planroom::MemoryPlanRoom;
use golemd::reconcilers::HostReconciler;
use golemd::report::UnitOutcome;
use scroll_format::testing::{branch, file, leaf, manifest_bytes};

#[test]
fn a_managed_user_deleted_by_hand_is_recreated_by_the_next_apply_with_no_manifest_change() {
    let usersd = Arc::new(InProcess::new());
    let declaration = usersd.declaration("user-alice.toml");
    let foreman = Foreman::new(
        "h1".into(),
        Box::new(Arc::new(MemoryPlanRoom::new())),
        Box::new(HostReconciler::system().with_usersd(usersd.clone(), usersd.declarations.clone())),
    );
    let bytes = manifest_bytes(branch(
        "h1",
        vec![leaf(
            "accounts",
            vec![file(&declaration, user_declaration("alice", &[]))],
        )],
    ));
    foreman.apply_manifest(&bytes).unwrap();
    let created = usersd
        .host
        .user("alice")
        .expect("the first apply creates alice");
    usersd
        .host
        .run(&AccountCommand::DeleteUser {
            name: "alice".to_string(),
        })
        .unwrap();
    assert!(usersd.host.user("alice").is_none());

    let report = foreman.apply_manifest(&bytes).unwrap();

    assert!(report
        .units
        .iter()
        .all(|unit| unit.outcome == UnitOutcome::Settled));
    let recreated = usersd
        .host
        .user("alice")
        .expect("the next apply recreates alice");
    assert_eq!(recreated.uid, created.uid);
}
