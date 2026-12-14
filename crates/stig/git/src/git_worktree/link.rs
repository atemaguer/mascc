//! A git worktree's link to its repository: is the folder still a working worktree of the
//! repository mascc knows it in? It is not when its `.git` is gone, when its `.git` file names a git dir that is gone
//! (`git worktree prune`, the repository replaced or re-initialised under it), when it belongs to another repository
//! (a `.git` directory of its own, or a git dir of another repository), when its branch is gone, or when its branch
//! shares no history with the target. Sync, prepare and land then refuse with one sentence for a person and the code
//! [`WORKSPACE_BROKEN`], instead of a git step's failure ("merge-base: exit 1"), and the folder is never taken for the
//! main checkout.
//!
//! [`check`] reads files only (no git process: the hook asks on every tool call); [`check_history`] runs one
//! `git merge-base`.

use std::fs;
use std::path::{Path, PathBuf};

use crate::gitinfo::{read_head_dirs, real_path_loose, resolve, RepoInfo};

/// The error code of a workspace whose git link is broken (spec/sdk.md "MasccError codes").
pub const WORKSPACE_BROKEN: &str = "workspace-broken";

/// How a workspace's git link is broken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkBreak {
    /// The folder has no `.git`.
    NoGit,
    /// Its `.git` file names a git dir that is gone (or names none).
    GitdirMissing { gitdir: String },
    /// It belongs to another repository: a `.git` directory of its own, or the git dir of another repository.
    OtherRepository { common_dir: String },
    /// Its HEAD names a branch that no longer exists.
    BranchMissing { branch: String },
    /// Its HEAD has no commit in common with the target.
    NoCommonHistory { branch: Option<String>, target: String },
}

impl LinkBreak {
    /// The kind of break, as a machine reads it: `no_git`, `gitdir_missing`, `other_repository`, `branch_missing`,
    /// `no_common_history`.
    pub fn why(&self) -> &'static str {
        match self {
            LinkBreak::NoGit => "no_git",
            LinkBreak::GitdirMissing { .. } => "gitdir_missing",
            LinkBreak::OtherRepository { .. } => "other_repository",
            LinkBreak::BranchMissing { .. } => "branch_missing",
            LinkBreak::NoCommonHistory { .. } => "no_common_history",
        }
    }

    /// One sentence for a person: which workspace, what is wrong with it, and that mascc can't sync or land it.
    /// `root`: the workspace's folder; `repo`: the repository (its main checkout, else its git dir).
    pub fn sentence(&self, root: &str, repo: &str) -> String {
        let cannot = "so mascc can't sync or land it";
        match self {
            LinkBreak::NoGit => format!("The workspace {root} is not a git worktree of {repo} any more: it has no .git, {cannot}."),
            LinkBreak::GitdirMissing { gitdir } if gitdir.is_empty() => {
                format!("The workspace {root} is not a git worktree of {repo} any more: its .git file names no git directory, {cannot}.")
            }
            LinkBreak::GitdirMissing { gitdir } => {
                format!("The workspace {root} is not a git worktree of {repo} any more: its .git file points to {gitdir}, which is missing, {cannot}.")
            }
            LinkBreak::OtherRepository { common_dir } => {
                format!("The workspace {root} is not a git worktree of {repo} any more: it belongs to another repository ({common_dir}), {cannot}.")
            }
            LinkBreak::BranchMissing { branch } => format!("The workspace {root} is on the branch {branch}, which no longer exists in {repo}, {cannot}."),
            LinkBreak::NoCommonHistory { branch, target } => {
                let b = branch.as_deref().map(|b| format!("branch {b}")).unwrap_or_else(|| "HEAD".into());
                format!("The workspace {root} has no history in common with {target}: its {b} and {target} share no commit, {cannot}.")
            }
        }
    }
}

/// The repository as a person names it in [`LinkBreak::sentence`]: its main checkout, else its git dir.
pub fn repo_name(common_dir: &Path) -> String {
    let c = real_path_loose(common_dir);
    match (c.file_name().is_some_and(|n| n == ".git"), c.parent()) {
        (true, Some(p)) => p.to_string_lossy().into_owned(),
        _ => c.to_string_lossy().into_owned(),
    }
}

/// Is the folder `root` still a working git worktree of the repository whose git common dir is `common_dir`? None:
/// it is (or it is that repository's main checkout). Files only, no git process.
pub fn check(root: &Path, common_dir: &Path) -> Option<LinkBreak> {
    // An attached directory: its own `.git` is its host's, and mascc reads it through a git dir of its own.
    if crate::gitinfo::overlay_of(root).is_some() {
        return None;
    }
    let root = real_path_loose(root);
    let common = real_path_loose(common_dir);
    let dotgit = root.join(".git");
    let meta = match fs::metadata(&dotgit) {
        Ok(m) => m,
        Err(_) => return Some(LinkBreak::NoGit),
    };
    let git_dir: PathBuf = if meta.is_dir() {
        if real_path_loose(&dotgit) == common {
            return None; // the main checkout
        }
        return Some(LinkBreak::OtherRepository { common_dir: dotgit.to_string_lossy().into_owned() });
    } else {
        let text = fs::read_to_string(&dotgit).unwrap_or_default();
        let Some(target) = text.lines().find_map(|l| l.strip_prefix("gitdir:")).map(str::trim).filter(|t| !t.is_empty()) else {
            return Some(LinkBreak::GitdirMissing { gitdir: String::new() });
        };
        let g = resolve(root.join(target));
        if !g.join("HEAD").is_file() {
            return Some(LinkBreak::GitdirMissing { gitdir: g.to_string_lossy().into_owned() });
        }
        real_path_loose(g)
    };
    // A linked worktree's git dir names the common dir; a git dir without one is a repository of its own.
    let theirs = match fs::read_to_string(git_dir.join("commondir")) {
        Ok(c) => real_path_loose(git_dir.join(c.trim())),
        Err(_) => git_dir.clone(),
    };
    if theirs != common {
        return Some(LinkBreak::OtherRepository { common_dir: theirs.to_string_lossy().into_owned() });
    }
    branch_gone(&git_dir, &common).map(|branch| LinkBreak::BranchMissing { branch })
}

/// The branch HEAD names, when it no longer exists while the repository has commits (a new repository's unborn
/// branch is not a break). Not judged for a repository whose refs are not files (reftable).
fn branch_gone(git_dir: &Path, common: &Path) -> Option<String> {
    if common.join("reftable").exists() {
        return None;
    }
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let r = head.trim().strip_prefix("ref:")?.trim().to_string();
    let branch = r.strip_prefix("refs/heads/")?.to_string();
    let info = read_head_dirs(git_dir, common);
    if info.commit.is_some() || during_rebase(git_dir) || new_orphan(git_dir, &branch) {
        return None;
    }
    // Does the repository have any commit at all (its main checkout's HEAD, or any branch)?
    let any = read_head_dirs(common, common).commit.is_some()
        || fs::read_dir(common.join("refs").join("heads")).map(|mut d| d.next().is_some()).unwrap_or(false)
        || fs::read_to_string(common.join("packed-refs")).is_ok_and(|p| p.lines().any(|l| l.contains(" refs/heads/")));
    any.then_some(branch)
}

/// Was HEAD switched to a new branch with no commit yet (`git checkout --orphan`, `git switch --orphan`)? Git writes
/// no HEAD reflog entry for that switch, so the last entry still names the branch it left; a branch that was deleted
/// under the worktree was the last one HEAD moved to (or committed on). Right after `git worktree add` (its entry
/// names no branch) an orphan branch can't be told from a deleted one: it is taken for deleted.
fn new_orphan(git_dir: &Path, branch: &str) -> bool {
    let Ok(log) = fs::read_to_string(git_dir.join("logs").join("HEAD")) else { return false };
    let Some(last) = log.lines().rev().find(|l| !l.trim().is_empty()) else { return false };
    let msg = last.split_once('\t').map(|(_, m)| m).unwrap_or("");
    msg.strip_prefix("checkout: moving from ").and_then(|r| r.rsplit_once(" to ")).is_some_and(|(_, to)| to.trim() != branch)
}

fn during_rebase(git_dir: &Path) -> bool {
    ["rebase-merge", "rebase-apply"].iter().any(|d| git_dir.join(d).exists())
}

/// Does the worktree's HEAD share history with the target's tip? `Some(NoCommonHistory)` when both commits exist and
/// have no merge base. One git process (in `cwd`, a checkout of the repository).
pub fn check_history(cwd: &Path, head: &str, branch: Option<&str>, target: &str, target_tip: &str) -> Option<LinkBreak> {
    let r = crate::git::run(cwd, &["merge-base", head, target_tip], &crate::git::RunOpts::default()).ok()?;
    // Exit 1 with no output: no merge base. Anything else (a commit unknown, a failure) is not this break.
    (r.code == 1 && r.out.trim().is_empty() && r.err.trim().is_empty()).then(|| LinkBreak::NoCommonHistory { branch: branch.map(str::to_string), target: target.to_string() })
}

/// The workspace root `root` as [`crate::gitinfo::find_repo`] found it is not the main checkout of `repo` (a `.git`
/// file whose git dir is gone is never the main checkout).
pub fn is_main_checkout(repo: &RepoInfo) -> bool {
    repo.git_dir == repo.common_dir && repo.workspace_root.join(".git").is_dir() && repo.git_dir.join("HEAD").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git").current_dir(cwd).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").status().unwrap().success();
        assert!(ok, "git {args:?}");
    }

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let main = real_path_loose(t.path()).join("main");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        fs::write(main.join("a.txt"), "a\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "a"]);
        (t, main)
    }

    #[test]
    fn a_healthy_worktree_and_the_main_checkout_are_not_broken() {
        let (_t, main) = repo();
        let wt = main.parent().unwrap().join("wt");
        git(&main, &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()]);
        assert_eq!(check(&main, &main.join(".git")), None);
        assert_eq!(check(&wt, &main.join(".git")), None);
    }

    #[test]
    fn each_kind_of_break() {
        let (t, main) = repo();
        let common = main.join(".git");
        let wt = main.parent().unwrap().join("wt");
        git(&main, &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()]);
        // A new orphan branch is not a break (once HEAD has moved since the worktree was added: right after `git
        // worktree add`, an orphan looks like a deleted branch).
        git(&wt, &["checkout", "-q", "-b", "other"]);
        git(&wt, &["checkout", "-q", "--orphan", "fresh"]);
        assert_eq!(check(&wt, &common), None);
        git(&wt, &["checkout", "-q", "-f", "wt"]);
        // The branch deleted under it.
        git(&main, &["update-ref", "-d", "refs/heads/wt"]);
        assert_eq!(check(&wt, &common), Some(LinkBreak::BranchMissing { branch: "wt".into() }));
        // Its git dir gone.
        fs::remove_dir_all(common.join("worktrees").join("wt")).unwrap();
        let b = check(&wt, &common).unwrap();
        assert_eq!(b.why(), "gitdir_missing", "{b:?}");
        assert!(b.sentence(&wt.to_string_lossy(), &repo_name(&common)).contains("which is missing"));
        // A folder that is a repository of its own.
        let other = t.path().join("other");
        fs::create_dir(&other).unwrap();
        git(&other, &["init", "-q"]);
        assert_eq!(check(&other, &common).map(|b| b.why()), Some("other_repository"));
        // No .git at all.
        let none = t.path().join("none");
        fs::create_dir(&none).unwrap();
        assert_eq!(check(&none, &common), Some(LinkBreak::NoGit));
    }

    #[test]
    fn unrelated_history() {
        let (_t, main) = repo();
        let wt = main.parent().unwrap().join("wt");
        git(&main, &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()]);
        git(&wt, &["checkout", "-q", "--orphan", "root"]);
        git(&wt, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "root"]);
        let head = crate::git::rev_parse(&wt, "HEAD").unwrap();
        let tip = crate::git::rev_parse(&main, "refs/heads/main").unwrap();
        assert_eq!(check_history(&wt, &head, Some("root"), "main", &tip).map(|b| b.why()), Some("no_common_history"));
        assert_eq!(check_history(&main, &tip, Some("main"), "main", &tip), None);
    }
}
