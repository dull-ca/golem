use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const DECLARATION_DIR: &str = "/etc/golem/users.d";
pub const SOCKET_PATH: &str = "/run/golem-usersd.sock";

const READ_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountKind {
    User,
    Group,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Request {
    Sync,
    Check,
    Id {
        name: String,
        kind: AccountKind,
        assign: bool,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum DeclarationResult {
    Applied,
    Unchanged,
    Failed { reason: String },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum CheckVerdict {
    Matches,
    Drifted { what: String },
    Missing,
    Failed { reason: String },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SyncAnswer {
    pub results: BTreeMap<String, DeclarationResult>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CheckAnswer {
    pub verdicts: BTreeMap<String, CheckVerdict>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum IdAnswer {
    Id(u32),
    NotAssigned,
    Failed { reason: String },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Response {
    Sync(SyncAnswer),
    Check(CheckAnswer),
    Id(IdAnswer),
    Error { reason: String },
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct ClientError(pub String);

pub trait UsersdClient: Send + Sync {
    fn call(&self, request: &Request) -> Result<Response, ClientError>;
}

impl<C: UsersdClient + ?Sized> UsersdClient for std::sync::Arc<C> {
    fn call(&self, request: &Request) -> Result<Response, ClientError> {
        (**self).call(request)
    }
}

pub fn declaration_file_name(kind: AccountKind, name: &str) -> String {
    let prefix = match kind {
        AccountKind::User => "user",
        AccountKind::Group => "group",
    };
    format!("{prefix}-{name}.toml")
}

pub struct SocketClient {
    path: PathBuf,
}

impl SocketClient {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn failure(&self, cause: impl std::fmt::Display) -> ClientError {
        ClientError(format!("usersd socket {}: {cause}", self.path.display()))
    }
}

impl UsersdClient for SocketClient {
    fn call(&self, request: &Request) -> Result<Response, ClientError> {
        let mut stream = UnixStream::connect(&self.path).map_err(|e| self.failure(e))?;
        stream
            .set_read_timeout(Some(READ_TIMEOUT))
            .map_err(|e| self.failure(e))?;
        let mut line = serde_json::to_string(request).map_err(|e| self.failure(e))?;
        line.push('\n');
        stream
            .write_all(line.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|e| self.failure(e))?;
        let mut answer = String::new();
        let read = BufReader::new(&stream)
            .read_line(&mut answer)
            .map_err(|e| self.failure(e))?;
        if read == 0 {
            return Err(self.failure("closed without a response"));
        }
        serde_json::from_str(&answer).map_err(|e| self.failure(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn round_trip<T: Serialize + for<'a> Deserialize<'a> + PartialEq + std::fmt::Debug>(value: T) {
        let json = serde_json::to_string(&value).unwrap();
        assert!(!json.contains('\n'));
        assert_eq!(serde_json::from_str::<T>(&json).unwrap(), value);
    }

    #[test]
    fn requests_round_trip() {
        round_trip(Request::Sync);
        round_trip(Request::Check);
        round_trip(Request::Id {
            name: "inwardtravel".into(),
            kind: AccountKind::User,
            assign: true,
        });
    }

    #[test]
    fn responses_round_trip() {
        let mut results = BTreeMap::new();
        results.insert("user-a.toml".to_string(), DeclarationResult::Applied);
        results.insert("user-b.toml".to_string(), DeclarationResult::Unchanged);
        results.insert(
            "group-c.toml".to_string(),
            DeclarationResult::Failed { reason: "x".into() },
        );
        round_trip(Response::Sync(SyncAnswer { results }));
        let mut verdicts = BTreeMap::new();
        verdicts.insert("user-a.toml".to_string(), CheckVerdict::Matches);
        verdicts.insert(
            "user-b.toml".to_string(),
            CheckVerdict::Drifted {
                what: "shell".into(),
            },
        );
        verdicts.insert("user-c.toml".to_string(), CheckVerdict::Missing);
        verdicts.insert(
            "user-d.toml".to_string(),
            CheckVerdict::Failed { reason: "r".into() },
        );
        round_trip(Response::Check(CheckAnswer { verdicts }));
        round_trip(Response::Id(IdAnswer::Id(1001)));
        round_trip(Response::Id(IdAnswer::NotAssigned));
        round_trip(Response::Id(IdAnswer::Failed { reason: "r".into() }));
        round_trip(Response::Error { reason: "r".into() });
    }

    #[test]
    fn declaration_file_names() {
        assert_eq!(
            declaration_file_name(AccountKind::User, "inwardtravel"),
            "user-inwardtravel.toml"
        );
        assert_eq!(
            declaration_file_name(AccountKind::Group, "ops"),
            "group-ops.toml"
        );
    }

    #[test]
    fn socket_client_returns_served_response() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let expected = Response::Id(IdAnswer::Id(42));
        let served = expected.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(request, Request::Check);
            writeln!(stream, "{}", serde_json::to_string(&served).unwrap()).unwrap();
        });
        let response = SocketClient::new(&path).call(&Request::Check).unwrap();
        server.join().unwrap();
        assert_eq!(response, expected);
    }

    #[test]
    fn missing_socket_error_names_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.sock");
        let error = SocketClient::new(&path).call(&Request::Sync).unwrap_err();
        assert!(error.to_string().contains(path.to_str().unwrap()));
    }
}
