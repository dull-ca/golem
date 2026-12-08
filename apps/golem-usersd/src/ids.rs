use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use usersd_wire::AccountKind;

use crate::state_file::{read_json_or_default, write_json_atomically};

pub const FIRST_ID: u32 = 2000;
pub const LAST_ID: u32 = 59999;

const ID_BOOK_FILE: &str = "ids.json";

#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
struct Assignments {
    users: BTreeMap<String, u32>,
    groups: BTreeMap<String, u32>,
}

#[derive(Debug)]
pub struct IdBook {
    path: PathBuf,
    assignments: Assignments,
}

impl IdBook {
    pub fn open(state: &Path) -> Result<Self, String> {
        let path = state.join(ID_BOOK_FILE);
        let assignments = read_json_or_default(&path)?;
        Ok(Self { path, assignments })
    }

    pub fn lookup(&self, kind: AccountKind, name: &str) -> Option<u32> {
        self.table(kind).get(name).copied()
    }

    pub fn assign(
        &mut self,
        kind: AccountKind,
        name: &str,
        taken: &dyn Fn(u32) -> bool,
    ) -> Result<u32, String> {
        if let Some(id) = self.lookup(kind, name) {
            return Ok(id);
        }
        if kind == AccountKind::User {
            if let Some(gid) = self.lookup(AccountKind::Group, name) {
                return Err(format!(
                    "{name} already has gid {gid} as a group, so it cannot also be a user with its own group"
                ));
            }
        }
        let id = self.first_free_id(taken)?;
        let mut assignments = self.assignments.clone();
        match kind {
            AccountKind::User => {
                assignments.users.insert(name.to_string(), id);
                assignments.groups.insert(name.to_string(), id);
            }
            AccountKind::Group => {
                assignments.groups.insert(name.to_string(), id);
            }
        }
        write_json_atomically(&self.path, &assignments)?;
        self.assignments = assignments;
        Ok(id)
    }

    fn table(&self, kind: AccountKind) -> &BTreeMap<String, u32> {
        match kind {
            AccountKind::User => &self.assignments.users,
            AccountKind::Group => &self.assignments.groups,
        }
    }

    fn first_free_id(&self, taken: &dyn Fn(u32) -> bool) -> Result<u32, String> {
        let used: BTreeSet<u32> = self
            .assignments
            .users
            .values()
            .chain(self.assignments.groups.values())
            .copied()
            .collect();
        (FIRST_ID..=LAST_ID)
            .find(|id| !used.contains(id) && !taken(*id))
            .ok_or_else(|| format!("no free id is left in {FIRST_ID}..={LAST_ID}"))
    }
}
