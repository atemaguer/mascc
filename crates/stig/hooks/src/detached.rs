//! The detached mascc processes (spec/daemon.md "Detached processes"): a clone's background publisher (`mascc
//! workspace publish --background`, or its forwarding process when it is joined to another machine), the automation
//! runner (`mascc daemon --txn`) and the outer level's fetch (`mascc daemon --branches`). The hook starts them in a
//! process group of their own, so that they outlive it; nothing waits for them.
//!
//! Each one registers itself (`<state dir>/procs/<pid>.json`: what it is, where it runs, since when), so that `mascc
//! status` lists them, and holds a lifeline ([`Detached::gone`]): the directories and files it works for (its
//! workspace's git directory, the repository, the store), as they were when it started. It looks at them every few
//! seconds and exits when one is gone or replaced by another (a worktree removed and made again at the same path:
//! another file, though Linux may give it the same inode; see `mascc_stig_core::fsid`), instead of serving a workspace that no longer exists (a publisher ran for 1 day 22 hours after its
//! worktree was removed). The registration goes when it ends; one of a process that was killed is dropped by the
//! next listing.

use mascc_stig_core::fsid::{self, FileId};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// How often a detached process looks at its lifeline.
pub const EVERY: Duration = Duration::from_secs(2);

/// How long a publisher or forwarder may keep running once what it works for is gone, before its lifeline thread
/// ends it ([`Detached::exit_when_gone`]).
pub const GRACE: Duration = Duration::from_secs(10);

/// The registrations' directory in a state directory.
pub fn procs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("procs")
}

/// A path's identity (None: it doesn't exist).
fn identity(p: &Path) -> Option<FileId> {
    fsid::path(p)
}

fn alive(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    // SAFETY: kill(2) with signal 0 only checks that the process exists.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Look now at what is watched: why it is gone, if it is.
fn check(watch: &[(PathBuf, FileId)]) -> Option<String> {
    for (p, was) in watch {
        match identity(p) {
            None => return Some(format!("{} is gone", p.display())),
            Some(now) if !now.same(was) => return Some(format!("{} was replaced by another", p.display())),
            _ => {}
        }
    }
    None
}

/// This process, registered and watching what it works for.
pub struct Detached {
    file: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    watch: Vec<(PathBuf, FileId)>,
    last: Instant,
    every: Duration,
    gone: Option<String>,
    /// Set when it ends (unregistered or dropped): its watchdog, if any, stands down.
    ended: Arc<AtomicBool>,
}

impl Detached {
    /// Register this process as `kind` in `data_dir` (None: not registered, only watching), watching `paths` as they
    /// are now (a path that doesn't exist now is not watched).
    pub fn start(data_dir: Option<&Path>, kind: &str, paths: &[&Path]) -> Detached {
        let watch: Vec<(PathBuf, FileId)> = paths.iter().filter_map(|p| Some((p.to_path_buf(), identity(p)?))).collect();
        let file = data_dir.and_then(|d| {
            let dir = procs_dir(d);
            std::fs::create_dir_all(&dir).ok()?;
            let f = dir.join(format!("{}.json", std::process::id()));
            let me = json!({
                "pid": std::process::id(),
                "kind": kind,
                "args": std::env::args().skip(1).collect::<Vec<_>>(),
                "cwd": std::env::current_dir().ok().map(|c| c.to_string_lossy().into_owned()),
                "started": mascc_stig_core::clock::wall_ms(),
                "watching": watch.iter().map(|(p, _)| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            });
            std::fs::write(&f, format!("{me}\n")).ok()?;
            Some(f)
        });
        Detached { file, data_dir: data_dir.map(Path::to_path_buf), watch, last: Instant::now(), every: EVERY, gone: None, ended: Arc::new(AtomicBool::new(false)) }
    }

    /// Exit the process when what it works for has been gone for `grace`, wherever the process is then: a call that
    /// never returns (a coordinator or gateway that keeps the connection and never answers, a hung git) must not keep
    /// it alive, as it did 8 publishers for days after their clones were removed. The process's own loop looks at the
    /// lifeline too and normally ends first; this thread is the backstop. Only for a process that may stop anywhere
    /// (a publisher, a forwarder): not for one that removes what it watches as part of its work.
    pub fn exit_when_gone(&self, grace: Duration) {
        self.watchdog(grace, || {
            // Started by a hook in a process group of its own: the group goes too (a git push it waits for, and that
            // push's remote helper, may be what hangs). SIGKILL: no handler of this process runs any more.
            // SAFETY: getpgrp/getpid have no preconditions; kill(0, ..) signals this process's own group.
            unsafe {
                if libc::getpgrp() == libc::getpid() {
                    libc::kill(0, libc::SIGKILL);
                }
            }
            std::process::exit(0);
        });
    }

    /// The lifeline thread: `then` once what it works for has been gone for `grace` (unless it ended meanwhile).
    fn watchdog(&self, grace: Duration, then: impl FnOnce() + Send + 'static) {
        let watch = self.watch.clone();
        let (file, data_dir, ended, every) = (self.file.clone(), self.data_dir.clone(), self.ended.clone(), self.every);
        let spawned = std::thread::Builder::new().name("lifeline".into()).spawn(move || {
            let why = loop {
                std::thread::sleep(every);
                if ended.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(why) = check(&watch) {
                    break why;
                }
            };
            std::thread::sleep(grace);
            if ended.load(Ordering::Relaxed) {
                return;
            }
            if let Some(d) = data_dir.as_deref().filter(|d| d.is_dir()) {
                mascc_stig_core::home::log_error(Some(d), &format!("mascc (pid {}): still running {} s after {why}: exiting", std::process::id(), grace.as_secs()));
            }
            if let Some(f) = file {
                let _ = std::fs::remove_file(f);
            }
            then();
        });
        if let Err(e) = spawned {
            if let Some(d) = self.data_dir.as_deref() {
                mascc_stig_core::home::log_error(Some(d), &format!("mascc (pid {}): no lifeline thread: {e}", std::process::id()));
            }
        }
    }

    /// What it works for is gone (a watched path missing, or another one at its place): why, once that is so. Looks
    /// at most every [`EVERY`]; the first time it finds one gone it says so in the state directory's errors.log (if
    /// that directory is still there).
    pub fn gone(&mut self) -> Option<&str> {
        if self.gone.is_none() && self.last.elapsed() >= self.every {
            self.last = Instant::now();
            self.gone = check(&self.watch);
            if let Some(why) = &self.gone {
                if let Some(d) = self.data_dir.as_deref().filter(|d| d.is_dir()) {
                    mascc_stig_core::home::log_error(Some(d), &format!("mascc (pid {}): exiting: {why}", std::process::id()));
                }
            }
        }
        self.gone.as_deref()
    }

    /// Sleep `d`, waking to look at the lifeline: false when what it works for is gone (the caller ends).
    pub fn sleep(&mut self, d: Duration) -> bool {
        let until = Instant::now() + d;
        loop {
            if self.gone().is_some() {
                return false;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(self.every));
        }
    }
}

impl Detached {
    /// Unregister now (before an exit that runs no destructors).
    pub fn end(&mut self) {
        self.ended.store(true, Ordering::Relaxed);
        if let Some(f) = self.file.take() {
            let _ = std::fs::remove_file(f);
        }
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        self.end();
    }
}

/// The detached processes registered in `data_dir` that still run (`mascc status`), oldest first; the registrations
/// of the ones that don't are removed.
pub fn list(data_dir: &Path) -> Vec<Value> {
    let Ok(rd) = std::fs::read_dir(procs_dir(data_dir)) else { return vec![] };
    let mut out: Vec<Value> = vec![];
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let v: Option<Value> = std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str(&t).ok());
        match v {
            Some(v) if v["pid"].as_i64().is_some_and(alive) => out.push(v),
            _ => {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    out.sort_by_key(|v| (v["started"].as_i64().unwrap_or(0), v["pid"].as_i64().unwrap_or(0)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_while_it_runs_and_gone_when_what_it_watches_is() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let mut me = Detached::start(Some(d.path()), "test", &[&ws]);
        me.every = Duration::ZERO;
        let listed = list(d.path());
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0]["kind"].as_str(), listed[0]["pid"].as_u64()), (Some("test"), Some(u64::from(std::process::id()))));
        assert!(me.gone().is_none());
        // Removed and made again at the same path: another directory (on Linux, often with the same inode). Where the
        // filesystem can't tell (see fsid), removed only.
        std::fs::remove_dir(&ws).unwrap();
        if fsid::tells_rebirth(d.path()) {
            std::fs::create_dir(&ws).unwrap();
        } else {
            eprintln!("this filesystem doesn't tell a directory made again from the one that was there: removed only");
        }
        let why = me.gone().map(str::to_string);
        assert!(why.as_deref().is_some_and(|w| w.contains("ws")), "{why:?}");
        assert!(!me.sleep(Duration::from_secs(60)), "it doesn't sleep on");
        drop(me);
        assert!(list(d.path()).is_empty(), "unregistered when it ends");
    }

    #[test]
    fn the_lifeline_thread_acts_when_what_it_watches_stays_gone_and_not_after_it_ended() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let mut first = Detached::start(Some(d.path()), "test", &[&a]);
        first.every = Duration::from_millis(10);
        let (tx, rx) = std::sync::mpsc::channel();
        first.watchdog(Duration::from_millis(50), move || tx.send(()).unwrap());
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "nothing while it is there");
        std::fs::remove_dir(&a).unwrap();
        rx.recv_timeout(Duration::from_secs(10)).expect("it acts once a is gone");
        assert!(list(d.path()).is_empty(), "unregistered before it acts");
        // Ended (the process's own loop saw it first): it stands down.
        let mut second = Detached::start(None, "test", &[&b]);
        second.every = Duration::from_millis(10);
        let (tx, rx) = std::sync::mpsc::channel();
        second.watchdog(Duration::from_millis(200), move || tx.send(()).unwrap());
        std::fs::remove_dir(&b).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        drop(second);
        assert!(rx.recv_timeout(Duration::from_millis(600)).is_err(), "no action after it ended");
        drop(first);
    }

    #[test]
    fn a_registration_whose_process_is_gone_is_dropped() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(procs_dir(d.path())).unwrap();
        let stale = procs_dir(d.path()).join("999999999.json");
        std::fs::write(&stale, json!({ "pid": 999_999_999, "kind": "publish" }).to_string()).unwrap();
        assert!(list(d.path()).is_empty());
        assert!(!stale.exists());
    }
}
