//! A clone's background process: the network half of the hook (a hook never waits for the
//! network). The hook only writes a request file and returns; one process per clone (`mascc workspace publish
//! --background`) does the pushes and fetches, one at a time:
//!
//! - **publish** (`<git dir>/mascc-publish.request`): after a recorded write. The process pushes the clone's state
//!   (see [`super::wip`]) at most once per `workspaces.publish_interval`: a request that comes inside the interval is
//!   served when it ends, and every request that came meanwhile is served by that one push. So a write is published
//!   within the interval plus the time of one push, and never forgotten.
//! - **fetch** (`<git dir>/mascc-fetch.request`): when the coordinator's target is ahead of the clone's copy of it. The
//!   process fetches the target into the clone, at most once per interval. The hook reads the clone's copy as the last
//!   fetch left it.
//!
//! A request is a file holding the time it was made (wall-clock ms). It is served when a push (or fetch) started at
//! or after that time; what a push started is recorded (`<git dir>/mascc-wip`, `<git dir>/mascc-fetch.done`). The
//! process holds `<git dir>/mascc-background.lock` while it runs; the hook starts one only when no process holds it.
//! When it has nothing to do for a while, it lets the lock go, looks once more for a request that came meanwhile, and
//! ends. Publishing itself holds `<git dir>/mascc-publish.lock`, so a push the background process makes and one a
//! command makes (a landing, the end of a turn: they publish before they go on, and wait for it) never cross.

use std::fs;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What the background process does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Publish,
    Fetch,
}

impl Job {
    fn file(self) -> &'static str {
        match self {
            Job::Publish => "mascc-publish.request",
            Job::Fetch => "mascc-fetch.request",
        }
    }
}

const LOCK: &str = "mascc-background.lock";
const FETCH_DONE: &str = "mascc-fetch.done";

/// A held `flock` on a file, released when dropped.
///
/// Released with `LOCK_UN`, not by closing the file: an flock belongs to the open file description, and a child being
/// started on another thread of this process (a git command) shares that description from its fork until its exec
/// closes it. Closing our descriptor alone left the lock held until then, so the next holder (the next background
/// process, a waiting publish, a coalesced check) was refused or kept waiting. `LOCK_UN` releases it for every
/// descriptor of the description at once. The same goes for the brief take of a probe ([`running`]).
pub struct Flock(fs::File);

impl Drop for Flock {
    fn drop(&mut self) {
        // SAFETY: flock on a descriptor we own.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl Flock {
    /// Take it if no other process holds it.
    pub fn try_take(path: &Path) -> Option<Flock> {
        let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).ok()?;
        // SAFETY: flock on an open file descriptor.
        let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        (r == 0).then_some(Flock(f))
    }

    /// Take it, waiting up to `wait` for another holder.
    pub fn take(path: &Path, wait: Duration) -> Option<Flock> {
        let until = Instant::now() + wait;
        loop {
            if let Some(l) = Flock::try_take(path) {
                return Some(l);
            }
            if Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn read_ms(path: &Path) -> i64 {
    fs::read_to_string(path).ok().and_then(|t| t.split_whitespace().next().and_then(|v| v.parse().ok())).unwrap_or(0)
}

fn write_atomic(path: &Path, text: &str) {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if fs::write(&tmp, text).is_ok() && fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// The request for `job`: when it was made (0: never), and what it carries (the fetch's target).
pub fn request_of(git_dir: &Path, job: Job) -> (i64, String) {
    let t = fs::read_to_string(git_dir.join(job.file())).unwrap_or_default();
    let mut it = t.split_whitespace();
    (it.next().and_then(|v| v.parse().ok()).unwrap_or(0), it.next().unwrap_or_default().to_string())
}

/// Record a request (the hook's whole share of the work). `arg`: what the job needs (the fetch's target).
pub fn request(git_dir: &Path, job: Job, arg: &str) {
    write_atomic(&git_dir.join(job.file()), &format!("{} {arg}\n", mascc_stig_core::clock::wall_ms()));
}

/// When the last fetch started (wall-clock ms; 0: never).
pub fn fetch_started(git_dir: &Path) -> i64 {
    read_ms(&git_dir.join(FETCH_DONE))
}

/// Record that a fetch starts now.
pub fn fetch_starts(git_dir: &Path, at_ms: i64) {
    write_atomic(&git_dir.join(FETCH_DONE), &format!("{at_ms}\n"));
}

/// Whether a request for `job` is waiting: made at or after the last push (or fetch) that started.
pub fn pending(git_dir: &Path, job: Job) -> bool {
    let (at, _) = request_of(git_dir, job);
    if at == 0 {
        return false;
    }
    let served = match job {
        Job::Publish => super::wip::last_checked(git_dir),
        Job::Fetch => fetch_started(git_dir),
    };
    at >= served
}

/// Whether a background process runs for the clone whose git dir is `git_dir`.
pub fn running(git_dir: &Path) -> bool {
    Flock::try_take(&git_dir.join(LOCK)).is_none()
}

/// The background process's lock (None: another process has it).
pub fn take_lock(git_dir: &Path) -> Option<Flock> {
    Flock::try_take(&git_dir.join(LOCK))
}

/// The program that serves requests: this executable when it is the mascc binary (a library caller has none).
pub fn program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    (exe.file_name().and_then(|n| n.to_str()) == Some("mascc")).then_some(exe)
}

/// Start the background process in the clone at `root` unless one runs. false: none could be started (this process is
/// not the mascc binary, or the spawn failed): the caller does the work itself.
pub fn ensure(root: &str, git_dir: &Path) -> bool {
    let Some(exe) = program() else { return false };
    if running(git_dir) {
        return true;
    }
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["workspace", "publish", "--background"])
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    crate::child::stdio_only(&mut cmd).spawn().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_pending_until_a_fetch_starts_after_it() {
        let d = tempfile::tempdir().unwrap();
        assert!(!pending(d.path(), Job::Fetch), "no request");
        request(d.path(), Job::Fetch, "main");
        assert_eq!(request_of(d.path(), Job::Fetch).1, "main");
        assert!(pending(d.path(), Job::Fetch));
        fetch_starts(d.path(), mascc_stig_core::clock::wall_ms() + 1);
        assert!(!pending(d.path(), Job::Fetch));
    }

    #[test]
    fn a_forked_child_does_not_keep_a_dropped_lock() {
        let d = tempfile::tempdir().unwrap();
        let lock = d.path().join(LOCK);
        let held = Flock::try_take(&lock).unwrap();
        // A child forked while the lock is held: it has a copy of the descriptor (as a child between its fork and its
        // exec has), and keeps it until it is told to end.
        let mut pipe = [0; 2];
        // SAFETY: pipe into a two-element array.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        // SAFETY: the child only calls async-signal-safe functions (close, read, _exit).
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let mut b = [0u8; 1];
            unsafe {
                libc::close(pipe[1]);
                libc::read(pipe[0], b.as_mut_ptr().cast(), 1);
                libc::_exit(0);
            }
        }
        // SAFETY: closing our copy of the read end.
        unsafe { libc::close(pipe[0]) };
        drop(held);
        let taken = Flock::try_take(&lock).is_some();
        // SAFETY: closing the write end ends the child's read; wait for it.
        unsafe {
            libc::close(pipe[1]);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
        assert!(taken, "the child's copy of the descriptor kept the lock held after the holder dropped it");
    }

    #[test]
    fn the_lock_is_one_holder_at_a_time() {
        let d = tempfile::tempdir().unwrap();
        let lock = d.path().join(LOCK);
        let held = Flock::take(&lock, Duration::from_secs(5)).unwrap();
        assert!(running(d.path()));
        assert!(take_lock(d.path()).is_none());
        drop(held);
        assert!(Flock::take(&lock, Duration::from_secs(5)).is_some());
    }
}
