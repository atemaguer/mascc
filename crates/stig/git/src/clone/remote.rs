//! The shared remote of a repository's clones, and the target as the clones land on it (the
//! workspace contract's land): `git push --atomic --force-with-lease=<target>:<validated tip>`.
//!
//! On one machine the coordinator's checkout (where `mascc setup` ran, whose state directory holds the store) keeps
//! its own branch of the target, and every kind lands through the same [`RemoteTarget`] once the repository has a
//! shared remote, so there is one target:
//!
//! - the remote's branch is the target: a landing is a compare-and-swap push to it, and a push the remote refuses
//!   because the branch moved is "another tip won";
//! - the coordinator's branch follows it: after a push, it is moved to the new tip (a fast-forward, in the checkout
//!   that has it checked out, as the `git-worktree` kind lands); when mascc reads the target and finds the
//!   coordinator's branch ahead of the remote's (a commit made there with plain git), it pushes it first; when the
//!   remote's branch is ahead (a push mascc did not make), the coordinator's is fast-forwarded to it;
//! - when they have diverged (each has commits the other lacks: a commit made in the coordinator's checkout while the
//!   remote's branch moved, for example during a landing's push), the coordinator's commits are not lost: the two
//!   branches are merged (`git merge-tree`, no working tree touched) and the merge is pushed, then followed. When they
//!   don't merge cleanly, the remote's branch stays the target, the coordinator's branch keeps its commits (it no
//!   longer follows until a person merges), `refs/mascc/unpushed/<name>` names them, and the error log says so.

use std::path::Path;
use std::time::Duration;

use mascc_stig_core::workspace::{Swap, Target};

use crate::git::{git_maybe, has_object, is_ancestor, run as git_run, RunOpts};

/// `git commit-tree` with the user's identity (not one git would guess from the host), or mascc's when there is none.
fn commit_tree(cwd: &str, tree: &str, parents: &[&str], msg: &str) -> Option<String> {
    let mut args = vec!["-c", "user.useConfigOnly=true", "commit-tree", tree];
    for p in parents {
        args.extend(["-p", p]);
    }
    args.extend(["-m", msg]);
    git_maybe(cwd, &args).or_else(|| {
        let mut with: Vec<&str> = crate::git::MASCC_IDENTITY.to_vec();
        with.extend(&args);
        git_maybe(cwd, &with)
    })
}
use crate::git_worktree::target::{retry_on_lock, LocalTarget, RetryError, LOCK_WAIT};

/// The shared remote of the repository whose checkout (or a worktree of it) is `repo`, if it has clones.
pub fn remote_of(repo: &Path) -> Option<String> {
    super::index(&super::data_dir_at(repo)?).remote
}

/// The target `name` of the coordinator's checkout at `repo`: through the shared remote when the repository has one,
/// else the local branch (the `git-worktree` kind's own target).
pub fn target_for(repo: &Path, name: &str) -> Box<dyn Target> {
    match remote_of(repo) {
        Some(remote) => Box::new(RemoteTarget::new(repo, &remote, name)),
        None => Box::new(LocalTarget::new(repo, name)),
    }
}

fn opts() -> RunOpts<'static> {
    RunOpts { env: vec![], timeout: Some(Duration::from_secs(60)), input: None }
}

/// The commit `refname` names on `remote` (exactly that ref), None if it has no such ref; Err when the remote can't be
/// read.
pub fn ls_remote(cwd: &Path, remote: &str, refname: &str) -> Result<Option<String>, String> {
    Ok(ls_remote_all(cwd, remote, refname)?.into_iter().find(|(_, r)| r == refname).map(|(o, _)| o))
}

/// Every ref of `remote` that `pattern` matches (`git ls-remote <remote> <pattern>`), as (commit, ref name).
pub fn ls_remote_all(cwd: &Path, remote: &str, pattern: &str) -> Result<Vec<(String, String)>, String> {
    let r = git_run(cwd, &["ls-remote", remote, pattern], &opts()).map_err(|e| e.to_string())?;
    if r.code != 0 {
        return Err(if r.err.is_empty() { format!("git ls-remote exited {}", r.code) } else { r.err });
    }
    Ok(r.out
        .lines()
        .filter_map(|l| {
            let (o, n) = l.split_once('\t')?;
            Some((o.trim().to_string(), n.trim().to_string()))
        })
        .collect())
}

/// Fetch `refname` of `remote` into the repository at `cwd` (as the same ref name there, so its objects stay), until
/// it has `oid`. Another process fetching the same ref at once holds its lock: then this one waits for it, briefly.
pub fn fetch_ref(cwd: &Path, remote: &str, refname: &str, oid: &str) -> bool {
    if has_object(cwd, &format!("{oid}^{{commit}}")) {
        return true;
    }
    let spec = format!("+{refname}:{refname}");
    let _ = retry_on_lock(LOCK_WAIT, || {
        let r = git_run(cwd, &["fetch", "-q", "--no-tags", "--no-write-fetch-head", remote, &spec], &opts()).map_err(|e| RetryError::Other(e.to_string()))?;
        if r.code == 0 || has_object(cwd, &format!("{oid}^{{commit}}")) {
            return Ok(());
        }
        // "cannot lock ref" / "Unable to create '….lock': File exists": another fetch of the same ref.
        Err(RetryError::Other(r.err))
    });
    has_object(cwd, &format!("{oid}^{{commit}}"))
}

/// The target as a branch of the shared remote, with the coordinator's own branch following it.
pub struct RemoteTarget {
    cwd: String,
    remote: String,
    name: String,
    refname: String,
    local: LocalTarget,
}

impl RemoteTarget {
    pub fn new(repo: &Path, remote: &str, name: &str) -> Self {
        RemoteTarget {
            cwd: repo.to_string_lossy().into_owned(),
            remote: remote.to_string(),
            name: name.to_string(),
            refname: format!("refs/heads/{name}"),
            local: LocalTarget::new(repo, name),
        }
    }

    fn remote_tip(&self) -> Result<Option<String>, String> {
        ls_remote(Path::new(&self.cwd), &self.remote, &self.refname)
    }

    /// Bring the remote's tip `tip` into the coordinator's repository (under `refs/mascc/remote/<name>`).
    fn fetch(&self, tip: &str) -> bool {
        if has_object(&self.cwd, &format!("{tip}^{{commit}}")) {
            return true;
        }
        let spec = format!("+{}:refs/mascc/remote/{}", self.refname, self.name);
        let _ = retry_on_lock(LOCK_WAIT, || {
            let r = git_run(&self.cwd, &["fetch", "-q", "--no-tags", "--no-write-fetch-head", &self.remote, &spec], &opts()).map_err(|e| RetryError::Other(e.to_string()))?;
            if r.code == 0 || has_object(&self.cwd, &format!("{tip}^{{commit}}")) {
                return Ok(());
            }
            Err(RetryError::Other(r.err))
        });
        has_object(&self.cwd, &format!("{tip}^{{commit}}"))
    }

    /// `git push --atomic --force-with-lease=refs/heads/<name>:<expected> <remote> <new>:refs/heads/<name>`, waiting
    /// briefly for a lock the remote holds. `expected` None: the branch must not exist yet.
    fn push(&self, expected: Option<&str>, new: &str) -> Result<(), RetryError> {
        let lease = format!("--force-with-lease={}:{}", self.refname, expected.unwrap_or(""));
        let spec = format!("{new}:{}", self.refname);
        retry_on_lock(LOCK_WAIT, || {
            let r = git_run(&self.cwd, &["push", "-q", "--porcelain", "--atomic", "--no-verify", &lease, &self.remote, &spec], &opts()).map_err(|e| RetryError::Other(e.to_string()))?;
            if r.code == 0 {
                return Ok(());
            }
            Err(RetryError::Other(format!("{}\n{}", r.err, r.out).trim().to_string()))
        })
    }

    /// The coordinator's branch `local` and the remote's `remote` have diverged: merge them and push the merge (see the
    /// module's notes). The target's tip after it.
    fn integrate(&self, remote: String, local: &str) -> Option<String> {
        let mut r = remote;
        for _ in 0..5 {
            if !self.fetch(&r) {
                return Some(r);
            }
            if is_ancestor(&self.cwd, local, &r) {
                self.follow(&r);
                return Some(r);
            }
            let merged = git_run(&self.cwd, &["merge-tree", "--write-tree", "--no-messages", local, &r], &opts()).ok().filter(|o| o.code == 0);
            let Some(tree) = merged.map(|o| o.out.lines().next().unwrap_or("").trim().to_string()).filter(|t| !t.is_empty()) else {
                self.keep_unpushed(local, &r);
                return Some(r);
            };
            let msg = format!("Merge the remote's {0} into the main checkout's {0}\n\nmascc: the main checkout's {0} had commits the remote's lacked (made there with plain git while the remote's moved).", self.name);
            let Some(m) = commit_tree(&self.cwd, &tree, &[local, &r], &msg) else { return Some(r) };
            if self.push(Some(&r), &m).is_ok() {
                self.follow(&m);
                return Some(m);
            }
            // The remote moved again: merge with its new tip.
            match self.remote_tip() {
                Ok(Some(now)) => r = now,
                _ => return Some(r),
            }
        }
        Some(r)
    }

    /// Commits of the coordinator's branch that can't be merged with the remote's: named, and logged.
    fn keep_unpushed(&self, local: &str, remote: &str) {
        let refname = format!("refs/mascc/unpushed/{}", self.name);
        let _ = git_maybe(&self.cwd, &["update-ref", &refname, local]);
        let dd = super::data_dir_at(Path::new(&self.cwd));
        mascc_stig_core::home::log_error(
            dd.as_deref(),
            &format!(
                "the main checkout's {0} ({1}) and the remote's ({2}) have diverged and don't merge cleanly: the remote's is the target; the main checkout's commits are kept on its {0} and as {refname}. Merge them by hand (git merge {2}), then land.",
                self.name,
                &local[..local.len().min(10)],
                &remote[..remote.len().min(10)]
            ),
        );
    }

    /// The coordinator's branch to `new` (from wherever it is, if that is an ancestor of `new`).
    fn follow(&self, new: &str) {
        match self.local.tip() {
            Some(l) if l == new => {}
            Some(l) => {
                if is_ancestor(&self.cwd, &l, new) {
                    match self.local.swap(&l, new) {
                        Swap::Done => self.local.landed(), // the checkout that has it moved: its post-merge hook, as git's merge runs it
                        // The remote's branch is the target, and it moved; the checkout that has the coordinator's
                        // branch is left as it is (an uncommitted file in the way, a lock): it follows at the next move.
                        Swap::Failed { error, at } | Swap::Locked { lock: error, at, .. } => {
                            let dd = super::data_dir_at(Path::new(&self.cwd));
                            mascc_stig_core::home::log_error(
                                dd.as_deref(),
                                &format!(
                                    "the main checkout's {} did not follow the remote's to {}{}: {error}; it stays at {} until a later landing moves it, or run git merge --ff-only {} there",
                                    self.name,
                                    &new[..new.len().min(10)],
                                    at.map(|h| format!(" in {h}")).unwrap_or_default(),
                                    &l[..l.len().min(10)],
                                    &new[..new.len().min(10)]
                                ),
                            );
                        }
                        Swap::Elsewhere { .. } => {}
                    }
                }
            }
            None => {
                let _ = git_maybe(&self.cwd, &["update-ref", &self.refname, new]);
            }
        }
    }
}

impl Target for RemoteTarget {
    fn name(&self) -> &str {
        &self.name
    }

    /// The remote's tip, after reconciling the coordinator's branch with it (see the module's notes).
    fn tip(&self) -> Option<String> {
        let Ok(remote) = self.remote_tip() else {
            // The remote can't be read: nothing can land; the coordinator's branch is what it last was.
            return self.local.tip();
        };
        let local = self.local.tip();
        match (remote, local) {
            (r, l) if r == l => r,
            (None, Some(l)) => {
                let _ = self.push(None, &l);
                self.remote_tip().ok().flatten()
            }
            (Some(r), None) => {
                if self.fetch(&r) {
                    self.follow(&r);
                }
                Some(r)
            }
            (Some(r), Some(l)) => {
                if !self.fetch(&r) {
                    return Some(r);
                }
                if is_ancestor(&self.cwd, &r, &l) {
                    // A commit made in the coordinator's checkout with plain git, or a landing before the remote existed.
                    let _ = self.push(Some(&r), &l);
                    let now = self.remote_tip().ok().flatten();
                    if let Some(n) = &now {
                        if n != &l && self.fetch(n) {
                            if is_ancestor(&self.cwd, &l, n) {
                                self.follow(n);
                            } else {
                                // The remote moved between the read and the push: diverged.
                                return self.integrate(n.clone(), &l);
                            }
                        }
                    }
                    return now;
                }
                if is_ancestor(&self.cwd, &l, &r) {
                    self.follow(&r);
                    return Some(r);
                }
                self.integrate(r, &l)
            }
            (None, None) => None,
        }
    }

    fn swap(&self, expected: &str, new: &str) -> Swap {
        // A commit made on the coordinator's branch since the validation moved the target too: it is pushed first, and
        // this landing has lost.
        if let Some(local) = self.local.tip().filter(|l| l != expected) {
            if is_ancestor(&self.cwd, expected, &local) {
                let tip = self.tip();
                if tip.as_deref() != Some(expected) {
                    return Swap::Elsewhere { tip };
                }
            }
        }
        let pushed = self.push(Some(expected), new);
        let now = self.remote_tip();
        if pushed.is_ok() || now.as_ref().is_ok_and(|n| n.as_deref() == Some(new)) {
            self.follow(new);
            // A commit made in the coordinator's checkout during the push: merged after the landing, not lost.
            if let Some(l) = self.local.tip().filter(|l| l != new && !is_ancestor(&self.cwd, l, new)) {
                self.integrate(new.to_string(), &l);
            }
            return Swap::Done;
        }
        let at = Some(self.remote.clone());
        match now {
            Ok(tip) if tip.as_deref() != Some(expected) => {
                if let Some(t) = &tip {
                    self.fetch(t);
                }
                Swap::Elsewhere { tip }
            }
            Err(e) => Swap::Failed { error: e, at },
            Ok(_) => match pushed {
                Err(RetryError::Locked(lock)) => Swap::Locked { lock, waited: LOCK_WAIT, at },
                Err(RetryError::Other(error)) => Swap::Failed { error, at },
                Err(RetryError::Dirty(files)) => Swap::Failed { error: format!("uncommitted changes to {} are in the way", files.join(", ")), at },
                Ok(()) => Swap::Done,
            },
        }
    }
}
