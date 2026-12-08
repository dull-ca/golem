use std::fs;
use std::process::Command;

pub const HOME_ROOT: &str = "/home";
pub const LOGIN_SHELL: &str = "/bin/bash";

const PASSWD_PATH: &str = "/etc/passwd";
const GROUP_PATH: &str = "/etc/group";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswdEntry {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub shell: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupEntry {
    pub name: String,
    pub gid: u32,
    pub members: Vec<String>,
}

pub fn home_of(name: &str) -> String {
    format!("{HOME_ROOT}/{name}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountCommand {
    AddGroup {
        name: String,
        gid: u32,
    },
    ChangeGroupId {
        name: String,
        gid: u32,
    },
    AddUser {
        name: String,
        id: u32,
    },
    ModifyUser {
        name: String,
        uid: Option<u32>,
        gid: Option<u32>,
        home: Option<String>,
        shell: Option<String>,
    },
    SetMembership {
        name: String,
        groups: Vec<String>,
    },
    DeleteUser {
        name: String,
    },
    DeleteGroup {
        name: String,
    },
}

impl AccountCommand {
    pub fn argv(&self) -> Vec<String> {
        match self {
            AccountCommand::AddGroup { name, gid } => {
                vec![
                    "groupadd".into(),
                    "-g".into(),
                    gid.to_string(),
                    name.clone(),
                ]
            }
            AccountCommand::ChangeGroupId { name, gid } => {
                vec![
                    "groupmod".into(),
                    "-g".into(),
                    gid.to_string(),
                    name.clone(),
                ]
            }
            AccountCommand::AddUser { name, id } => vec![
                "useradd".into(),
                "-M".into(),
                "-u".into(),
                id.to_string(),
                "-g".into(),
                id.to_string(),
                "-d".into(),
                home_of(name),
                "-s".into(),
                LOGIN_SHELL.into(),
                name.clone(),
            ],
            AccountCommand::ModifyUser {
                name,
                uid,
                gid,
                home,
                shell,
            } => {
                let mut words = vec!["usermod".to_string()];
                let flags = [
                    ("-u", uid.map(|uid| uid.to_string())),
                    ("-g", gid.map(|gid| gid.to_string())),
                    ("-d", home.clone()),
                    ("-s", shell.clone()),
                ];
                for (flag, value) in flags {
                    if let Some(value) = value {
                        words.push(flag.into());
                        words.push(value);
                    }
                }
                words.push(name.clone());
                words
            }
            AccountCommand::SetMembership { name, groups } => {
                vec![
                    "usermod".into(),
                    "-G".into(),
                    groups.join(","),
                    name.clone(),
                ]
            }
            AccountCommand::DeleteUser { name } => vec!["userdel".into(), name.clone()],
            AccountCommand::DeleteGroup { name } => vec!["groupdel".into(), name.clone()],
        }
    }

    pub fn command_line(&self) -> String {
        self.argv().join(" ")
    }
}

pub trait AccountHost: Send + Sync {
    fn users(&self) -> Result<Vec<PasswdEntry>, String>;
    fn groups(&self) -> Result<Vec<GroupEntry>, String>;
    fn run(&self, command: &AccountCommand) -> Result<(), String>;
}

pub struct SystemHost;

impl AccountHost for SystemHost {
    fn users(&self) -> Result<Vec<PasswdEntry>, String> {
        let text = fs::read_to_string(PASSWD_PATH).map_err(|e| format!("{PASSWD_PATH}: {e}"))?;
        Ok(parse_passwd(&text))
    }

    fn groups(&self) -> Result<Vec<GroupEntry>, String> {
        let text = fs::read_to_string(GROUP_PATH).map_err(|e| format!("{GROUP_PATH}: {e}"))?;
        Ok(parse_group(&text))
    }

    fn run(&self, command: &AccountCommand) -> Result<(), String> {
        let argv = command.argv();
        let output = Command::new(&argv[0])
            .args(&argv[1..])
            .output()
            .map_err(|e| format!("{}: {e}", command.command_line()))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{} failed ({}): {}",
                command.command_line(),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }
}

pub fn parse_passwd(text: &str) -> Vec<PasswdEntry> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            let [name, _password, uid, gid, _gecos, home, shell] = fields.as_slice() else {
                return None;
            };
            Some(PasswdEntry {
                name: (*name).to_string(),
                uid: uid.parse().ok()?,
                gid: gid.parse().ok()?,
                home: (*home).to_string(),
                shell: (*shell).to_string(),
            })
        })
        .collect()
}

pub fn parse_group(text: &str) -> Vec<GroupEntry> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            let [name, _password, gid, members] = fields.as_slice() else {
                return None;
            };
            Some(GroupEntry {
                name: (*name).to_string(),
                gid: gid.parse().ok()?,
                members: members
                    .split(',')
                    .filter(|member| !member.is_empty())
                    .map(str::to_string)
                    .collect(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwd_lines_parse_and_bad_lines_are_skipped() {
        let entries = parse_passwd(
            "root:x:0:0:root:/root:/bin/bash\n\
             broken line\n\
             inwardtravel:x:2000:2000::/home/inwardtravel:/bin/bash\n",
        );
        assert_eq!(
            entries,
            vec![
                PasswdEntry {
                    name: "root".into(),
                    uid: 0,
                    gid: 0,
                    home: "/root".into(),
                    shell: "/bin/bash".into(),
                },
                PasswdEntry {
                    name: "inwardtravel".into(),
                    uid: 2000,
                    gid: 2000,
                    home: "/home/inwardtravel".into(),
                    shell: "/bin/bash".into(),
                },
            ]
        );
    }

    #[test]
    fn group_lines_parse_with_and_without_members() {
        let entries = parse_group("www-data:x:33:inwardtravel,other\nempty:x:2001:\n");
        assert_eq!(
            entries[0].members,
            vec!["inwardtravel".to_string(), "other".to_string()]
        );
        assert_eq!(entries[1].gid, 2001);
        assert!(entries[1].members.is_empty());
    }

    #[test]
    fn each_command_spells_its_tool_and_only_the_flags_it_sets() {
        let name = || "inwardtravel".to_string();
        let modify =
            |uid, gid, home: Option<&str>, shell: Option<&str>| AccountCommand::ModifyUser {
                name: name(),
                uid,
                gid,
                home: home.map(str::to_string),
                shell: shell.map(str::to_string),
            };
        let cases = [
            (
                AccountCommand::AddGroup {
                    name: name(),
                    gid: 2000,
                },
                "groupadd -g 2000 inwardtravel",
            ),
            (
                AccountCommand::ChangeGroupId {
                    name: name(),
                    gid: 2001,
                },
                "groupmod -g 2001 inwardtravel",
            ),
            (
                AccountCommand::AddUser {
                    name: name(),
                    id: 2000,
                },
                "useradd -M -u 2000 -g 2000 -d /home/inwardtravel -s /bin/bash inwardtravel",
            ),
            (
                modify(None, None, None, Some("/bin/bash")),
                "usermod -s /bin/bash inwardtravel",
            ),
            (
                modify(Some(2000), Some(2000), Some("/home/inwardtravel"), None),
                "usermod -u 2000 -g 2000 -d /home/inwardtravel inwardtravel",
            ),
            (
                AccountCommand::SetMembership {
                    name: name(),
                    groups: vec!["www-data".into(), "docker".into()],
                },
                "usermod -G www-data,docker inwardtravel",
            ),
            (
                AccountCommand::DeleteUser { name: name() },
                "userdel inwardtravel",
            ),
            (
                AccountCommand::DeleteGroup { name: name() },
                "groupdel inwardtravel",
            ),
        ];
        for (command, line) in cases {
            assert_eq!(command.command_line(), line);
        }
    }
}
