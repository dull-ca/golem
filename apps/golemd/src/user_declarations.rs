use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use scroll_format::{Entry, Glyph};
use tracing::warn;

use crate::observe::{Observation, Unknowable};
use usersd_wire::{
    CheckVerdict, DeclarationResult, Request, Response, UsersdClient, DECLARATION_DIR,
};

pub fn is_user_declaration(path: &str) -> bool {
    is_declaration_in(Path::new(DECLARATION_DIR), path)
}

fn is_declaration_in(dir: &Path, path: &str) -> bool {
    Path::new(path).parent() == Some(dir)
}

pub struct UserDeclarations {
    client: Arc<dyn UsersdClient>,
    dir: PathBuf,
}

impl UserDeclarations {
    pub fn new(client: Arc<dyn UsersdClient>, dir: impl Into<PathBuf>) -> Self {
        Self {
            client,
            dir: dir.into(),
        }
    }

    pub fn declared_path<'g>(&self, glyph: &'g Glyph) -> Option<&'g str> {
        match glyph {
            Glyph::Filesystem {
                path,
                entry: Entry::File { .. },
            } if is_declaration_in(&self.dir, path) => Some(path),
            _ => None,
        }
    }

    pub fn sync(&self, paths: &[String]) -> BTreeMap<String, DeclarationResult> {
        let answer = match self.client.call(&Request::Sync) {
            Ok(Response::Sync(answer)) => Ok(answer.results),
            Ok(Response::Error { reason }) => Err(format!(
                "golem-usersd refused to sync the declarations: {reason}"
            )),
            Ok(other) => Err(format!(
                "golem-usersd answered the sync request with {other:?}"
            )),
            Err(error) => Err(format!(
                "cannot ask golem-usersd to sync the declarations: {error}"
            )),
        };
        paths
            .iter()
            .map(|path| (path.clone(), result_for(path, &answer)))
            .collect()
    }

    pub fn check(&self) -> CheckedDeclarations {
        CheckedDeclarations(match self.client.call(&Request::Check) {
            Ok(Response::Check(answer)) => Ok(answer.verdicts),
            Ok(Response::Error { reason }) => Err(format!(
                "golem-usersd refused to check the declarations: {reason}"
            )),
            Ok(other) => Err(format!(
                "golem-usersd answered the check request with {other:?}"
            )),
            Err(error) => Err(format!(
                "cannot ask golem-usersd to check the declarations: {error}"
            )),
        })
    }

    pub fn resync(&self) {
        let failed: Vec<(String, String)> = match self.client.call(&Request::Sync) {
            Ok(Response::Sync(answer)) => answer
                .results
                .into_iter()
                .filter_map(|(name, result)| match result {
                    DeclarationResult::Failed { reason } => Some((name, reason)),
                    DeclarationResult::Applied | DeclarationResult::Unchanged => None,
                })
                .collect(),
            Ok(other) => vec![(self.dir.display().to_string(), format!("{other:?}"))],
            Err(error) => vec![(self.dir.display().to_string(), error.to_string())],
        };
        for (declaration, reason) in failed {
            warn!(%declaration, %reason, "golem-usersd did not sync a declaration after a removal or rollback");
        }
    }
}

pub struct CheckedDeclarations(Result<BTreeMap<String, CheckVerdict>, String>);

impl CheckedDeclarations {
    pub fn observe(&self, path: &str) -> (Observation, Option<String>) {
        let name = Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let unreadable =
            |reason: String| (Observation::Unknown(Unknowable::Unreadable), Some(reason));
        match &self.0 {
            Err(reason) => unreadable(reason.clone()),
            Ok(verdicts) => match verdicts.get(&name) {
                Some(CheckVerdict::Matches) => (Observation::Realized, None),
                Some(CheckVerdict::Drifted { what }) => {
                    (Observation::Divergent, Some(what.clone()))
                }
                Some(CheckVerdict::Missing) => (Observation::Absent, None),
                Some(CheckVerdict::Failed { reason }) => {
                    unreadable(format!("golem-usersd could not check {name}: {reason}"))
                }
                None => unreadable(format!("golem-usersd gave no verdict for {name}")),
            },
        }
    }
}

fn result_for(
    path: &str,
    answer: &Result<BTreeMap<String, DeclarationResult>, String>,
) -> DeclarationResult {
    let name = Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    match answer {
        Err(reason) => DeclarationResult::Failed {
            reason: reason.clone(),
        },
        Ok(results) => match results.get(&name) {
            Some(DeclarationResult::Failed { reason }) => DeclarationResult::Failed {
                reason: format!("golem-usersd could not apply {name}: {reason}"),
            },
            Some(settled) => settled.clone(),
            None => DeclarationResult::Failed {
                reason: format!("golem-usersd gave no result for {name}"),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scroll_format::{Perms, Text};
    use usersd_wire::{ClientError, SyncAnswer};

    struct Answering(Result<Response, ClientError>);

    impl UsersdClient for Answering {
        fn call(&self, _request: &Request) -> Result<Response, ClientError> {
            self.0.clone()
        }
    }

    fn declarations(answer: Result<Response, ClientError>) -> UserDeclarations {
        UserDeclarations::new(Arc::new(Answering(answer)), "/srv/users.d")
    }

    fn file(path: &str) -> Glyph {
        Glyph::Filesystem {
            path: path.to_string(),
            entry: Entry::File {
                contents: Text::Plain(String::new()),
                perms: Perms {
                    mode: 0o644,
                    owner: None,
                    group: None,
                },
            },
        }
    }

    #[test]
    fn a_declaration_is_a_file_directly_in_the_declaration_folder() {
        assert!(is_user_declaration("/etc/golem/users.d/user-alice.toml"));
        assert!(!is_user_declaration("/etc/golem/users.d"));
        assert!(!is_user_declaration(
            "/etc/golem/users.d/nested/user-alice.toml"
        ));
        assert!(!is_user_declaration("/etc/golem/user-alice.toml"));
    }

    #[test]
    fn only_a_file_glyph_in_the_folder_declares() {
        let declarations = declarations(Err(ClientError("unused".to_string())));
        assert_eq!(
            declarations.declared_path(&file("/srv/users.d/group-ops.toml")),
            Some("/srv/users.d/group-ops.toml")
        );
        assert_eq!(declarations.declared_path(&file("/srv/other.toml")), None);
        assert_eq!(
            declarations.declared_path(&Glyph::Filesystem {
                path: "/srv/users.d/link".to_string(),
                entry: Entry::Symlink {
                    target: "/x".to_string()
                },
            }),
            None
        );
    }

    #[test]
    fn a_sync_answer_maps_onto_each_path_by_its_file_name() {
        let mut results = BTreeMap::new();
        results.insert("user-a.toml".to_string(), DeclarationResult::Applied);
        results.insert(
            "user-b.toml".to_string(),
            DeclarationResult::Failed {
                reason: "taken".to_string(),
            },
        );
        results.insert("/srv/users.d".to_string(), DeclarationResult::Unchanged);
        let declarations = declarations(Ok(Response::Sync(SyncAnswer { results })));

        let mapped = declarations.sync(&[
            "/srv/users.d/user-a.toml".to_string(),
            "/srv/users.d/user-b.toml".to_string(),
            "/srv/users.d/user-c.toml".to_string(),
        ]);

        assert_eq!(
            mapped["/srv/users.d/user-a.toml"],
            DeclarationResult::Applied
        );
        assert_eq!(
            mapped["/srv/users.d/user-b.toml"],
            DeclarationResult::Failed {
                reason: "golem-usersd could not apply user-b.toml: taken".to_string()
            }
        );
        assert!(matches!(
            &mapped["/srv/users.d/user-c.toml"],
            DeclarationResult::Failed { reason } if reason.contains("golem-usersd")
        ));
        assert_eq!(mapped.len(), 3);
    }

    #[test]
    fn an_unreachable_usersd_fails_every_declaration_naming_usersd() {
        let declarations = declarations(Err(ClientError(
            "usersd socket /run/golem-usersd.sock: Connection refused".to_string(),
        )));

        let mapped = declarations.sync(&["/srv/users.d/user-a.toml".to_string()]);

        let DeclarationResult::Failed { reason } = &mapped["/srv/users.d/user-a.toml"] else {
            panic!("expected a failure");
        };
        assert!(reason.contains("golem-usersd"), "{reason}");
        assert!(reason.contains("/run/golem-usersd.sock"), "{reason}");
    }
}
