use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

// `GOLEMCTL_SSH` is not read here — each test passes its fake ssh
// explicitly — but the picked loopback port is a shared resource, so
// spawning one at a time keeps two tests from racing for the same one.
static ONE_SPAWN_AT_A_TIME: Mutex<()> = Mutex::new(());

pub fn one_spawn_at_a_time() -> MutexGuard<'static, ()> {
    ONE_SPAWN_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn fake_program(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}
