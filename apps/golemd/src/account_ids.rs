use usersd_wire::{AccountKind, IdAnswer, Request, Response, UsersdClient};

pub trait AccountIds: Send + Sync {
    fn id(&self, kind: AccountKind, name: &str, assign: bool) -> Result<Option<u32>, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdAssignment {
    AssignNew,
    LookUpOnly,
}

pub struct NoUsersd {
    reason: String,
}

impl NoUsersd {
    pub fn because(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl AccountIds for NoUsersd {
    fn id(&self, _kind: AccountKind, _name: &str, _assign: bool) -> Result<Option<u32>, String> {
        Err(self.reason.clone())
    }
}

pub struct UsersdIds<C: UsersdClient> {
    client: C,
}

impl<C: UsersdClient> UsersdIds<C> {
    pub fn new(client: C) -> Self {
        Self { client }
    }
}

pub(crate) fn id_word(kind: AccountKind) -> &'static str {
    match kind {
        AccountKind::User => "uid",
        AccountKind::Group => "gid",
    }
}

impl<C: UsersdClient> AccountIds for UsersdIds<C> {
    fn id(&self, kind: AccountKind, name: &str, assign: bool) -> Result<Option<u32>, String> {
        let request = Request::Id {
            name: name.to_string(),
            kind,
            assign,
        };
        let id = id_word(kind);
        match self.client.call(&request) {
            Ok(Response::Id(IdAnswer::Id(number))) => Ok(Some(number)),
            Ok(Response::Id(IdAnswer::NotAssigned)) => Ok(None),
            Ok(Response::Id(IdAnswer::Failed { reason })) | Ok(Response::Error { reason }) => Err(
                format!("golem-usersd cannot give the {id} of {name}: {reason}"),
            ),
            Ok(other) => Err(format!(
                "golem-usersd answered the {id} request for {name} with {other:?}"
            )),
            Err(error) => Err(format!(
                "cannot ask golem-usersd for the {id} of {name}: {error}"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use usersd_wire::testing::Canned;
    use usersd_wire::SyncAnswer;

    #[test]
    fn every_failure_names_golem_usersd_and_the_name() {
        for usersd in [
            Canned::answering(Response::Id(IdAnswer::Failed {
                reason: "range exhausted".to_string(),
            })),
            Canned::answering(Response::Error {
                reason: "bad request".to_string(),
            }),
            Canned::answering(Response::Sync(SyncAnswer {
                results: Default::default(),
            })),
            Canned::unreachable(),
        ] {
            let reason = UsersdIds::new(usersd)
                .id(AccountKind::User, "inwardtravel", false)
                .unwrap_err();
            assert!(reason.contains("golem-usersd"), "{reason}");
            assert!(reason.contains("inwardtravel"), "{reason}");
        }
    }
}
