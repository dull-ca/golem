use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Arc;

use golem_usersd::testing::FakeHost;
use golem_usersd::{read_declarations_owned_by, Declaration, IdBook, Usersd};
use usersd_wire::{AccountKind, CheckVerdict, DeclarationResult, IdAnswer};

struct Fixture {
    _root: tempfile::TempDir,
    declarations: PathBuf,
    state: PathBuf,
    host: Arc<FakeHost>,
    usersd: Usersd,
}

impl Fixture {
    fn new() -> Self {
        Self::with_host(FakeHost::new())
    }

    fn with_host(host: FakeHost) -> Self {
        let root = tempfile::tempdir().unwrap();
        let declarations = root.path().join("users.d");
        let state = root.path().join("state");
        fs::create_dir(&declarations).unwrap();
        let host = Arc::new(host);
        let owner = fs::metadata(&declarations).unwrap().uid();
        let usersd = Usersd::new(&declarations, &state, host.clone()).with_declaration_owner(owner);
        Self {
            _root: root,
            declarations,
            state,
            host,
            usersd,
        }
    }

    fn declare(&self, file: &str, contents: &str) {
        let path = self.declarations.join(file);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn declare_user(&self, name: &str, groups: &[&str]) {
        let list = groups
            .iter()
            .map(|g| format!("\"{g}\""))
            .collect::<Vec<_>>()
            .join(", ");
        self.declare(
            &format!("user-{name}.toml"),
            &format!("kind = \"user\"\nname = \"{name}\"\ngroups = [{list}]\n"),
        );
    }

    fn declare_group(&self, name: &str) {
        self.declare(
            &format!("group-{name}.toml"),
            &format!("kind = \"group\"\nname = \"{name}\"\n"),
        );
    }

    fn remove(&self, file: &str) {
        fs::remove_file(self.declarations.join(file)).unwrap();
    }

    fn result(&self, file: &str) -> DeclarationResult {
        self.usersd.sync().results.get(file).cloned().unwrap()
    }
}

fn position(commands: &[String], prefix: &str) -> usize {
    commands
        .iter()
        .position(|c| c.starts_with(prefix))
        .unwrap_or_else(|| panic!("no command starts with {prefix:?} in {commands:#?}"))
}

#[test]
fn a_declared_user_is_created_with_its_own_group_and_equal_ids() {
    let f = Fixture::new();
    f.declare_user("inwardtravel", &[]);

    assert_eq!(
        f.result("user-inwardtravel.toml"),
        DeclarationResult::Applied
    );

    let user = f.host.user("inwardtravel").unwrap();
    assert_eq!((user.uid, user.gid), (2000, 2000));
    assert_eq!(user.home, "/home/inwardtravel");
    assert_eq!(user.shell, "/bin/bash");
    assert!(f.host.password_locked("inwardtravel"));
    assert_eq!(f.host.group("inwardtravel").unwrap().gid, 2000);
    let commands = f.host.commands();
    assert!(commands.contains(&"groupadd -g 2000 inwardtravel".to_string()));
    assert!(commands.contains(
        &"useradd -M -u 2000 -g 2000 -d /home/inwardtravel -s /bin/bash inwardtravel".to_string()
    ));
    assert!(commands
        .iter()
        .all(|c| !c.split(' ').any(|word| word == "-r")));
}

#[test]
fn a_second_sync_with_no_change_is_unchanged() {
    let f = Fixture::new();
    f.declare_user("inwardtravel", &["www-data"]);
    f.host.add_group("www-data", 33);
    f.usersd.sync();
    let before = f.host.commands().len();

    assert_eq!(
        f.result("user-inwardtravel.toml"),
        DeclarationResult::Unchanged
    );
    assert_eq!(f.host.commands().len(), before);
}

#[test]
fn groups_are_created_before_users_that_name_them() {
    let f = Fixture::new();
    f.declare_user("inwardtravel", &["deploy"]);
    f.declare_group("deploy");

    assert_eq!(
        f.result("user-inwardtravel.toml"),
        DeclarationResult::Applied
    );

    let commands = f.host.commands();
    let groupadd = position(&commands, "groupadd -g 2000 deploy");
    let useradd = position(&commands, "useradd");
    let membership = position(&commands, "usermod -G deploy inwardtravel");
    assert!(groupadd < useradd && useradd < membership, "{commands:#?}");
    assert_eq!(
        f.host.group("deploy").unwrap().members,
        vec!["inwardtravel".to_string()]
    );
}

#[test]
fn a_name_that_exists_and_is_not_managed_fails_and_others_apply() {
    let host = FakeHost::new();
    host.add_user("alice", 1000, 1000);
    host.add_group("alice", 1000);
    let f = Fixture::with_host(host);
    f.declare_user("alice", &[]);
    f.declare_user("bob", &[]);

    let answer = f.usersd.sync();

    match &answer.results["user-alice.toml"] {
        DeclarationResult::Failed { reason } => assert!(reason.contains("alice"), "{reason}"),
        other => panic!("expected a failure, got {other:?}"),
    }
    assert_eq!(answer.results["user-bob.toml"], DeclarationResult::Applied);
    assert_eq!(f.host.user("alice").unwrap().uid, 1000);
    assert!(f.host.commands().iter().all(|c| !c.ends_with(" alice")));
}

#[test]
fn an_unmanaged_group_named_by_a_group_declaration_fails() {
    let host = FakeHost::new();
    host.add_group("staff", 50);
    let f = Fixture::with_host(host);
    f.declare_group("staff");

    assert!(matches!(
        f.result("group-staff.toml"),
        DeclarationResult::Failed { .. }
    ));
    assert_eq!(f.host.group("staff").unwrap().gid, 50);
}

#[test]
fn a_removed_user_is_deleted_without_its_home_and_keeps_its_id() {
    let f = Fixture::new();
    f.declare_user("inwardtravel", &[]);
    f.usersd.sync();
    f.remove("user-inwardtravel.toml");

    f.usersd.sync();

    assert!(f.host.user("inwardtravel").is_none());
    assert!(f.host.group("inwardtravel").is_none());
    let commands = f.host.commands();
    assert!(commands.contains(&"userdel inwardtravel".to_string()));
    assert!(commands
        .iter()
        .all(|c| !c.split(' ').any(|word| word == "-r")));
    assert_eq!(
        f.usersd.id(AccountKind::User, "inwardtravel", false),
        IdAnswer::Id(2000)
    );
    assert_eq!(
        IdBook::open(&f.state)
            .unwrap()
            .lookup(AccountKind::User, "inwardtravel"),
        Some(2000)
    );
}

#[test]
fn a_user_declared_again_gets_its_old_uid() {
    let f = Fixture::new();
    f.declare_user("first", &[]);
    f.declare_user("inwardtravel", &[]);
    f.usersd.sync();
    f.remove("user-inwardtravel.toml");
    f.usersd.sync();

    f.declare_user("inwardtravel", &[]);
    f.usersd.sync();

    assert_eq!(f.host.user("inwardtravel").unwrap().uid, 2001);
}

#[test]
fn a_new_name_never_gets_a_used_uid() {
    let f = Fixture::new();
    f.declare_user("old", &[]);
    f.usersd.sync();
    f.remove("user-old.toml");
    f.usersd.sync();

    f.declare_user("new", &[]);
    f.usersd.sync();

    assert_eq!(f.host.user("new").unwrap().uid, 2001);
}

#[test]
fn an_id_taken_by_an_unmanaged_account_is_skipped() {
    let host = FakeHost::new();
    host.add_user("someone", 2000, 100);
    host.add_group("others", 2001);
    let f = Fixture::with_host(host);
    f.declare_user("inwardtravel", &[]);

    f.usersd.sync();

    let user = f.host.user("inwardtravel").unwrap();
    assert_eq!((user.uid, user.gid), (2002, 2002));
}

#[test]
fn a_uid_key_is_an_error_naming_usersd() {
    let f = Fixture::new();
    f.declare(
        "user-inwardtravel.toml",
        "kind = \"user\"\nname = \"inwardtravel\"\nuid = 1500\n",
    );

    match f.result("user-inwardtravel.toml") {
        DeclarationResult::Failed { reason } => {
            assert!(reason.contains("uid"), "{reason}");
            assert!(reason.contains("usersd"), "{reason}");
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    assert!(f.host.user("inwardtravel").is_none());
}

#[test]
fn an_unknown_key_is_an_error() {
    let f = Fixture::new();
    f.declare(
        "user-inwardtravel.toml",
        "kind = \"user\"\nname = \"inwardtravel\"\nshell = \"/bin/zsh\"\n",
    );

    match f.result("user-inwardtravel.toml") {
        DeclarationResult::Failed { reason } => assert!(reason.contains("shell"), "{reason}"),
        other => panic!("expected a failure, got {other:?}"),
    }
}

#[test]
fn a_name_that_does_not_match_its_file_name_is_an_error() {
    let f = Fixture::new();
    f.declare(
        "user-inwardtravel.toml",
        "kind = \"user\"\nname = \"other\"\n",
    );

    assert!(matches!(
        f.result("user-inwardtravel.toml"),
        DeclarationResult::Failed { .. }
    ));
    assert!(f.host.user("other").is_none());
}

#[test]
fn a_group_writable_declaration_is_an_error() {
    let f = Fixture::new();
    f.declare_user("inwardtravel", &[]);
    let path = f.declarations.join("user-inwardtravel.toml");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();

    assert!(matches!(
        f.result("user-inwardtravel.toml"),
        DeclarationResult::Failed { .. }
    ));
    assert!(f.host.user("inwardtravel").is_none());
}

#[test]
fn a_declaration_owned_by_another_user_is_an_error() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("group-deploy.toml");
    fs::write(&path, "kind = \"group\"\nname = \"deploy\"\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let owner = fs::metadata(&path).unwrap().uid();

    let trusted = read_declarations_owned_by(root.path(), owner);
    let untrusted = read_declarations_owned_by(root.path(), owner + 1);

    assert_eq!(
        trusted["group-deploy.toml"],
        Ok(Declaration::Group {
            name: "deploy".into()
        })
    );
    assert!(untrusted["group-deploy.toml"].is_err());
}

#[test]
fn a_failed_declaration_keeps_its_managed_account() {
    let f = Fixture::new();
    f.declare_user("inwardtravel", &[]);
    f.usersd.sync();
    f.declare(
        "user-inwardtravel.toml",
        "kind = \"user\"\nname = \"inwardtravel\"\nbogus = 1\n",
    );

    f.usersd.sync();

    assert!(f.host.user("inwardtravel").is_some());
    assert!(f.host.commands().iter().all(|c| !c.starts_with("userdel")));
}

#[test]
fn membership_in_an_existing_group_is_allowed() {
    let host = FakeHost::new();
    host.add_group("www-data", 33);
    let f = Fixture::with_host(host);
    f.declare_user("inwardtravel", &["www-data"]);

    assert_eq!(
        f.result("user-inwardtravel.toml"),
        DeclarationResult::Applied
    );

    let www = f.host.group("www-data").unwrap();
    assert_eq!(www.gid, 33);
    assert_eq!(www.members, vec!["inwardtravel".to_string()]);
    assert!(f
        .host
        .commands()
        .iter()
        .filter(|c| c.contains("www-data"))
        .all(|c| c == "usermod -G www-data inwardtravel"));
}

#[test]
fn a_membership_in_a_group_that_does_not_exist_fails() {
    let f = Fixture::new();
    f.declare_user("inwardtravel", &["nowhere"]);

    match f.result("user-inwardtravel.toml") {
        DeclarationResult::Failed { reason } => assert!(reason.contains("nowhere"), "{reason}"),
        other => panic!("expected a failure, got {other:?}"),
    }
}

#[test]
fn a_removed_group_is_deleted() {
    let f = Fixture::new();
    f.declare_group("deploy");
    f.usersd.sync();
    f.remove("group-deploy.toml");

    f.usersd.sync();

    assert!(f.host.group("deploy").is_none());
    assert!(f.host.commands().contains(&"groupdel deploy".to_string()));
}

#[test]
fn drift_on_a_managed_user_is_put_back() {
    let host = FakeHost::new();
    host.add_group("www-data", 33);
    let f = Fixture::with_host(host);
    f.declare_user("inwardtravel", &["www-data"]);
    f.usersd.sync();
    f.host
        .drift_user("inwardtravel", 2500, 2500, "/srv/elsewhere", "/bin/sh");
    f.host.drift_membership("inwardtravel", &[]);

    assert_eq!(
        f.result("user-inwardtravel.toml"),
        DeclarationResult::Applied
    );

    let user = f.host.user("inwardtravel").unwrap();
    assert_eq!((user.uid, user.gid), (2000, 2000));
    assert_eq!(user.home, "/home/inwardtravel");
    assert_eq!(user.shell, "/bin/bash");
    assert_eq!(
        f.host.group("www-data").unwrap().members,
        vec!["inwardtravel".to_string()]
    );
}

#[test]
fn check_reports_drift_without_changing_anything() {
    let f = Fixture::new();
    f.declare_user("inwardtravel", &[]);
    f.declare_user("pending", &[]);
    f.declare_group("deploy");
    f.usersd.sync();
    f.declare_user("later", &[]);
    let user = f.host.user("inwardtravel").unwrap();
    f.host
        .drift_user("inwardtravel", user.uid, user.gid, &user.home, "/bin/sh");
    let before = f.host.commands().len();
    let ids_before = fs::read(f.state.join("ids.json")).unwrap();

    let verdicts = f.usersd.check().verdicts;

    assert_eq!(verdicts["user-pending.toml"], CheckVerdict::Matches);
    assert_eq!(verdicts["group-deploy.toml"], CheckVerdict::Matches);
    assert_eq!(verdicts["user-later.toml"], CheckVerdict::Missing);
    match &verdicts["user-inwardtravel.toml"] {
        CheckVerdict::Drifted { what } => {
            assert!(what.contains("shell"), "{what}");
            assert!(!what.contains("uid"), "{what}");
        }
        other => panic!("expected drift, got {other:?}"),
    }
    assert_eq!(f.host.commands().len(), before);
    assert_eq!(f.host.user("inwardtravel").unwrap().shell, "/bin/sh");
    assert_eq!(fs::read(f.state.join("ids.json")).unwrap(), ids_before);
}

#[test]
fn id_with_assign_false_on_a_new_name_is_not_assigned() {
    let f = Fixture::new();

    assert_eq!(
        f.usersd.id(AccountKind::User, "inwardtravel", false),
        IdAnswer::NotAssigned
    );
    assert_eq!(
        f.usersd.id(AccountKind::User, "inwardtravel", true),
        IdAnswer::Id(2000)
    );
    assert_eq!(
        f.usersd.id(AccountKind::User, "inwardtravel", false),
        IdAnswer::Id(2000)
    );
    assert_eq!(
        f.usersd.id(AccountKind::Group, "inwardtravel", false),
        IdAnswer::Id(2000)
    );
    assert_eq!(
        f.usersd.id(AccountKind::Group, "deploy", true),
        IdAnswer::Id(2001)
    );
}

#[test]
fn an_id_assigned_before_the_account_exists_is_the_one_it_gets() {
    let f = Fixture::new();
    assert_eq!(
        f.usersd.id(AccountKind::Group, "deploy", true),
        IdAnswer::Id(2000)
    );
    f.declare_user("inwardtravel", &[]);
    f.declare_group("deploy");

    f.usersd.sync();

    assert_eq!(f.host.group("deploy").unwrap().gid, 2000);
    assert_eq!(f.host.user("inwardtravel").unwrap().uid, 2001);
}

#[test]
fn ids_survive_a_new_usersd() {
    let f = Fixture::new();
    f.usersd.id(AccountKind::User, "inwardtravel", true);

    let again = Usersd::new(&f.declarations, &f.state, f.host.clone());

    assert_eq!(
        again.id(AccountKind::User, "inwardtravel", false),
        IdAnswer::Id(2000)
    );
    assert_eq!(
        again.id(AccountKind::User, "another", true),
        IdAnswer::Id(2001)
    );
}

#[test]
fn a_missing_declaration_directory_changes_no_account() {
    let f = Fixture::new();
    f.declare_user("inwardtravel", &[]);
    f.declare_group("deploy");
    f.usersd.sync();
    fs::remove_dir_all(&f.declarations).unwrap();
    let before = f.host.commands().len();

    let results = f.usersd.sync().results;
    let verdicts = f.usersd.check().verdicts;

    let key = f.declarations.display().to_string();
    assert!(
        matches!(results.get(&key), Some(DeclarationResult::Failed { .. })),
        "{results:?}"
    );
    assert!(
        matches!(verdicts.get(&key), Some(CheckVerdict::Failed { .. })),
        "{verdicts:?}"
    );
    assert_eq!(f.host.commands().len(), before);
    assert!(f.host.user("inwardtravel").is_some());
    assert!(f.host.group("deploy").is_some());
}

#[test]
fn userdel_takes_the_own_group_with_it() {
    let f = Fixture::new();
    f.declare_user("inwardtravel", &[]);
    f.usersd.sync();
    f.remove("user-inwardtravel.toml");

    assert_eq!(
        f.result("user-inwardtravel.toml"),
        DeclarationResult::Applied
    );

    assert!(f.host.group("inwardtravel").is_none());
    assert!(!f
        .host
        .commands()
        .contains(&"groupdel inwardtravel".to_string()));
}

#[test]
fn a_user_replaced_by_a_group_of_the_same_name_ends_with_the_group() {
    let f = Fixture::new();
    f.declare_user("shared", &[]);
    f.usersd.sync();
    f.remove("user-shared.toml");
    f.declare_group("shared");

    let results = f.usersd.sync().results;

    assert_eq!(results["group-shared.toml"], DeclarationResult::Applied);
    assert!(f.host.user("shared").is_none());
    assert_eq!(f.host.group("shared").unwrap().gid, 2000);
    assert_eq!(
        f.usersd.check().verdicts["group-shared.toml"],
        CheckVerdict::Matches
    );
}

#[test]
fn the_id_of_an_existing_unmanaged_account_is_the_host_id_and_is_not_recorded() {
    let host = FakeHost::new();
    host.add_group("www-data", 33);
    host.add_user("www-data", 33, 33);
    let f = Fixture::with_host(host);

    assert_eq!(
        f.usersd.id(AccountKind::Group, "www-data", false),
        IdAnswer::Id(33)
    );
    assert_eq!(
        f.usersd.id(AccountKind::Group, "www-data", true),
        IdAnswer::Id(33)
    );
    assert_eq!(
        f.usersd.id(AccountKind::User, "www-data", false),
        IdAnswer::Id(33)
    );
    assert_eq!(
        f.usersd.id(AccountKind::User, "www-data", true),
        IdAnswer::Id(33)
    );

    let book = IdBook::open(&f.state).unwrap();
    assert_eq!(book.lookup(AccountKind::Group, "www-data"), None);
    assert_eq!(book.lookup(AccountKind::User, "www-data"), None);
    assert!(!f.state.join("ids.json").exists());
    assert_eq!(
        f.usersd.id(AccountKind::Group, "fresh", true),
        IdAnswer::Id(2000)
    );
}

#[test]
fn the_id_of_an_account_usersd_created_is_its_assigned_id() {
    let f = Fixture::new();
    assert_eq!(
        f.usersd.id(AccountKind::User, "inwardtravel", true),
        IdAnswer::Id(2000)
    );
    f.declare_user("inwardtravel", &[]);
    f.usersd.sync();
    assert!(f.host.user("inwardtravel").is_some());

    assert_eq!(
        f.usersd.id(AccountKind::User, "inwardtravel", false),
        IdAnswer::Id(2000)
    );
    assert_eq!(
        f.usersd.id(AccountKind::User, "inwardtravel", true),
        IdAnswer::Id(2000)
    );
    assert_eq!(
        f.usersd.id(AccountKind::Group, "inwardtravel", false),
        IdAnswer::Id(2000)
    );
}

#[test]
fn check_fails_a_user_whose_own_group_name_is_held_by_an_unmanaged_group_as_sync_does() {
    let host = FakeHost::new();
    host.add_group("staff", 50);
    let f = Fixture::with_host(host);
    f.declare_user("staff", &[]);

    let verdict = f.usersd.check().verdicts["user-staff.toml"].clone();
    let DeclarationResult::Failed { reason } = f.result("user-staff.toml") else {
        panic!("expected sync to fail the declaration");
    };

    assert_eq!(verdict, CheckVerdict::Failed { reason });
}
