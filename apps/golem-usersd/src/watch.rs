use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify, WatchDescriptor};

const CHANGE_EVENTS: AddWatchFlags = AddWatchFlags::IN_CLOSE_WRITE
    .union(AddWatchFlags::IN_CREATE)
    .union(AddWatchFlags::IN_DELETE)
    .union(AddWatchFlags::IN_MOVED_FROM)
    .union(AddWatchFlags::IN_MOVED_TO)
    .union(AddWatchFlags::IN_ATTRIB)
    .union(AddWatchFlags::IN_DELETE_SELF)
    .union(AddWatchFlags::IN_MOVE_SELF);

const REARM_RETRY: Duration = Duration::from_millis(200);

type RearmPause = Box<dyn Fn() + Send>;

pub struct Watcher {
    inotify: Inotify,
    directory: PathBuf,
    descriptor: WatchDescriptor,
    pause_before_rearm_retry: RearmPause,
}

impl Watcher {
    pub fn arm(directory: &Path) -> nix::Result<Self> {
        let inotify = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
        let descriptor = inotify.add_watch(directory, CHANGE_EVENTS)?;
        Ok(Self {
            inotify,
            directory: directory.to_path_buf(),
            descriptor,
            pause_before_rearm_retry: Box::new(|| std::thread::sleep(REARM_RETRY)),
        })
    }

    pub fn with_pause_before_rearm_retry(mut self, pause: impl Fn() + Send + 'static) -> Self {
        self.pause_before_rearm_retry = Box::new(pause);
        self
    }

    pub fn run(mut self, debounce: Duration, mut react: impl FnMut()) -> nix::Result<()> {
        loop {
            wait_for_readable(&self.inotify, PollTimeout::NONE)?;
            let mut lost = drain(&self.inotify, self.descriptor)?;
            while wait_for_readable(&self.inotify, timeout_of(debounce))? {
                lost |= drain(&self.inotify, self.descriptor)?;
            }
            if lost {
                self.rearm();
            }
            react();
        }
    }

    fn rearm(&mut self) {
        let _ = self.inotify.rm_watch(self.descriptor);
        let _ = drain(&self.inotify, self.descriptor);
        loop {
            match self.inotify.add_watch(&self.directory, CHANGE_EVENTS) {
                Ok(descriptor) => {
                    self.descriptor = descriptor;
                    return;
                }
                Err(_) => (self.pause_before_rearm_retry)(),
            }
        }
    }
}

fn timeout_of(duration: Duration) -> PollTimeout {
    PollTimeout::try_from(duration).unwrap_or(PollTimeout::MAX)
}

fn wait_for_readable(inotify: &Inotify, timeout: PollTimeout) -> nix::Result<bool> {
    let mut fds = [PollFd::new(inotify.as_fd(), PollFlags::POLLIN)];
    loop {
        match poll(&mut fds, timeout) {
            Ok(ready) => return Ok(ready > 0),
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(error),
        }
    }
}

fn drain(inotify: &Inotify, current: WatchDescriptor) -> nix::Result<bool> {
    let mut watch_lost = false;
    loop {
        match inotify.read_events() {
            Ok(events) => {
                watch_lost |= events.iter().any(|event| {
                    event.wd == current
                        && event.mask.intersects(
                            AddWatchFlags::IN_DELETE_SELF
                                | AddWatchFlags::IN_MOVE_SELF
                                | AddWatchFlags::IN_IGNORED,
                        )
                })
            }
            Err(nix::errno::Errno::EAGAIN) => return Ok(watch_lost),
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;

    const DEBOUNCE: Duration = Duration::from_millis(50);
    const QUIET: Duration = Duration::from_millis(150);
    const REACTION: Duration = Duration::from_secs(5);

    fn run_in_background(watcher: Watcher) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            watcher.run(DEBOUNCE, || {
                let _ = tx.send(());
            })
        });
        rx
    }

    fn wait_until_quiet(rx: &mpsc::Receiver<()>) {
        while rx.recv_timeout(QUIET).is_ok() {}
    }

    #[test]
    fn a_file_change_triggers_one_reaction_after_the_debounce() {
        let directory = tempfile::tempdir().unwrap();
        let rx = run_in_background(Watcher::arm(directory.path()).unwrap());
        for round in 0..3 {
            std::fs::write(directory.path().join("user-a.toml"), format!("{round}")).unwrap();
        }
        rx.recv_timeout(REACTION).unwrap();
        assert!(rx.recv_timeout(QUIET).is_err());
    }

    #[test]
    fn a_change_made_after_arming_but_before_running_is_not_missed() {
        let directory = tempfile::tempdir().unwrap();
        let watcher = Watcher::arm(directory.path()).unwrap();
        std::fs::write(directory.path().join("user-a.toml"), "x").unwrap();
        let rx = run_in_background(watcher);
        rx.recv_timeout(REACTION).unwrap();
    }

    #[test]
    fn a_removed_and_recreated_directory_is_watched_again() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("users.d");
        std::fs::create_dir(&directory).unwrap();
        let (retrying_tx, retrying) = mpsc::channel();
        let watcher = Watcher::arm(&directory)
            .unwrap()
            .with_pause_before_rearm_retry(move || {
                let _ = retrying_tx.send(());
                thread::sleep(Duration::from_millis(1));
            });
        let rx = run_in_background(watcher);
        std::fs::remove_dir_all(&directory).unwrap();
        retrying.recv_timeout(REACTION).unwrap();
        std::fs::create_dir(&directory).unwrap();
        rx.recv_timeout(REACTION).unwrap();
        wait_until_quiet(&rx);
        std::fs::write(directory.join("user-a.toml"), "x").unwrap();
        rx.recv_timeout(REACTION).unwrap();
    }

    #[test]
    fn a_directory_renamed_away_and_replaced_causes_one_reaction_only() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("users.d");
        std::fs::create_dir(&directory).unwrap();
        let rx = run_in_background(Watcher::arm(&directory).unwrap());
        std::fs::rename(&directory, root.path().join("users.d.old")).unwrap();
        std::fs::create_dir(&directory).unwrap();
        rx.recv_timeout(REACTION).unwrap();
        assert!(rx.recv_timeout(QUIET).is_err());
    }
}
