//! Workspaces of the `git-worktree` kind, the git part. mascc creates agents' worktrees itself where it can (`mascc worktree
//! new`, Claude Code's WorktreeCreate hook, steering) and adopts the ones it didn't create.
//!
//! This module does what git does: names, `git worktree add` / `remove` / `prune` under the worktree lock, branch
//! deletion when nothing is left to land, adopted bases, foreign bases. Recording a workspace in the store, copying the
//! agent hooks (settings files) and the session checks stay with the callers, which own the store and the settings.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::git::{git, git_maybe, rev_parse, GitError};
use crate::gitinfo::{real_path_loose, resolve, RepoInfo};
use crate::lock::LockError;
use super::worktree_lock;
use crate::target::{integration_target, TargetHints};
use super::files::worktree_changes;

/// Set while mascc itself runs `git worktree add`: the post-checkout hook then does nothing.
pub const CREATING_ENV: &str = "MASCC_CREATING_WORKTREE";

/// What can go wrong creating or removing a workspace. Messages are the TypeScript build's.
#[derive(Debug)]
pub enum WorkspaceError {
    /// A precondition, with the message to show (`no integration branch found (pass --target <branch>)`, …).
    Invalid(String),
    Git(GitError),
    Lock(LockError),
    Io(std::io::Error),
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkspaceError::Invalid(m) => f.write_str(m),
            WorkspaceError::Git(e) => write!(f, "{e}"),
            WorkspaceError::Lock(e) => write!(f, "{e}"),
            WorkspaceError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for WorkspaceError {}

impl From<GitError> for WorkspaceError {
    fn from(e: GitError) -> Self {
        WorkspaceError::Git(e)
    }
}
impl From<LockError> for WorkspaceError {
    fn from(e: LockError) -> Self {
        WorkspaceError::Lock(e)
    }
}
impl From<std::io::Error> for WorkspaceError {
    fn from(e: std::io::Error) -> Self {
        WorkspaceError::Io(e)
    }
}

pub use crate::gitinfo::main_root;

/// Where new worktrees go: the policy's `worktrees.root` (relative to the main worktree), else `<main worktree>.worktrees/`.
pub fn worktrees_root(repo: &RepoInfo, policy_root: Option<&str>) -> PathBuf {
    let main = main_root(repo).unwrap_or_else(|| {
        let s = repo.common_dir.to_string_lossy();
        PathBuf::from(s.strip_suffix('/').unwrap_or(&s))
    });
    if let Some(r) = policy_root.filter(|r| !r.is_empty()) {
        return resolve(main.join(r));
    }
    let mut s = main.into_os_string();
    s.push(".worktrees");
    PathBuf::from(s)
}

/// A branch- and directory-safe name.
pub fn slug(s: &str) -> String {
    let lower = s.to_lowercase();
    // [^a-z0-9._-]+ → '-'
    let mut out = String::new();
    let mut in_run = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_' || c == '-' {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    // ^[-.]+|[-.]+$ → ''
    let trimmed = out.trim_matches(|c| c == '-' || c == '.');
    // \.{2,} → '.'
    let mut collapsed = String::new();
    for c in trimmed.chars() {
        if c == '.' && collapsed.ends_with('.') {
            continue;
        }
        collapsed.push(c);
    }
    let cut: String = collapsed.chars().take(60).collect();
    if cut.is_empty() {
        "wt".into()
    } else {
        cut
    }
}

pub fn branch_exists(cwd: impl AsRef<Path>, branch: &str) -> bool {
    rev_parse(cwd, &format!("refs/heads/{branch}")).is_some()
}

fn non_empty_dir(dir: &Path) -> bool {
    fs::read_dir(dir).map(|mut it| it.next().is_some()).unwrap_or(false)
}

/// The base, `base-2`, `base-3`, … : the first whose branch (`prefix` + name) and directory (if `root`) are free.
pub fn free_name(cwd: impl AsRef<Path>, prefix: &str, base: &str, root: Option<&Path>) -> String {
    let cwd = cwd.as_ref();
    let mut i = 1;
    loop {
        let name = if i == 1 { base.to_string() } else { format!("{base}-{i}") };
        if !branch_exists(cwd, &format!("{prefix}{name}")) && root.is_none_or(|r| !r.join(&name).exists()) {
            return name;
        }
        i += 1;
    }
}

/// What to create (see [`create_worktree`]).
#[derive(Debug, Clone, Default)]
pub struct NewWorktree<'a> {
    pub name: Option<&'a str>,
    /// Integration branch; default: resolved as for landing (`configured_target`, the main worktree's branch, main).
    pub target: Option<&'a str>,
    /// The policy's or the store's configured target, used when `target` is None.
    pub configured_target: Option<&'a str>,
    pub task: Option<&'a str>,
    /// Exact directory (relative to the worktree root); default `<worktrees root>/<name>`.
    pub dir: Option<&'a str>,
    /// The policy's `worktrees.root`.
    pub policy_root: Option<&'a str>,
    /// The policy's `worktrees.branch_prefix` (default `mascc/`).
    pub branch_prefix: &'a str,
    /// Now, in milliseconds (for a generated name).
    pub now_ms: i64,
}

/// A worktree created on a new branch at the integration branch's tip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreatedWorktree {
    /// Real path.
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    pub target: String,
    pub name: String,
}

/// `n.toString(36)`.
fn base36(mut n: i64) -> String {
    if n == 0 {
        return "0".into();
    }
    let neg = n < 0;
    let mut digits = Vec::new();
    while n != 0 {
        let d = (n % 36).unsigned_abs() as u32;
        digits.push(std::char::from_digit(d, 36).unwrap());
        n /= 36;
    }
    if neg {
        digits.push('-');
    }
    digits.iter().rev().collect()
}

/// Create a worktree on a new branch at the integration branch's tip, holding the worktree lock (`data_dir`), never
/// a store transaction: `git worktree add` (a checkout, the post-checkout hook) must not hold the store's write lock
/// that every other mascc process waits for. The caller records it and copies the agent hooks into it.
pub fn create_worktree(repo: &RepoInfo, data_dir: &Path, worktrees: &[PathBuf], o: &NewWorktree<'_>) -> Result<CreatedWorktree, WorkspaceError> {
    let cwd = &repo.workspace_root;
    let target = match o.target {
        Some(t) => Some(t.to_string()),
        None => integration_target(repo, &TargetHints { explicit: o.configured_target, ..Default::default() }),
    }
    .ok_or_else(|| WorkspaceError::Invalid("no integration branch found (pass --target <branch>)".into()))?;
    let base = rev_parse(cwd, &format!("refs/heads/{target}")).ok_or_else(|| WorkspaceError::Invalid(format!("integration branch {target} not found")))?;
    let root = if o.dir.is_some() { None } else { Some(worktrees_root(repo, o.policy_root)) };
    let generated;
    let wanted_src = match (o.name.filter(|s| !s.is_empty()), o.task.filter(|s| !s.is_empty())) {
        (Some(n), _) => n,
        (None, Some(t)) => t,
        (None, None) => {
            let s = base36(o.now_ms);
            let tail: String = s.chars().skip(s.chars().count().saturating_sub(6)).collect();
            generated = format!("wt-{tail}");
            &generated
        }
    };
    let wanted = slug(wanted_src);
    let added = worktree_lock(data_dir, || add_worktree(cwd, worktrees, o.dir, root.as_deref(), o.branch_prefix, &wanted, &target))??;
    let path = fs::canonicalize(&added.0)?;
    Ok(CreatedWorktree { path, branch: added.2, base, target, name: added.1 })
}

fn inside(child: &Path, parent: &Path) -> bool {
    child.starts_with(parent)
}

/// `git worktree add -b <prefix><name> <dir> <target>` at the first free name. Returns (dir, name, branch).
fn add_worktree(
    cwd: &Path,
    worktrees: &[PathBuf],
    dir_opt: Option<&str>,
    root: Option<&Path>,
    prefix: &str,
    wanted: &str,
    target: &str,
) -> Result<(PathBuf, String, String), WorkspaceError> {
    // A worktree made meanwhile by something other than mascc (no lock) may take the free name: then the next one.
    let mut attempt = 1;
    loop {
        let name = free_name(cwd, prefix, wanted, root);
        let dir = real_path_loose(match dir_opt {
            Some(d) => resolve(cwd.join(d)),
            None => root.expect("a root without an explicit dir").join(&name),
        });
        for w in worktrees {
            // Claude Code refuses worktrees inside the checkout, and a nested worktree confuses which files are whose.
            if inside(&dir, w) {
                return Err(WorkspaceError::Invalid(format!(
                    "{} is inside the worktree {}; put worktrees outside the repository",
                    dir.display(),
                    w.display()
                )));
            }
        }
        if dir.exists() && non_empty_dir(&dir) {
            return Err(WorkspaceError::Invalid(format!("{} already exists and is not empty", dir.display())));
        }
        let branch = format!("{prefix}{name}");
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent)?;
        }
        // From the branch name, not its commit, so the reflog also records "Created from <target>". The post-checkout
        // git hook (`mascc worktree adopt`) leaves this worktree to us.
        let out = std::process::Command::new("git")
            .args(["worktree", "add", "-q", "-b", &branch])
            .arg(&dir)
            .arg(target)
            .current_dir(cwd)
            .env(CREATING_ENV, "1")
            .stdin(std::process::Stdio::null())
            .output()?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            // Taken meanwhile (the branch, or the directory): try the next free name.
            let taken = err.contains("already exists") && (branch_exists(cwd, &branch) || (dir_opt.is_none() && dir.exists() && non_empty_dir(&dir)));
            if taken && attempt < 20 {
                attempt += 1;
                continue;
            }
            let args = vec!["worktree".into(), "add".into(), "-q".into(), "-b".into(), branch, dir.to_string_lossy().into_owned(), target.into()];
            let e = err.trim();
            return Err(WorkspaceError::Git(GitError {
                message: format!("git {}: {}", args.join(" "), if e.is_empty() { "failed" } else { e }),
                args,
                code: out.status.code(),
            }));
        }
        return Ok((dir, name, branch));
    }
}

/// What a workspace record says, as far as git work needs it (the store's `workspace` row).
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkspaceRef<'a> {
    pub branch: Option<&'a str>,
    pub base_commit: Option<&'a str>,
    pub target: Option<&'a str>,
}

/// Commits on `rev` that the workspace's base and its integration branch don't have: work still to land. None when
/// that can't be told (no recorded base, or the base is gone), which callers treat as work to keep.
pub fn unlanded(cwd: impl AsRef<Path>, rev: &str, w: &WorkspaceRef<'_>) -> Option<u64> {
    let cwd = cwd.as_ref();
    let base = w.base_commit.filter(|b| !b.is_empty())?;
    rev_parse(cwd, base)?;
    let mut args = vec!["rev-list".to_string(), "--count".into(), rev.into(), format!("^{base}")];
    if let Some(t) = w.target.filter(|t| !t.is_empty()) {
        if rev_parse(cwd, &format!("refs/heads/{t}")).is_some() {
            args.push(format!("^refs/heads/{t}"));
        }
    }
    git_maybe(cwd, &args).and_then(|n| n.trim().parse().ok())
}

fn commits(n: u64) -> String {
    format!("{n} commit{} to land", if n == 1 { "" } else { "s" })
}

/// A workspace branch deleted, or kept and why.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct BranchOutcome {
    pub deleted: Option<String>,
    pub kept: Option<String>,
}

/// Delete a workspace's branch if it holds no work to land and no worktree has it checked out.
pub fn drop_branch(cwd: impl AsRef<Path>, w: &WorkspaceRef<'_>) -> BranchOutcome {
    let cwd = cwd.as_ref();
    let Some(branch) = w.branch.filter(|b| !b.is_empty() && rev_parse(cwd, &format!("refs/heads/{b}")).is_some()) else {
        return BranchOutcome::default();
    };
    match unlanded(cwd, &format!("refs/heads/{branch}"), w) {
        None => BranchOutcome { deleted: None, kept: Some("its base is unknown".into()) },
        Some(n) if n > 0 => BranchOutcome { deleted: None, kept: Some(commits(n)) },
        // Fails if another worktree has the branch checked out: then it stays.
        Some(_) => match git_maybe(cwd, &["branch", "-D", branch]) {
            None => BranchOutcome { deleted: None, kept: Some("checked out elsewhere".into()) },
            Some(_) => BranchOutcome { deleted: Some(branch.to_string()), kept: None },
        },
    }
}

/// A worktree removed (or found already gone, then pruned).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemovedWorktree {
    /// Real path (loosely: the directory may be gone).
    pub path: PathBuf,
    /// Whether the worktree was removed now (false: it was already gone).
    pub removed: bool,
}

/// `git worktree remove --force` (or `git worktree prune` when the directory is already gone), under the worktree
/// lock. The caller then looks up the record, calls [`drop_branch`] and marks the record removed.
pub fn remove_worktree(repo: &RepoInfo, data_dir: &Path, dir: impl AsRef<Path>) -> Result<RemovedWorktree, WorkspaceError> {
    let real = real_path_loose(dir);
    let cwd = &repo.workspace_root;
    let removed = real.exists();
    worktree_lock(data_dir, || -> Result<(), GitError> {
        if removed {
            git(cwd, &["worktree", "remove", "--force", &real.to_string_lossy()])?;
        } else {
            let _ = git_maybe(cwd, &["worktree", "prune"]);
        }
        Ok(())
    })??;
    Ok(RemovedWorktree { path: real, removed })
}

/// `git worktree prune` under the worktree lock.
pub fn prune_worktrees(repo: &RepoInfo, data_dir: &Path) -> Result<(), WorkspaceError> {
    worktree_lock(data_dir, || git(&repo.workspace_root, &["worktree", "prune"]).map(|_| ()))??;
    Ok(())
}

/// Why a workspace must stay as far as git can tell, or None if it can go without losing anything: no changed or
/// untracked files (the hook files mascc put there don't count), and no commits beyond its base, on its branch or
/// HEAD. (The live-session check is the caller's, from the store, and comes first.)
pub fn must_keep_git(repo_cwd: impl AsRef<Path>, worktree_root: impl AsRef<Path>, w: &WorkspaceRef<'_>) -> Option<String> {
    let root = worktree_root.as_ref();
    let Some(status) = worktree_changes(root) else { return Some("git status failed".into()) };
    let changed = status.split('\n').filter(|l| !l.is_empty()).count();
    if changed > 0 {
        return Some(format!("{changed} changed or untracked file{}", if changed == 1 { "" } else { "s" }));
    }
    let mut revs = vec!["HEAD".to_string()];
    if let Some(b) = w.branch.filter(|b| !b.is_empty()) {
        revs.push(format!("refs/heads/{b}"));
    }
    for rev in revs {
        if rev != "HEAD" && rev_parse(repo_cwd.as_ref(), &rev).is_none() {
            continue;
        }
        match unlanded(root, &rev, w) {
            None => return Some("its base is unknown".into()),
            Some(n) if n > 0 => return Some(commits(n)),
            _ => {}
        }
    }
    None
}

/// A linked worktree's HEAD and branch, for adoption (`None`: no commit checked out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptHead {
    pub head: String,
    pub branch: Option<String>,
}

/// HEAD and branch of a worktree a harness created, as git reports them.
pub fn adopt_head(root: impl AsRef<Path>) -> Option<AdoptHead> {
    let root = root.as_ref();
    let head = git_maybe(root, &["rev-parse", "-q", "--verify", "HEAD"]).filter(|h| !h.is_empty())?;
    let branch = git_maybe(root, &["symbolic-ref", "-q", "--short", "HEAD"]).filter(|b| !b.is_empty());
    Some(AdoptHead { head, branch })
}

/// Where an adopted worktree started, when mascc has seen no open work there (the caller first uses the base of the
/// worktree's oldest open transaction, if any). HEAD, when another branch has it too: the worktree starts from there
/// (for a worktree just created, from the integration branch, or from origin/main, which landing then catches as a
/// foreign base). Else HEAD holds commits of the worktree's own branch, which are work to land, not its base: their
/// merge base with the integration branch.
pub fn adopted_base(root: impl AsRef<Path>, head: &str, branch: Option<&str>, target: Option<&str>) -> String {
    let root = root.as_ref();
    let own = branch.map(|b| format!("refs/heads/{b}"));
    let refs = git_maybe(root, &["for-each-ref", "--contains", head, "--format=%(refname)", "refs/heads", "refs/remotes"]).unwrap_or_default();
    let others = refs.split('\n').any(|r| !r.is_empty() && Some(r) != own.as_deref());
    let Some(target) = target.filter(|t| !t.is_empty()) else { return head.to_string() };
    if others {
        return head.to_string();
    }
    git_maybe(root, &["merge-base", head, &format!("refs/heads/{target}")]).filter(|b| !b.is_empty()).unwrap_or_else(|| head.to_string())
}

/// Give a detached-HEAD worktree a branch (`<prefix><free name from base_name>`) at its HEAD and check it out, so it
/// can land and later commits stay on it (the git part of `adoptDetached`; the caller updates the store). Returns
/// (branch, head). The worktree must be clean: the caller checks that first.
pub fn branch_detached(worktree_root: impl AsRef<Path>, prefix: &str, base_name: &str) -> Result<(String, String), WorkspaceError> {
    let wt = worktree_root.as_ref();
    let head = rev_parse(wt, "HEAD").ok_or_else(|| WorkspaceError::Invalid("the worktree has no commits".into()))?;
    let name = free_name(wt, prefix, &slug(base_name), None);
    let branch = format!("{prefix}{name}");
    git(wt, &["switch", "-q", "-c", &branch])?;
    Ok((branch, head))
}

pub use crate::target::{foreign_base, CommitSubject, ForeignBase};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_cases() {
        assert_eq!(slug("T-1"), "t-1");
        assert_eq!(slug("Fix the Bug!"), "fix-the-bug");
        assert_eq!(slug("..a..b.."), "a.b");
        assert_eq!(slug("--x--"), "x");
        assert_eq!(slug("ü"), "wt");
        assert_eq!(slug("agent-ab12_cd.e"), "agent-ab12_cd.e");
        assert_eq!(slug(&"a".repeat(80)).len(), 60);
        assert_eq!(slug(""), "wt");
        assert_eq!(slug("a/b c"), "a-b-c");
    }

    #[test]
    fn base36_matches_javascript() {
        assert_eq!(base36(0), "0");
        assert_eq!(base36(35), "z");
        assert_eq!(base36(36), "10");
        assert_eq!(base36(1_763_700_000_000), "mi8dfxmo"); // (1763700000000).toString(36)
    }
}
