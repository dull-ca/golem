use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use crate::host_accounts::{
    home_of, AccountCommand, AccountHost, GroupEntry, PasswdEntry, LOGIN_SHELL,
};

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
