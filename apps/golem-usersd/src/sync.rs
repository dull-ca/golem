use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use usersd_wire::{
    declaration_file_name, AccountKind, CheckAnswer, CheckVerdict, DeclarationResult, IdAnswer,
    SyncAnswer,
};

use crate::account_name::validate_account_name;
use crate::declarations::{
    account_named_by_file, read_declarations_owned_by, Declaration, Declarations,
};
use crate::host_accounts::{
    home_of, AccountCommand, AccountHost, GroupEntry, PasswdEntry, LOGIN_SHELL,
};
use crate::ids::IdBook;
use crate::managed::Managed;

const ROOT_UID: u32 = 0;

pub struct Usersd {
    declarations: PathBuf,
    state: PathBuf,
    host: Arc<dyn AccountHost>,
    declaration_owner: u32,
    serial: Mutex<()>,
}

impl Usersd {
    pub fn new(
        declarations: impl AsRef<Path>,
        state: impl AsRef<Path>,
        host: Arc<dyn AccountHost>,
    ) -> Self {
        Self {
            declarations: declarations.as_ref().to_path_buf(),
            state: state.as_ref().to_path_buf(),
            host,
            declaration_owner: ROOT_UID,
            serial: Mutex::new(()),
        }
    }

    pub fn with_declaration_owner(mut self, uid: u32) -> Self {
        self.declaration_owner = uid;
        self
    }

    pub fn sync(&self) -> SyncAnswer {
        let _serial = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        let declarations = self.read_declarations();
        let results = match SyncRun::start(self, &declarations) {
            Ok(mut run) => {
                run.converge();
                run.outcomes
            }
            Err(reason) => every_file(&declarations, DeclarationResult::Failed { reason }),
        };
        SyncAnswer { results }
    }

    pub fn check(&self) -> CheckAnswer {
        let _serial = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        let declarations = self.read_declarations();
        let verdicts = match self.check_declarations(&declarations) {
            Ok(verdicts) => verdicts,
            Err(reason) => every_file(&declarations, CheckVerdict::Failed { reason }),
        };
        CheckAnswer { verdicts }
    }

    pub fn id(&self, kind: AccountKind, name: &str, assign: bool) -> IdAnswer {
        let _serial = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        match self.find_id(kind, name, assign) {
            Ok(Some(id)) => IdAnswer::Id(id),
            Ok(None) => IdAnswer::NotAssigned,
            Err(reason) => IdAnswer::Failed { reason },
        }
    }

    fn read_declarations(&self) -> Declarations {
        read_declarations_owned_by(&self.declarations, self.declaration_owner)
    }

    fn find_id(&self, kind: AccountKind, name: &str, assign: bool) -> Result<Option<u32>, String> {
        validate_account_name(name)?;
        let host = HostSnapshot::read(self.host.as_ref())?;
        if !Managed::open(&self.state)?.contains(kind, name) {
            if let Some(id) = host.id_of(kind, name) {
                return Ok(Some(id));
            }
        }
        let mut book = IdBook::open(&self.state)?;
        if !assign {
            return Ok(book.lookup(kind, name));
        }
        book.assign(kind, name, &|id| host.holds_id(id)).map(Some)
    }

    fn check_declarations(
        &self,
        declarations: &Declarations,
    ) -> Result<BTreeMap<String, CheckVerdict>, String> {
        let book = IdBook::open(&self.state)?;
        let managed = Managed::open(&self.state)?;
        let host = HostSnapshot::read(self.host.as_ref())?;
        let declared_users: BTreeSet<&str> = declarations
            .values()
            .filter_map(|declaration| match declaration {
                Ok(Declaration::User { name, .. }) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        let inspector = Inspector {
            book: &book,
            managed: &managed,
            host: &host,
        };
        Ok(declarations
            .iter()
            .map(|(file, declaration)| {
                let verdict = match declaration {
                    Err(reason) => CheckVerdict::Failed {
                        reason: reason.clone(),
                    },
                    Ok(Declaration::Group { name }) if declared_users.contains(name.as_str()) => {
                        CheckVerdict::Failed {
                            reason: own_group_conflict(name),
                        }
                    }
                    Ok(Declaration::Group { name }) => inspector.group_verdict(name),
                    Ok(Declaration::User { name, groups }) => inspector.user_verdict(name, groups),
                };
                (file.clone(), verdict)
            })
            .collect())
    }
}

fn every_file<T: Clone>(declarations: &Declarations, value: T) -> BTreeMap<String, T> {
    declarations
        .keys()
        .map(|file| (file.clone(), value.clone()))
        .collect()
}

fn own_group_conflict(name: &str) -> String {
    format!(
        "{name} is the own group of the user declared in {}",
        declaration_file_name(AccountKind::User, name)
    )
}

fn not_created_by_usersd(kind: AccountKind, name: &str) -> String {
    let word = match kind {
        AccountKind::User => "user",
        AccountKind::Group => "group",
    };
    format!("{word} {name} already exists and golem-usersd did not create it, so golem-usersd will not change it")
}

struct HostSnapshot {
    users: BTreeMap<String, PasswdEntry>,
    groups: BTreeMap<String, GroupEntry>,
}

impl HostSnapshot {
    fn read(host: &dyn AccountHost) -> Result<Self, String> {
        Ok(Self {
            users: host
                .users()?
                .into_iter()
                .map(|user| (user.name.clone(), user))
                .collect(),
            groups: host
                .groups()?
                .into_iter()
                .map(|group| (group.name.clone(), group))
                .collect(),
        })
    }

    fn id_of(&self, kind: AccountKind, name: &str) -> Option<u32> {
        match kind {
            AccountKind::User => self.users.get(name).map(|user| user.uid),
            AccountKind::Group => self.groups.get(name).map(|group| group.gid),
        }
    }

    fn holds_id(&self, id: u32) -> bool {
        self.users.values().any(|user| user.uid == id)
            || self.groups.values().any(|group| group.gid == id)
    }

    fn supplementary_groups(&self, user: &str) -> BTreeSet<String> {
        self.groups
            .values()
            .filter(|group| group.members.iter().any(|member| member == user))
            .map(|group| group.name.clone())
            .collect()
    }
}

struct Inspector<'a> {
    book: &'a IdBook,
    managed: &'a Managed,
    host: &'a HostSnapshot,
}

impl Inspector<'_> {
    fn group_verdict(&self, name: &str) -> CheckVerdict {
        let Some(group) = self.host.groups.get(name) else {
            return CheckVerdict::Missing;
        };
        if !self.managed.contains(AccountKind::Group, name) {
            return CheckVerdict::Failed {
                reason: not_created_by_usersd(AccountKind::Group, name),
            };
        }
        match self.book.lookup(AccountKind::Group, name) {
            Some(gid) if gid != group.gid => CheckVerdict::Drifted {
                what: format!("gid is {}, not {gid}", group.gid),
            },
            _ => CheckVerdict::Matches,
        }
    }

    fn user_verdict(&self, name: &str, groups: &[String]) -> CheckVerdict {
        let Some(user) = self.host.users.get(name) else {
            if self.host.groups.contains_key(name)
                && !self.managed.contains(AccountKind::Group, name)
            {
                return CheckVerdict::Failed {
                    reason: not_created_by_usersd(AccountKind::Group, name),
                };
            }
            return CheckVerdict::Missing;
        };
        if !self.managed.contains(AccountKind::User, name) {
            return CheckVerdict::Failed {
                reason: not_created_by_usersd(AccountKind::User, name),
            };
        }
        let mut drift = Vec::new();
        if let Some(id) = self.book.lookup(AccountKind::User, name) {
            if user.uid != id {
                drift.push(format!("uid is {}, not {id}", user.uid));
            }
            if user.gid != id {
                drift.push(format!("primary gid is {}, not {id}", user.gid));
            }
            match self.host.groups.get(name) {
                None => drift.push(format!("own group {name} is missing")),
                Some(group) if group.gid != id => {
                    drift.push(format!("own group gid is {}, not {id}", group.gid))
                }
                Some(_) => {}
            }
        }
        if user.home != home_of(name) {
            drift.push(format!("home is {}, not {}", user.home, home_of(name)));
        }
        if user.shell != LOGIN_SHELL {
            drift.push(format!("shell is {}, not {LOGIN_SHELL}", user.shell));
        }
        let wanted: BTreeSet<String> = groups.iter().cloned().collect();
        let current = self.host.supplementary_groups(name);
        if current != wanted {
            drift.push(format!(
                "groups are [{}], not [{}]",
                joined(&current),
                joined(&wanted)
            ));
        }
        if drift.is_empty() {
            CheckVerdict::Matches
        } else {
            CheckVerdict::Drifted {
                what: drift.join("; "),
            }
        }
    }
}

fn joined(names: &BTreeSet<String>) -> String {
    names.iter().cloned().collect::<Vec<_>>().join(", ")
}

#[derive(Default)]
struct Protected {
    everything: bool,
    users: BTreeSet<String>,
    groups: BTreeSet<String>,
}

impl Protected {
    fn protect(&mut self, kind: AccountKind, name: &str) {
        if kind == AccountKind::User {
            self.users.insert(name.to_string());
        }
        self.groups.insert(name.to_string());
    }

    fn covers(&self, kind: AccountKind, name: &str) -> bool {
        self.everything
            || match kind {
                AccountKind::User => self.users.contains(name),
                AccountKind::Group => self.groups.contains(name),
            }
    }
}

struct DeclaredUser {
    file: String,
    groups: Vec<String>,
}

struct SyncRun<'a> {
    host: &'a dyn AccountHost,
    book: IdBook,
    managed: Managed,
    snapshot: HostSnapshot,
    users: BTreeMap<String, DeclaredUser>,
    groups: BTreeMap<String, String>,
    protected: Protected,
    outcomes: BTreeMap<String, DeclarationResult>,
}

impl<'a> SyncRun<'a> {
    fn start(usersd: &'a Usersd, declarations: &Declarations) -> Result<Self, String> {
        let host = usersd.host.as_ref();
        let mut run = Self {
            host,
            book: IdBook::open(&usersd.state)?,
            managed: Managed::open(&usersd.state)?,
            snapshot: HostSnapshot::read(host)?,
            users: BTreeMap::new(),
            groups: BTreeMap::new(),
            protected: Protected::default(),
            outcomes: BTreeMap::new(),
        };
        for (file, declaration) in declarations {
            match declaration {
                Ok(Declaration::User { name, groups }) => {
                    let declared = DeclaredUser {
                        file: file.clone(),
                        groups: groups.clone(),
                    };
                    run.users.insert(name.clone(), declared);
                    run.outcomes
                        .insert(file.clone(), DeclarationResult::Unchanged);
                }
                Ok(Declaration::Group { name }) => {
                    run.groups.insert(name.clone(), file.clone());
                    run.outcomes
                        .insert(file.clone(), DeclarationResult::Unchanged);
                }
                Err(reason) => {
                    match account_named_by_file(file) {
                        Some((kind, name)) => run.protected.protect(kind, name),
                        None => run.protected.everything = true,
                    }
                    run.fail(file, reason.clone());
                }
            }
        }
        let conflicts: Vec<String> = run
            .groups
            .keys()
            .filter(|name| run.users.contains_key(*name))
            .cloned()
            .collect();
        for name in conflicts {
            if let Some(file) = run.groups.remove(&name) {
                run.fail(&file, own_group_conflict(&name));
            }
        }
        Ok(run)
    }

    fn converge(&mut self) {
        if let Err(reason) = self.converge_in_order() {
            let unfailed: Vec<String> = self
                .outcomes
                .keys()
                .filter(|file| !self.has_failed(file))
                .cloned()
                .collect();
            for file in unfailed {
                self.fail(&file, reason.clone());
            }
        }
    }

    fn converge_in_order(&mut self) -> Result<(), String> {
        self.create_groups();
        self.create_users();
        self.snapshot = HostSnapshot::read(self.host)?;
        self.set_memberships();
        self.delete_users();
        self.snapshot = HostSnapshot::read(self.host)?;
        self.create_declared_groups();
        self.delete_groups();
        Ok(())
    }

    fn declared_users(&self) -> Vec<(String, String, Vec<String>)> {
        self.users
            .iter()
            .filter(|(_, declared)| !self.has_failed(&declared.file))
            .map(|(name, declared)| (name.clone(), declared.file.clone(), declared.groups.clone()))
            .collect()
    }

    fn create_groups(&mut self) {
        self.create_declared_groups();
        self.create_own_groups();
    }

    fn create_declared_groups(&mut self) {
        for (name, file) in self.groups.clone() {
            if self.has_failed(&file) {
                continue;
            }
            if let Err(reason) = self.ensure_group(AccountKind::Group, &name, &file) {
                self.fail(&file, reason);
            }
        }
    }

    fn create_own_groups(&mut self) {
        for (name, file, _) in self.declared_users() {
            let unmanaged_user = self.snapshot.users.contains_key(&name)
                && !self.managed.contains(AccountKind::User, &name);
            let outcome = if unmanaged_user {
                Err(not_created_by_usersd(AccountKind::User, &name))
            } else {
                self.ensure_group(AccountKind::User, &name, &file)
            };
            if let Err(reason) = outcome {
                self.fail(&file, reason);
            }
        }
    }

    fn ensure_group(&mut self, kind: AccountKind, name: &str, file: &str) -> Result<(), String> {
        let snapshot = &self.snapshot;
        let gid = self.book.assign(kind, name, &|id| snapshot.holds_id(id))?;
        match self.snapshot.groups.get(name) {
            Some(_) if !self.managed.contains(AccountKind::Group, name) => {
                Err(not_created_by_usersd(AccountKind::Group, name))
            }
            Some(group) if group.gid != gid => self.run(
                file,
                &AccountCommand::ChangeGroupId {
                    name: name.to_string(),
                    gid,
                },
            ),
            Some(_) => Ok(()),
            None => self.create_managed(
                AccountKind::Group,
                name,
                file,
                &AccountCommand::AddGroup {
                    name: name.to_string(),
                    gid,
                },
            ),
        }
    }

    fn create_users(&mut self) {
        for (name, file, _) in self.declared_users() {
            if let Err(reason) = self.ensure_user(&name, &file) {
                self.fail(&file, reason);
            }
        }
    }

    fn ensure_user(&mut self, name: &str, file: &str) -> Result<(), String> {
        let id = self
            .book
            .lookup(AccountKind::User, name)
            .ok_or_else(|| format!("user {name} has no id"))?;
        let Some(user) = self.snapshot.users.get(name) else {
            return self.create_managed(
                AccountKind::User,
                name,
                file,
                &AccountCommand::AddUser {
                    name: name.to_string(),
                    id,
                },
            );
        };
        let home = home_of(name);
        let uid = (user.uid != id).then_some(id);
        let gid = (user.gid != id).then_some(id);
        let home = (user.home != home).then_some(home);
        let shell = (user.shell != LOGIN_SHELL).then(|| LOGIN_SHELL.to_string());
        if uid.is_none() && gid.is_none() && home.is_none() && shell.is_none() {
            return Ok(());
        }
        self.run(
            file,
            &AccountCommand::ModifyUser {
                name: name.to_string(),
                uid,
                gid,
                home,
                shell,
            },
        )
    }

    fn set_memberships(&mut self) {
        for (name, file, groups) in self.declared_users() {
            if let Err(reason) = self.ensure_membership(&name, &file, &groups) {
                self.fail(&file, reason);
            }
        }
    }

    fn ensure_membership(
        &mut self,
        name: &str,
        file: &str,
        groups: &[String],
    ) -> Result<(), String> {
        let wanted: BTreeSet<String> = groups.iter().cloned().collect();
        if let Some(missing) = wanted
            .iter()
            .find(|group| !self.snapshot.groups.contains_key(*group))
        {
            return Err(format!(
                "group {missing} does not exist, so {name} cannot be a member of it"
            ));
        }
        if self.snapshot.supplementary_groups(name) == wanted {
            return Ok(());
        }
        self.run(
            file,
            &AccountCommand::SetMembership {
                name: name.to_string(),
                groups: wanted.into_iter().collect(),
            },
        )
    }

    fn delete_users(&mut self) {
        for name in self.managed.names(AccountKind::User) {
            if self.users.contains_key(&name) || self.protected.covers(AccountKind::User, &name) {
                continue;
            }
            let file = declaration_file_name(AccountKind::User, &name);
            if let Err(reason) = self.delete_managed(AccountKind::User, &name, &file) {
                self.protected.protect(AccountKind::User, &name);
                self.fail(&file, reason);
            }
        }
    }

    fn delete_groups(&mut self) {
        for name in self.managed.names(AccountKind::Group) {
            let still_declared = self.groups.contains_key(&name) || self.users.contains_key(&name);
            if still_declared || self.protected.covers(AccountKind::Group, &name) {
                continue;
            }
            let declared_as = if self.book.lookup(AccountKind::User, &name).is_some() {
                AccountKind::User
            } else {
                AccountKind::Group
            };
            let file = declaration_file_name(declared_as, &name);
            if let Err(reason) = self.delete_managed(AccountKind::Group, &name, &file) {
                self.fail(&file, reason);
            }
        }
    }

    fn delete_managed(&mut self, kind: AccountKind, name: &str, file: &str) -> Result<(), String> {
        let (present, command) = match kind {
            AccountKind::User => (
                self.snapshot.users.contains_key(name),
                AccountCommand::DeleteUser {
                    name: name.to_string(),
                },
            ),
            AccountKind::Group => (
                self.snapshot.groups.contains_key(name),
                AccountCommand::DeleteGroup {
                    name: name.to_string(),
                },
            ),
        };
        if present {
            self.run(file, &command)?;
        }
        self.managed.remove(kind, name)
    }

    fn create_managed(
        &mut self,
        kind: AccountKind,
        name: &str,
        file: &str,
        command: &AccountCommand,
    ) -> Result<(), String> {
        self.managed.insert(kind, name)?;
        let created = self.run(file, command);
        if created.is_err() {
            self.managed.remove(kind, name)?;
        }
        created
    }

    fn run(&mut self, file: &str, command: &AccountCommand) -> Result<(), String> {
        self.host.run(command)?;
        if !self.has_failed(file) {
            self.outcomes
                .insert(file.to_string(), DeclarationResult::Applied);
        }
        Ok(())
    }

    fn has_failed(&self, file: &str) -> bool {
        matches!(
            self.outcomes.get(file),
            Some(DeclarationResult::Failed { .. })
        )
    }

    fn fail(&mut self, file: &str, reason: String) {
        if !self.has_failed(file) {
            self.outcomes
                .insert(file.to_string(), DeclarationResult::Failed { reason });
        }
    }
}
