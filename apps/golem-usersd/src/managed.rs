use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use usersd_wire::AccountKind;

use crate::state_file::{read_json_or_default, write_json_atomically};

const MANAGED_FILE: &str = "managed.json";

#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
struct ManagedNames {
    users: BTreeSet<String>,
    groups: BTreeSet<String>,
}

#[derive(Debug)]
pub struct Managed {
    path: PathBuf,
    names: ManagedNames,
}

impl Managed {
    pub fn open(state: &Path) -> Result<Self, String> {
        let path = state.join(MANAGED_FILE);
        let names = read_json_or_default(&path)?;
        Ok(Self { path, names })
    }

    pub fn contains(&self, kind: AccountKind, name: &str) -> bool {
        self.set(kind).contains(name)
    }

    pub fn names(&self, kind: AccountKind) -> Vec<String> {
        self.set(kind).iter().cloned().collect()
    }

    pub fn insert(&mut self, kind: AccountKind, name: &str) -> Result<(), String> {
        let mut names = self.names.clone();
        Self::set_mut(&mut names, kind).insert(name.to_string());
        self.persist(names)
    }

    pub fn remove(&mut self, kind: AccountKind, name: &str) -> Result<(), String> {
        let mut names = self.names.clone();
        Self::set_mut(&mut names, kind).remove(name);
        self.persist(names)
    }

    fn persist(&mut self, names: ManagedNames) -> Result<(), String> {
        if names != self.names {
            write_json_atomically(&self.path, &names)?;
            self.names = names;
        }
        Ok(())
    }

    fn set(&self, kind: AccountKind) -> &BTreeSet<String> {
        match kind {
            AccountKind::User => &self.names.users,
            AccountKind::Group => &self.names.groups,
        }
    }

    fn set_mut(names: &mut ManagedNames, kind: AccountKind) -> &mut BTreeSet<String> {
        match kind {
            AccountKind::User => &mut names.users,
            AccountKind::Group => &mut names.groups,
        }
    }
}
