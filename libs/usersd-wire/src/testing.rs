use std::collections::BTreeMap;

use crate::{CheckAnswer, CheckVerdict, ClientError, Request, Response, UsersdClient};

pub struct Canned(pub Result<Response, ClientError>);

impl Canned {
    pub fn answering(response: Response) -> Self {
        Self(Ok(response))
    }

    pub fn check(verdicts: &[(&str, CheckVerdict)]) -> Self {
        let verdicts: BTreeMap<String, CheckVerdict> = verdicts
            .iter()
            .map(|(file, verdict)| (file.to_string(), verdict.clone()))
            .collect();
        Self::answering(Response::Check(CheckAnswer { verdicts }))
    }

    pub fn unreachable() -> Self {
        Self(Err(connection_refused()))
    }
}

impl UsersdClient for Canned {
    fn call(&self, _request: &Request) -> Result<Response, ClientError> {
        self.0.clone()
    }
}

pub fn connection_refused() -> ClientError {
    ClientError(format!(
        "usersd socket {}: Connection refused",
        crate::SOCKET_PATH
    ))
}
