//! Single-flight background work: at most one process does a piece of work at a time, and a request that comes while
//! it runs is folded into one more run of that process instead of starting another (contributing: hook pile-ups). The
//! git hooks' `mascc check --all --warn --quiet --coalesce` uses it, one per target branch: before, each commit, merge
//! and rebase started a full check of every open work, and under load 20 or more ran at once, each taking seconds.
//!
//! Two files in a directory: `<name>.lock`, which the process doing the work holds (`flock`: a process that dies lets
//! it go), and `<name>.again`, a request. A caller first writes the request, then tries the lock: without it, it
//! returns at once (the holder sees the request). The holder takes the request and runs, as long as there is one; it
//! lets the lock go and looks once more, since a request written just before that was not seen by it, and its writer
//! did not get the lock. So no request is lost and no two runs overlap. Each run is logged in `<name>.log` (start and
//! end, wall-clock ms, and the pid), cut when it grows past [`LOG_LIMIT`].

use std::io::Write;
use std::path::{Path, PathBuf};

use mascc_stig_git::clone::background::Flock;

/// The log's size past which it starts again empty.
pub const LOG_LIMIT: u64 = 256 * 1024;

pub struct Coalesce {
    lock: PathBuf,
    again: PathBuf,
    log: PathBuf,
}

impl Coalesce {
    /// The work `name` (file-name safe: other characters become `_`) in `dir` (made if missing).
    pub fn new(dir: &Path, name: &str) -> Coalesce {
        let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect();
        let _ = std::fs::create_dir_all(dir);
        Coalesce { lock: dir.join(format!("{safe}.lock")), again: dir.join(format!("{safe}.again")), log: dir.join(format!("{safe}.log")) }
    }

    /// Ask for a run of `f`, and do it here unless another process does it: Some(the last run's result) when this
    /// process ran it (once or more), None when the process that holds the lock will. `note` goes with the request
    /// (the check: the directory it was asked from); each run gets the note of the newest request it serves, which
    /// may be another process's. If the request can't be written or the lock can't be opened (no directory, no
    /// permission), `f` runs here, unguarded, with `note`: the work is never skipped for mascc's own bookkeeping.
    pub fn run<T>(&self, note: &str, mut f: impl FnMut(&str) -> T) -> Option<T> {
        let lockable = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&self.lock).is_ok();
        if !lockable || !self.request(note) {
            return Some(f(note));
        }
        let mut last = None;
        loop {
            let Some(held) = Flock::try_take(&self.lock) else { return last };
            while let Some(n) = self.take() {
                let start = mascc_stig_core::clock::wall_ms();
                last = Some(f(if n.is_empty() { note } else { &n }));
                self.logged(start, mascc_stig_core::clock::wall_ms());
            }
            drop(held);
            if !self.again.exists() {
                return last;
            }
        }
    }

    /// Write the request whole (a temporary file renamed into place: the holder never reads half a note).
    fn request(&self, note: &str) -> bool {
        let tmp = self.again.with_extension(format!("again.{}", unique()));
        std::fs::write(&tmp, note).is_ok() && std::fs::rename(&tmp, &self.again).is_ok()
    }

    /// Take the request, if there is one: its note. Renamed away first, so a request written meanwhile is a new one.
    fn take(&self) -> Option<String> {
        let taken = self.again.with_extension(format!("taken.{}", unique()));
        std::fs::rename(&self.again, &taken).ok()?;
        let note = std::fs::read_to_string(&taken).unwrap_or_default();
        let _ = std::fs::remove_file(&taken);
        Some(note)
    }

    /// Whether a process holds the lock now.
    pub fn running(&self) -> bool {
        Flock::try_take(&self.lock).is_none()
    }

    fn logged(&self, start: i64, end: i64) {
        if std::fs::metadata(&self.log).is_ok_and(|m| m.len() > LOG_LIMIT) {
            let _ = std::fs::remove_file(&self.log);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.log) {
            let _ = writeln!(f, "{start} {end} {}", std::process::id());
        }
    }
}

/// A name no other process or thread uses now: the pid and a counter.
fn unique() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// The runs a [`Coalesce`] log records: (start, end, pid), oldest first.
pub fn runs(log: &Path) -> Vec<(i64, i64, u32)> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.parse().ok()?, w.next()?.parse().ok()?, w.next()?.parse().ok()?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn a_request_while_one_runs_is_one_more_run_of_that_one() {
        let d = tempfile::tempdir().unwrap();
        let c = Coalesce::new(d.path(), "check-main");
        let mut n = 0;
        let mut notes = vec![];
        let r = c.run("/w/a", |note| {
            n += 1;
            notes.push(note.to_string());
            if n == 1 {
                // Two requests while it runs (another process's: the lock is held, so they only leave the request).
                let other = Coalesce::new(d.path(), "check-main");
                assert_eq!(other.run("/w/b", |_| unreachable!("a second run at once")), None::<()>);
                assert_eq!(other.run("/w/c", |_| unreachable!("a second run at once")), None::<()>);
            }
            n
        });
        assert_eq!(r, Some(2), "the two requests made one more run");
        assert_eq!(notes, ["/w/a", "/w/c"], "each run has the newest request's note");
        assert!(!c.running());
        assert!(!d.path().join("check-main.again").exists());
        assert_eq!(runs(&d.path().join("check-main.log")).len(), 2);
    }

    #[test]
    fn without_its_files_the_work_still_runs() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("not-a-dir");
        std::fs::write(&file, "").unwrap();
        assert_eq!(Coalesce::new(&file, "check-main").run("n", |n| n.len()), Some(1));
    }

    #[test]
    fn concurrent_requests_never_overlap_and_the_last_one_is_served() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        let inside = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let runs_n = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (dir, inside, most, runs_n) = (dir.clone(), inside.clone(), most.clone(), runs_n.clone());
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        Coalesce::new(&dir, "w/x").run("", |_| {
                            let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                            most.fetch_max(now, Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(2));
                            inside.fetch_sub(1, Ordering::SeqCst);
                            runs_n.fetch_add(1, Ordering::SeqCst);
                        });
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(most.load(Ordering::SeqCst), 1, "never two runs at once");
        assert!(runs_n.load(Ordering::SeqCst) >= 1);
        assert!(!dir.join("w_x.again").exists(), "every request was served");
    }
}
