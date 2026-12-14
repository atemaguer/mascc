//! The landing's candidate checkouts: a throwaway checkout of the coordinator's clone at a commit, in the state
//! directory's `candidates/`, where the candidate merge is built and the checks run (spec/store.md §1.2). Git makes
//! it with `git worktree add --detach`, under the lock that every `git worktree add`/`remove` of mascc shares.

use std::path::Path;

use crate::git::{git, git_maybe, GitError};
use crate::git_worktree::worktree_lock;
use crate::lock::LockError;

/// Why a candidate checkout could not be made.
#[derive(Debug)]
pub enum CandidateError {
    Lock(LockError),
    Git(GitError),
}

impl std::fmt::Display for CandidateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CandidateError::Lock(e) => write!(f, "{e}"),
            CandidateError::Git(e) => write!(f, "{e}"),
        }
    }
}

/// Check out `commit` (detached) at `dir`, from the clone at `cwd`. `data_dir`: the state directory (its lock).
pub fn checkout(data_dir: &Path, cwd: &str, dir: &str, commit: &str) -> Result<String, CandidateError> {
    worktree_lock(data_dir, || git(cwd, &["worktree", "add", "-q", "--detach", dir, commit])).map_err(CandidateError::Lock)?.map_err(CandidateError::Git)
}

/// Remove the checkout at `dir` (best effort).
pub fn remove(data_dir: &Path, cwd: &str, dir: &str) {
    let _ = worktree_lock(data_dir, || git_maybe(cwd, &["worktree", "remove", "--force", dir]));
}
