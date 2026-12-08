use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use toml::{Table, Value};
use usersd_wire::{declaration_file_name, AccountKind};

use crate::account_name::validate_account_name;

const ROOT_UID: u32 = 0;
const GROUP_OR_OTHER_WRITABLE: u32 = 0o022;
const DECLARATION_EXTENSION: &str = ".toml";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Declaration {
    User { name: String, groups: Vec<String> },
    Group { name: String },
}

impl Declaration {
    pub fn kind(&self) -> AccountKind {
        match self {
            Declaration::User { .. } => AccountKind::User,
            Declaration::Group { .. } => AccountKind::Group,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Declaration::User { name, .. } | Declaration::Group { name } => name,
        }
    }
}

pub type Declarations = BTreeMap<String, Result<Declaration, String>>;

pub fn read_declarations(dir: &Path) -> Declarations {
    read_declarations_owned_by(dir, ROOT_UID)
}

pub fn read_declarations_owned_by(dir: &Path, required_owner: u32) -> Declarations {
    let mut declarations = Declarations::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            declarations.insert(
                dir.display().to_string(),
                Err(format!("{}: {e}", dir.display())),
            );
            return declarations;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                declarations.insert(
                    dir.display().to_string(),
                    Err(format!("{}: {e}", dir.display())),
                );
                continue;
            }
        };
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if !file_name.ends_with(DECLARATION_EXTENSION) {
            continue;
        }
        let declaration = read_trusted(&entry.path(), required_owner)
            .and_then(|contents| parse_declaration(&file_name, &contents));
        declarations.insert(file_name, declaration);
    }
    declarations
}

pub(crate) fn account_named_by_file(file_name: &str) -> Option<(AccountKind, &str)> {
    let stem = file_name.strip_suffix(DECLARATION_EXTENSION)?;
    if let Some(name) = stem.strip_prefix("user-") {
        Some((AccountKind::User, name))
    } else {
        stem.strip_prefix("group-")
            .map(|name| (AccountKind::Group, name))
    }
}

fn read_trusted(path: &Path, required_owner: u32) -> Result<String, String> {
    let failure = |reason: String| format!("{}: {reason}", path.display());
    let metadata = fs::symlink_metadata(path).map_err(|e| failure(e.to_string()))?;
    if !metadata.file_type().is_file() {
        return Err(failure("is not a regular file".into()));
    }
    if metadata.uid() != required_owner {
        return Err(failure(format!(
            "is owned by uid {}, not uid {required_owner}, so usersd ignores it",
            metadata.uid()
        )));
    }
    if metadata.mode() & GROUP_OR_OTHER_WRITABLE != 0 {
        return Err(failure(format!(
            "has mode {:o}, which lets other users write it, so usersd ignores it",
            metadata.mode() & 0o7777
        )));
    }
    fs::read_to_string(path).map_err(|e| failure(e.to_string()))
}

fn parse_declaration(file_name: &str, contents: &str) -> Result<Declaration, String> {
    let failure = |reason: String| format!("{file_name}: {reason}");
    let table: Table = contents
        .parse()
        .map_err(|e: toml::de::Error| failure(e.message().to_string()))?;
    for id_key in ["uid", "gid"] {
        if table.contains_key(id_key) {
            return Err(failure(format!(
                "`{id_key}` is not allowed: golem-usersd picks every uid and gid"
            )));
        }
    }
    let kind = match table.get("kind") {
        Some(Value::String(kind)) if kind == "user" => AccountKind::User,
        Some(Value::String(kind)) if kind == "group" => AccountKind::Group,
        Some(other) => {
            return Err(failure(format!(
                "`kind` must be \"user\" or \"group\", not {other}"
            )))
        }
        None => {
            return Err(failure(
                "`kind` is missing; use \"user\" or \"group\"".into(),
            ))
        }
    };
    let allowed: &[&str] = match kind {
        AccountKind::User => &["kind", "name", "groups"],
        AccountKind::Group => &["kind", "name"],
    };
    if let Some(unknown) = table.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(failure(format!(
            "unknown key `{unknown}`; a {} declaration takes only {}",
            kind_word(kind),
            allowed.join(", ")
        )));
    }
    let name = match table.get("name") {
        Some(Value::String(name)) => name.clone(),
        Some(other) => return Err(failure(format!("`name` must be a string, not {other}"))),
        None => return Err(failure("`name` is missing".into())),
    };
    validate_account_name(&name).map_err(failure)?;
    let expected_file_name = declaration_file_name(kind, &name);
    if expected_file_name != file_name {
        return Err(failure(format!(
            "a {} named {name} must be in the file {expected_file_name}",
            kind_word(kind)
        )));
    }
    match kind {
        AccountKind::User => Ok(Declaration::User {
            name,
            groups: parse_groups(table.get("groups")).map_err(failure)?,
        }),
        AccountKind::Group => Ok(Declaration::Group { name }),
    }
}

fn parse_groups(value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = value else {
        return Err(format!(
            "`groups` must be a list of group names, not {value}"
        ));
    };
    items
        .iter()
        .map(|item| match item {
            Value::String(group) => validate_account_name(group).map(|()| group.clone()),
            other => Err(format!("`groups` holds {other}, which is not a group name")),
        })
        .collect()
}

fn kind_word(kind: AccountKind) -> &'static str {
    match kind {
        AccountKind::User => "user",
        AccountKind::Group => "group",
    }
}
