//! Land for the `git-worktree` kind: the target is a branch of the coordinator's clone
//! (`refs/heads/<name>`). The swap is `update-ref <new> <expected>`; in the worktree that has the branch checked out,
//! the files the landing changes follow in its index and working tree, and its other uncommitted files are left
//! alone (see [`LocalTarget::swap`]); a git lock that another process holds is waited for, briefly ([`LOCK_WAIT`]).
//!
//! The landing (mascc-stig-check `land`) reads the tip it validates against and builds the candidate on from
//! [`Target::tip`], and moves the target only with [`Target::swap`]. So does everything that must see the same tip as
//! the landing: the snapshot of a check, `mascc check`'s candidate, the automatic landing, and `mascc serve`'s
//! `commit` with `expect`.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mascc_stig_core::workspace::{Swap, Target};

use crate::git::{git, rev_parse};
use crate::gitinfo::{find_repo, read_head};

use super::list_worktrees;

/// How long the local target waits for another git process's lock (spec/cli.md, `mascc land`).
pub const LOCK_WAIT: Duration = Duration::from_secs(2);

/// A branch of the clone at `repo`.
pub struct LocalTarget {
    cwd: String,
    common_dir: Option<PathBuf>,
    name: String,
    wait: Duration,
    holder: OnceCell<Option<String>>,
    /// Where mascc's landings into it take turns (None: the repository's state directory, when it has one).
    turns: Option<PathBuf>,
}

impl LocalTarget {
    pub fn new(repo: &Path, name: &str) -> Self {
        let common_dir = find_repo(repo).map(|r| r.common_dir);
        LocalTarget { cwd: repo.to_string_lossy().into_owned(), common_dir, name: name.to_string(), wait: LOCK_WAIT, holder: OnceCell::new(), turns: None }
    }

    /// The same target, its landings taking turns on a lock file in `dir` (tests: no state directory).
    pub fn turns_in(mut self, dir: &Path) -> Self {
        self.turns = Some(dir.to_path_buf());
        self
    }

    /// The same target, waiting at most `wait` for a lock.
    pub fn waiting(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    /// The worktree that has the target checked out, if any.
    fn holder(&self) -> Option<String> {
        self.holder
            .get_or_init(|| {
                let roots = self.common_dir.as_ref().map(list_worktrees).unwrap_or_default();
                roots.iter().find_map(|root| {
                    let repo = find_repo(root)?;
                    (read_head(&repo).branch.as_deref() == Some(self.name.as_str())).then(|| root.to_string_lossy().into_owned())
                })
            })
            .clone()
    }
}

impl Target for LocalTarget {
    fn name(&self) -> &str {
        &self.name
    }

    fn tip(&self) -> Option<String> {
        rev_parse(&self.cwd, &format!("refs/heads/{}", self.name))
    }

    /// The checkout that has the target checked out moved as a fast-forward merge would have moved it: its post-merge
    /// hook runs, as `git merge` runs it (mascc's own post-merge hook queues warnings for the agents the change
    /// concerns), once the landing is recorded, so that what the hook finds is the landing mascc recorded.
    fn landed(&self) {
        if let Some(h) = self.holder() {
            run_post_merge(&h);
        }
    }

    fn swap(&self, expected: &str, new: &str) -> Swap {
        // `update-ref <new> <old>` is atomic. In the worktree that has the target checked out, the checkout follows: the
        // files the landing changes are moved from the expected tip to the new one in its index and working tree
        // first (a two-way `read-tree -m -u`, which leaves every other file, staged or not, as it is and refuses to
        // overwrite an uncommitted change), then the ref is swapped, and the checkout is moved back if the swap fails.
        // mascc's own landings into the target take turns (a file lock), so that one landing never moves the checkout
        // while another's swap is between its two steps (else an embedder saw the checkout's index left out of
        // step with its files).
        let holder = self.holder();
        let refname = format!("refs/heads/{}", self.name);
        let once = || {
            retry_on_lock(self.wait, || {
                if self.tip().as_deref() != Some(expected) {
                    return Err(RetryError::Other("target moved".into()));
                }
                let Some(h) = &holder else {
                    return git(&self.cwd, &["update-ref", &refname, new, expected]).map(|_| ()).map_err(|e| RetryError::Other(e.message));
                };
                let in_the_way = in_the_way(h, expected, new);
                if !in_the_way.is_empty() {
                    return Err(RetryError::Dirty(in_the_way));
                }
                let _ = git(h, &["update-index", "-q", "--refresh"]);
                git(h, &["read-tree", "-m", "-u", expected, new]).map_err(|e| RetryError::Other(e.message))?;
                if let Err(e) = git(h, &["update-ref", &refname, new, expected]) {
                    let _ = git(h, &["read-tree", "-m", "-u", new, expected]);
                    return Err(RetryError::Other(e.message));
                }
                Ok(())
            })
        };
        let swapped = match (&holder, self.turn_lock()) {
            (Some(_), Some(lock)) => {
                match crate::lock::with_file_lock(&lock, TURN_WAIT, once) {
                    Ok(r) => r,
                    Err(_) => Err(RetryError::Locked(lock.to_string_lossy().into_owned())),
                }
            }
            _ => once(),
        };
        let Err(e) = swapped else { return Swap::Done };
        let tip = self.tip();
        if tip.as_deref() != Some(expected) {
            return Swap::Elsewhere { tip };
        }
        match e {
            RetryError::Locked(lock) => Swap::Locked { lock, waited: self.wait, at: holder },
            RetryError::Dirty(files) => Swap::Failed {
                error: format!(
                    "uncommitted changes there to {} would be overwritten (commit them there, or move them aside, then land again)",
                    files.join(", ")
                ),
                at: holder,
            },
            RetryError::Other(error) => Swap::Failed { error, at: holder },
        }
    }
}

/// Run the post-merge hook of the checkout `h` (its `hooks/post-merge`, as `git rev-parse --git-path` resolves it, so
/// `core.hooksPath` counts), with git's argument for a merge that is not a squash (`0`), from the checkout's root, as
/// `git merge` does after a fast-forward. Its output goes nowhere; its failure changes nothing (git's doesn't either).
fn run_post_merge(h: &str) {
    let Ok(rel) = git(h, &["rev-parse", "--git-path", "hooks/post-merge"]) else { return };
    let path = Path::new(h).join(rel.trim());
    let runnable = std::fs::metadata(&path).is_ok_and(|m| {
        use std::os::unix::fs::PermissionsExt;
        m.is_file() && m.permissions().mode() & 0o111 != 0
    });
    if runnable {
        let _ = std::process::Command::new(&path).arg("0").current_dir(h).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    }
}

/// How long a landing waits for another mascc landing's turn at a checked-out target.
const TURN_WAIT: Duration = Duration::from_secs(30);

impl LocalTarget {
    /// The file mascc's landings into this target take turns on: in the repository's state directory (None when it
    /// has none: mascc is not set up there, and makes no directory for it).
    fn turn_lock(&self) -> Option<PathBuf> {
        let dir = match &self.turns {
            Some(d) => d.clone(),
            None => mascc_stig_core::home::state_dir_for(self.common_dir.as_ref()?),
        };
        if !dir.is_dir() {
            return None;
        }
        let safe: String = self.name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect();
        Some(dir.join(format!("target-{safe}.lock")))
    }
}

/// The files a move of the checkout `h` from `expected` to `new` would overwrite although they have uncommitted
/// changes there: changed in the index or the working tree against `expected`, or an untracked (or ignored) file where
/// `new` adds one. Sorted.
fn in_the_way(h: &str, expected: &str, new: &str) -> Vec<String> {
    let Ok(changed) = git(h, &["diff", "--name-status", "--no-renames", "-z", expected, new]) else { return vec![] };
    let mut parts = changed.split('\0').filter(|s| !s.is_empty());
    let (mut paths, mut added) = (vec![], vec![]);
    while let (Some(status), Some(path)) = (parts.next(), parts.next()) {
        if status.starts_with('A') {
            added.push(path.to_string());
        } else {
            paths.push(path.to_string());
        }
    }
    let mut out: Vec<String> = vec![];
    if !paths.is_empty() {
        let mut args = vec!["diff", "--name-only", "--no-renames", "-z", expected, "--"];
        args.extend(paths.iter().map(String::as_str));
        let mut cached = vec!["diff", "--cached", "--name-only", "--no-renames", "-z", expected, "--"];
        cached.extend(paths.iter().map(String::as_str));
        for a in [args, cached] {
            if let Ok(o) = git(h, &a) {
                out.extend(o.split('\0').filter(|s| !s.is_empty()).map(str::to_string));
            }
        }
    }
    for p in added {
        if Path::new(h).join(&p).symlink_metadata().is_ok() {
            out.push(p);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Why `retry_on_lock` gave up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RetryError {
    /// The lock was still held when the wait ran out.
    Locked(String),
    /// Uncommitted files of the checkout that has the target checked out are in the way.
    Dirty(Vec<String>),
    Other(String),
}

/// The lock file a failed git command names (`Unable to create '<path>.lock': File exists`), if that is why it
/// failed: another git process holds it.
pub(crate) fn held_lock(message: &str) -> Option<&str> {
    let (_, rest) = message.split_once("Unable to create '")?;
    let (path, rest) = rest.split_once('\'')?;
    (path.ends_with(".lock") && rest.trim_start_matches(':').trim_start().starts_with("File exists")).then_some(path)
}

/// Run `update` (the target's compare-and-swap) and, while it fails only because another git process holds a lock
/// (`.git/index.lock` of the worktree that has the target checked out, or the ref's lock), again, with a growing
/// pause (20 ms, doubling, at most 250 ms), for at most `wait`. Then the lock is returned. Any other failure is
/// returned at once.
pub(crate) fn retry_on_lock(wait: Duration, mut update: impl FnMut() -> Result<(), RetryError>) -> Result<(), RetryError> {
    let until = Instant::now() + wait;
    let mut pause = Duration::from_millis(20);
    loop {
        let e = match update() {
            Ok(()) => return Ok(()),
            Err(RetryError::Other(e)) => e,
            Err(e) => return Err(e),
        };
        let Some(lock) = held_lock(&e).map(str::to_string) else { return Err(RetryError::Other(e)) };
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(RetryError::Locked(lock));
        }
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_a_git_error_names() {
        let index = "fatal: Unable to create '/r/.git/index.lock': File exists.\n\nAnother git process seems to be running in this repository";
        assert_eq!(held_lock(index), Some("/r/.git/index.lock"));
        let r#ref = "fatal: cannot lock ref 'refs/heads/main': Unable to create '/r/.git/refs/heads/main.lock': File exists.";
        assert_eq!(held_lock(r#ref), Some("/r/.git/refs/heads/main.lock"));
        assert_eq!(held_lock("fatal: Not possible to fast-forward, aborting."), None);
        assert_eq!(held_lock("error: Unable to create '/r/x.lock': Permission denied"), None);
    }

    #[test]
    fn the_update_is_tried_again_while_a_lock_is_held_then_the_lock_is_named() {
        let busy = || Err::<(), _>(RetryError::Other("fatal: Unable to create '/r/.git/index.lock': File exists.".to_string()));
        // Held for three attempts, then free: it succeeds.
        let mut n = 0;
        assert_eq!(retry_on_lock(Duration::from_secs(60), || { n += 1; if n <= 3 { busy() } else { Ok(()) } }), Ok(()));
        assert_eq!(n, 4);
        // Held throughout: tried until the wait is over, then the lock is named.
        let (t0, mut n) = (Instant::now(), 0);
        let e = retry_on_lock(Duration::from_millis(200), || { n += 1; busy() }).unwrap_err();
        assert!(t0.elapsed() >= Duration::from_millis(200) && n >= 2, "{n} attempts");
        assert_eq!(e, RetryError::Locked("/r/.git/index.lock".into()));
        // Another failure: at once.
        let mut n = 0;
        let other = RetryError::Other("fatal: Not possible to fast-forward".into());
        assert_eq!(retry_on_lock(Duration::from_secs(60), || { n += 1; Err(other.clone()) }), Err(other.clone()));
        assert_eq!(n, 1);
    }

    #[test]
    fn the_fast_forward_and_update_ref_wait_for_a_lock_another_git_process_lets_go() {
        // Real git, real locks: the main checkout's index.lock (the fast-forward), then main's ref lock (update-ref).
        // The lock goes away after the first failed attempt, as when the other git process ends: the retry succeeds.
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().to_str().unwrap();
        let g = |args: &[&str]| git(repo, args).unwrap_or_else(|e| panic!("git {args:?}: {}", e.message));
        g(&["init", "-q", "-b", "main"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "one"]);
        let one = g(&["rev-parse", "HEAD"]);
        let two = g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", "-p", &one, "-m", "two", &format!("{one}^{{tree}}")]);
        let three = g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", "-p", &two, "-m", "three", &format!("{one}^{{tree}}")]);
        for (lock, update) in [(".git/index.lock", vec!["merge", "-q", "--ff-only", two.as_str()]), (".git/refs/heads/main.lock", vec!["update-ref", "refs/heads/main", three.as_str(), two.as_str()])] {
            let lock = d.path().join(lock);
            std::fs::write(&lock, "").unwrap();
            let mut n = 0;
            let r = retry_on_lock(Duration::from_secs(60), || {
                n += 1;
                let r = git(repo, &update).map(|_| ()).map_err(|e| e.message);
                if let Err(e) = &r {
                    assert!(held_lock(e).is_some(), "{e}");
                    let _ = std::fs::remove_file(&lock);
                }
                r.map_err(RetryError::Other)
            });
            assert_eq!((r, n), (Ok(()), 2), "{update:?}");
        }
        assert_eq!(g(&["rev-parse", "main"]), three);
    }
}
