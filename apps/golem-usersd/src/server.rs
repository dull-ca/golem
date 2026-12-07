use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use usersd_wire::{Request, Response};

use crate::Usersd;

const SOCKET_MODE: u32 = 0o600;
const LONGEST_REQUEST_BYTES: u64 = 1 << 20;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(10);

pub fn bind(path: &Path) -> std::io::Result<UnixListener> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let staging = staging_directory_beside(path);
    match std::fs::remove_dir_all(&staging) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::DirBuilder::new().mode(0o700).create(&staging)?;
    let staged = staging.join("socket");
    let moved = bind_and_publish(&staged, path);
    let _ = std::fs::remove_dir_all(&staging);
    moved
}

fn staging_directory_beside(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".staging-{}", std::process::id()));
    path.with_file_name(name)
}

fn bind_and_publish(staged: &Path, path: &Path) -> std::io::Result<UnixListener> {
    let listener = UnixListener::bind(staged)?;
    std::fs::set_permissions(staged, std::fs::Permissions::from_mode(SOCKET_MODE))?;
    std::fs::rename(staged, path)?;
    Ok(listener)
}

pub fn serve(listener: UnixListener, usersd: Arc<Usersd>) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let usersd = Arc::clone(&usersd);
                thread::spawn(move || {
                    if let Err(error) = handle(stream, &usersd) {
                        eprintln!("golem-usersd: connection failed: {error}");
                    }
                });
            }
            Err(error) => eprintln!("golem-usersd: accept failed: {error}"),
        }
    }
}

fn handle(mut stream: UnixStream, usersd: &Usersd) -> std::io::Result<()> {
    stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT))?;
    let mut line = String::new();
    BufReader::new((&stream).take(LONGEST_REQUEST_BYTES)).read_line(&mut line)?;
    let response = match serde_json::from_str::<Request>(&line) {
        Ok(request) => answer(usersd, request),
        Err(error) => Response::Error {
            reason: format!("unreadable request: {error}"),
        },
    };
    let mut reply = serde_json::to_string(&response).map_err(std::io::Error::other)?;
    reply.push('\n');
    stream.write_all(reply.as_bytes())?;
    stream.flush()
}

fn answer(usersd: &Usersd, request: Request) -> Response {
    match request {
        Request::Sync => Response::Sync(usersd.sync()),
        Request::Check => Response::Check(usersd.check()),
        Request::Id { name, kind, assign } => Response::Id(usersd.id(kind, &name, assign)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeHost;
    use usersd_wire::{AccountKind, IdAnswer, SocketClient, UsersdClient};

    fn running_server(root: &Path) -> SocketClient {
        let declarations = root.join("users.d");
        std::fs::create_dir(&declarations).unwrap();
        let socket = root.join("usersd.sock");
        let owner = nix::unistd::getuid().as_raw();
        let usersd = Arc::new(
            Usersd::new(&declarations, root.join("state"), Arc::new(FakeHost::new()))
                .with_declaration_owner(owner),
        );
        let listener = bind(&socket).unwrap();
        thread::spawn(move || serve(listener, usersd));
        SocketClient::new(socket)
    }

    #[test]
    fn answers_sync_check_and_id() {
        let root = tempfile::tempdir().unwrap();
        let client = running_server(root.path());
        assert!(matches!(client.call(&Request::Sync), Ok(Response::Sync(_))));
        assert!(matches!(
            client.call(&Request::Check),
            Ok(Response::Check(_))
        ));
        let id = client.call(&Request::Id {
            name: "nobody-here".into(),
            kind: AccountKind::User,
            assign: false,
        });
        assert_eq!(id, Ok(Response::Id(IdAnswer::NotAssigned)));
    }

    #[test]
    fn socket_file_is_private_to_its_owner() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("usersd.sock");
        bind(&socket).unwrap();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_leftover_staging_directory_does_not_block_binding() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("usersd.sock");
        let leftover = staging_directory_beside(&socket);
        std::fs::create_dir(&leftover).unwrap();
        std::fs::write(leftover.join("socket"), b"left over").unwrap();
        let _listener = bind(&socket).unwrap();
        assert!(UnixStream::connect(&socket).is_ok());
    }

    #[test]
    fn stale_socket_file_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("usersd.sock");
        std::fs::write(&socket, b"left over").unwrap();
        let _listener = bind(&socket).unwrap();
        assert!(UnixStream::connect(&socket).is_ok());
    }

    #[test]
    fn garbage_request_gets_an_error_response() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("usersd.sock");
        let listener = bind(&socket).unwrap();
        let usersd = Arc::new(Usersd::new(
            root.path(),
            root.path().join("state"),
            Arc::new(FakeHost::new()),
        ));
        thread::spawn(move || serve(listener, usersd));
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream.write_all(b"not json\n").unwrap();
        let mut reply = String::new();
        BufReader::new(&stream).read_line(&mut reply).unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&reply),
            Ok(Response::Error { .. })
        ));
    }
}
