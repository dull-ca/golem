use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

mod account_name;
#[cfg(feature = "testing")]
pub mod testing;

pub use account_name::{validate_account_name, InvalidAccountName, LONGEST_ACCOUNT_NAME};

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
