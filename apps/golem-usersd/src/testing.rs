use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Deref;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use usersd_wire::testing::connection_refused;
use usersd_wire::{AccountKind, ClientError, DeclarationResult, Request, Response, UsersdClient};

use crate::host_accounts::{
    home_of, AccountCommand, AccountHost, GroupEntry, PasswdEntry, LOGIN_SHELL,
};
use crate::sync::Usersd;

pub fn user_declaration(name: &str, groups: &[&str]) -> String {
    let list = groups
        .iter()
        .map(|group| format!("\"{group}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!("kind = \"user\"\nname = \"{name}\"\ngroups = [{list}]\n")
}

pub fn group_declaration(name: &str) -> String {
    format!("kind = \"group\"\nname = \"{name}\"\n")
}

pub struct InProcess {
    root: tempfile::TempDir,
    pub declarations: PathBuf,
    pub state: PathBuf,
    pub host: Arc<FakeHost>,
    pub usersd: Usersd,
}

impl InProcess {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let declarations = root.path().join("users.d");
        let state = root.path().join("state");
        fs::create_dir(&declarations).unwrap();
        let host = Arc::new(FakeHost::new());
        let owner = fs::metadata(&declarations).unwrap().uid();
        let usersd = Usersd::new(&declarations, &state, host.clone()).with_declaration_owner(owner);
        Self {
            root,
            declarations,
            state,
            host,
            usersd,
        }
    }

    pub fn declaration(&self, file: &str) -> String {
        path_text(&self.declarations.join(file))
    }

    pub fn elsewhere(&self, file: &str) -> String {
        path_text(&self.root.path().join(file))
    }

    pub fn declare(&self, file: &str, contents: &str) {
        let path = self.declarations.join(file);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    pub fn declare_user(&self, name: &str, groups: &[&str]) {
        self.declare(
            &format!("user-{name}.toml"),
            &user_declaration(name, groups),
        );
    }

    pub fn declare_group(&self, name: &str) {
        self.declare(&format!("group-{name}.toml"), &group_declaration(name));
    }

    pub fn remove(&self, file: &str) {
        fs::remove_file(self.declarations.join(file)).unwrap();
    }

    pub fn result(&self, file: &str) -> DeclarationResult {
        self.usersd.sync().results.get(file).cloned().unwrap()
    }
}

impl Default for InProcess {
    fn default() -> Self {
        Self::new()
    }
}

impl UsersdClient for InProcess {
    fn call(&self, request: &Request) -> Result<Response, ClientError> {
        Ok(match request {
            Request::Sync => Response::Sync(self.usersd.sync()),
            Request::Check => Response::Check(self.usersd.check()),
            Request::Id { name, kind, assign } => {
                Response::Id(self.usersd.id(*kind, name, *assign))
            }
        })
    }
}

fn path_text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

type SyncHook = Box<dyn Fn() + Send + Sync>;

pub struct Recorded<C> {
    inner: C,
    requests: Mutex<Vec<Request>>,
    unreachable: AtomicBool,
    watched: Vec<String>,
    seen_at_syncs: Mutex<Vec<BTreeMap<String, bool>>>,
    before_each_sync: Option<SyncHook>,
}

impl<C: UsersdClient> Recorded<C> {
    pub fn new(inner: C) -> Self {
        Self {
            inner,
            requests: Mutex::new(Vec::new()),
            unreachable: AtomicBool::new(false),
            watched: Vec::new(),
            seen_at_syncs: Mutex::new(Vec::new()),
            before_each_sync: None,
        }
    }

    pub fn watching(mut self, paths: &[&str]) -> Self {
        self.watched = paths.iter().map(|path| path.to_string()).collect();
        self
    }

    pub fn before_each_sync(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.before_each_sync = Some(Box::new(hook));
        self
    }

    pub fn set_unreachable(&self, unreachable: bool) {
        self.unreachable.store(unreachable, Ordering::SeqCst);
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    pub fn syncs(&self) -> usize {
        self.count(&Request::Sync)
    }

    pub fn checks(&self) -> usize {
        self.count(&Request::Check)
    }

    pub fn id_requests(&self) -> Vec<(String, AccountKind, bool)> {
        self.requests()
            .into_iter()
            .filter_map(|request| match request {
                Request::Id { name, kind, assign } => Some((name, kind, assign)),
                _ => None,
            })
            .collect()
    }

    pub fn seen_at_sync(&self, sync: usize, path: &str) -> bool {
        self.seen_at_syncs.lock().unwrap()[sync][path]
    }

    fn count(&self, wanted: &Request) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| *request == wanted)
            .count()
    }
}

impl<C> Deref for Recorded<C> {
    type Target = C;

    fn deref(&self) -> &C {
        &self.inner
    }
}

impl<C: UsersdClient> UsersdClient for Recorded<C> {
    fn call(&self, request: &Request) -> Result<Response, ClientError> {
        self.requests.lock().unwrap().push(request.clone());
        if self.unreachable.load(Ordering::SeqCst) {
            return Err(connection_refused());
        }
        if *request == Request::Sync {
            let seen = self
                .watched
                .iter()
                .map(|path| (path.clone(), Path::new(path).exists()))
                .collect();
            self.seen_at_syncs.lock().unwrap().push(seen);
            if let Some(hook) = &self.before_each_sync {
                hook();
            }
        }
        self.inner.call(request)
    }
}

#[derive(Debug, Clone)]
struct FakeUser {
    uid: u32,
    gid: u32,
    home: String,
    shell: String,
    password_locked: bool,
}

#[derive(Debug, Clone)]
struct FakeGroup {
    gid: u32,
    members: BTreeSet<String>,
}

#[derive(Default)]
struct FakeTables {
    users: BTreeMap<String, FakeUser>,
    groups: BTreeMap<String, FakeGroup>,
}

#[derive(Default)]
pub struct FakeHost {
    tables: Mutex<FakeTables>,
    log: Mutex<Vec<String>>,
}

impl FakeHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_user(&self, name: &str, uid: u32, gid: u32) {
        self.tables.lock().unwrap().users.insert(
            name.to_string(),
            FakeUser {
                uid,
                gid,
                home: home_of(name),
                shell: LOGIN_SHELL.to_string(),
                password_locked: false,
            },
        );
    }

    pub fn add_group(&self, name: &str, gid: u32) {
        self.tables.lock().unwrap().groups.insert(
            name.to_string(),
            FakeGroup {
                gid,
                members: BTreeSet::new(),
            },
        );
    }

    pub fn user(&self, name: &str) -> Option<PasswdEntry> {
        let tables = self.tables.lock().unwrap();
        tables.users.get(name).map(|user| passwd_entry(name, user))
    }

    pub fn group(&self, name: &str) -> Option<GroupEntry> {
        let tables = self.tables.lock().unwrap();
        tables
            .groups
            .get(name)
            .map(|group| group_entry(name, group))
    }

    pub fn password_locked(&self, name: &str) -> bool {
        let tables = self.tables.lock().unwrap();
        tables
            .users
            .get(name)
            .is_some_and(|user| user.password_locked)
    }

    pub fn drift_user(&self, name: &str, uid: u32, gid: u32, home: &str, shell: &str) {
        let mut tables = self.tables.lock().unwrap();
        let user = tables
            .users
            .get_mut(name)
            .expect("drift_user names a known user");
        user.uid = uid;
        user.gid = gid;
        user.home = home.to_string();
        user.shell = shell.to_string();
    }

    pub fn drift_membership(&self, name: &str, groups: &[&str]) {
        let mut tables = self.tables.lock().unwrap();
        for (group_name, group) in tables.groups.iter_mut() {
            if groups.contains(&group_name.as_str()) {
                group.members.insert(name.to_string());
            } else {
                group.members.remove(name);
            }
        }
    }

    pub fn commands(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn apply(tables: &mut FakeTables, command: &AccountCommand) -> Result<(), String> {
        match command {
            AccountCommand::AddGroup { name, gid } => {
                if tables.groups.contains_key(name) {
                    return Err(format!("groupadd: group '{name}' already exists"));
                }
                if tables.groups.values().any(|group| group.gid == *gid) {
                    return Err(format!("groupadd: GID '{gid}' already exists"));
                }
                tables.groups.insert(
                    name.clone(),
                    FakeGroup {
                        gid: *gid,
                        members: BTreeSet::new(),
                    },
                );
            }
            AccountCommand::ChangeGroupId { name, gid } => {
                let group = tables
                    .groups
                    .get_mut(name)
                    .ok_or_else(|| format!("groupmod: group '{name}' does not exist"))?;
                group.gid = *gid;
            }
            AccountCommand::AddUser { name, id } => {
                if tables.users.contains_key(name) {
                    return Err(format!("useradd: user '{name}' already exists"));
                }
                if tables.users.values().any(|user| user.uid == *id) {
                    return Err(format!("useradd: UID {id} is not unique"));
                }
                if !tables.groups.values().any(|group| group.gid == *id) {
                    return Err(format!("useradd: group '{id}' does not exist"));
                }
                tables.users.insert(
                    name.clone(),
                    FakeUser {
                        uid: *id,
                        gid: *id,
                        home: home_of(name),
                        shell: LOGIN_SHELL.to_string(),
                        password_locked: true,
                    },
                );
            }
            AccountCommand::ModifyUser {
                name,
                uid,
                gid,
                home,
                shell,
            } => {
                let user = tables
                    .users
                    .get_mut(name)
                    .ok_or_else(|| format!("usermod: user '{name}' does not exist"))?;
                if let Some(uid) = uid {
                    user.uid = *uid;
                }
                if let Some(gid) = gid {
                    user.gid = *gid;
                }
                if let Some(home) = home {
                    user.home = home.clone();
                }
                if let Some(shell) = shell {
                    user.shell = shell.clone();
                }
            }
            AccountCommand::SetMembership { name, groups } => {
                if !tables.users.contains_key(name) {
                    return Err(format!("usermod: user '{name}' does not exist"));
                }
                if let Some(missing) = groups
                    .iter()
                    .find(|group| !tables.groups.contains_key(*group))
                {
                    return Err(format!("usermod: group '{missing}' does not exist"));
                }
                for (group_name, group) in tables.groups.iter_mut() {
                    if groups.contains(group_name) {
                        group.members.insert(name.clone());
                    } else {
                        group.members.remove(name);
                    }
                }
            }
            AccountCommand::DeleteUser { name } => {
                let removed = tables
                    .users
                    .remove(name)
                    .ok_or_else(|| format!("userdel: user '{name}' does not exist"))?;
                for group in tables.groups.values_mut() {
                    group.members.remove(name);
                }
                let own_group_is_primary_elsewhere =
                    tables.users.values().any(|user| user.gid == removed.gid);
                let own_group_matches = tables
                    .groups
                    .get(name)
                    .is_some_and(|group| group.gid == removed.gid);
                if own_group_matches && !own_group_is_primary_elsewhere {
                    tables.groups.remove(name);
                }
            }
            AccountCommand::DeleteGroup { name } => {
                let gid = tables
                    .groups
                    .get(name)
                    .ok_or_else(|| format!("groupdel: group '{name}' does not exist"))?
                    .gid;
                if let Some((user, _)) = tables.users.iter().find(|(_, user)| user.gid == gid) {
                    return Err(format!(
                        "groupdel: cannot remove the primary group of user '{user}'"
                    ));
                }
                tables.groups.remove(name);
            }
        }
        Ok(())
    }
}

impl AccountHost for FakeHost {
    fn users(&self) -> Result<Vec<PasswdEntry>, String> {
        let tables = self.tables.lock().unwrap();
        Ok(tables
            .users
            .iter()
            .map(|(name, user)| passwd_entry(name, user))
            .collect())
    }

    fn groups(&self) -> Result<Vec<GroupEntry>, String> {
        let tables = self.tables.lock().unwrap();
        Ok(tables
            .groups
            .iter()
            .map(|(name, group)| group_entry(name, group))
            .collect())
    }

    fn run(&self, command: &AccountCommand) -> Result<(), String> {
        self.log.lock().unwrap().push(command.command_line());
        Self::apply(&mut self.tables.lock().unwrap(), command)
    }
}

fn passwd_entry(name: &str, user: &FakeUser) -> PasswdEntry {
    PasswdEntry {
        name: name.to_string(),
        uid: user.uid,
        gid: user.gid,
        home: user.home.clone(),
        shell: user.shell.clone(),
    }
}

fn group_entry(name: &str, group: &FakeGroup) -> GroupEntry {
    GroupEntry {
        name: name.to_string(),
        gid: group.gid,
        members: group.members.iter().cloned().collect(),
    }
}
