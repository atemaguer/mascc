//! The `git-worktree` kind of workspace: a git worktree of the coordinator's clone, on the
//! coordinator's machine. This module is the only code in mascc that knows a workspace can be a git worktree:
//!
//! - identity: the worktree containing a directory, on this machine ([`GitWorktree::resolve`]);
//! - snapshot and content: the worktree's files on disk, and git run in the worktree ([`Files`]);
//! - sync: merge the target in place ([`sync`]);
//! - land: fast-forward or `update-ref` of a branch of the clone, with the lock waits ([`target`]); once the
//!   repository has clones, the push to their shared remote that the `clone` kind lands with;
//! - liveness: the worktree's directory exists;
//! - and what only this kind has: creating, adopting, removing and pruning git worktrees ([`create`]), the
//!   per-worktree hook files ([`files`]), and the lock that `git worktree add`/`remove`/`prune` share.

pub mod create;
pub mod files;
pub mod inflight;
pub mod link;
pub mod sync;
pub mod target;

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use regex::Regex;

use mascc_stig_core::home::repo_key;
use mascc_stig_core::workspace::{this_machine, Content, ContentError, Hold, Hunk, SyncOutcome, Target, Workspace, WorkspaceKind, GIT_WORKTREE};

use crate::git::{git_bytes, git_maybe, lines, merge_base, parse_hunks, sort_js};
use crate::gitinfo::{find_repo, locate, normalize, read_head};
use crate::lock::{with_file_lock, LockError, STORE_BUSY};

/// The `git-worktree` kind.
#[derive(Debug, Clone, Copy, Default)]
pub struct GitWorktree;

/// The kind, registered in the process's registry (mascc-stig-core `workspace::register`) the first time it is asked for.
pub fn kind() -> Arc<dyn WorkspaceKind> {
    static KIND: OnceLock<Arc<dyn WorkspaceKind>> = OnceLock::new();
    KIND.get_or_init(|| {
        let k: Arc<dyn WorkspaceKind> = Arc::new(GitWorktree);
        mascc_stig_core::workspace::register(k.clone());
        k
    })
    .clone()
}

impl GitWorktree {
    /// The workspace of the worktree whose root is `root`, in the repository whose git common dir is `common_dir`.
    pub fn at_root(&self, common_dir: &Path, root: &Path) -> Workspace {
        self.at(&repo_key(common_dir), this_machine(), &root.to_string_lossy())
    }
}

impl WorkspaceKind for GitWorktree {
    fn name(&self) -> &str {
        GIT_WORKTREE
    }

    /// The worktree that contains the directory `pointer` (absolute), on this machine.
    fn resolve(&self, pointer: &str) -> Option<Workspace> {
        let repo = find_repo(pointer)?;
        let roots = list_worktrees(&repo.common_dir);
        let found = locate(pointer, &roots)?;
        Some(self.at_root(&repo.common_dir, &found.workspace_root))
    }

    /// Its files, while its directory exists.
    fn content(&self, ws: &Workspace) -> Option<Box<dyn Content>> {
        (ws.is_here() && Path::new(&ws.locator).exists()).then(|| Box::new(Files::new(&ws.locator)) as Box<dyn Content>)
    }

    fn sync(&self, ws: &Workspace, tip: &str, target: &str, deadline: i64, hold: Hold) -> SyncOutcome {
        sync::bring_in(&ws.locator, tip, target, deadline, hold, None)
    }

    fn busy(&self, ws: &Workspace) -> Option<String> {
        let repo = find_repo(&ws.locator)?;
        sync::in_progress_op(&repo.git_dir).map(str::to_string)
    }

    /// The local branch; once the repository has clones, the branch of their shared remote, which the local branch
    /// follows (one target for every kind: `clone::remote`).
    fn target(&self, repo: &Path, name: &str) -> Box<dyn Target> {
        crate::clone::remote::target_for(repo, name)
    }

    /// The worktree is still there: on this machine (another machine's worktree is not on this disk), its directory
    /// is a git checkout (it has `.git`).
    fn exists(&self, ws: &Workspace) -> bool {
        ws.is_here() && Path::new(&ws.locator).join(".git").exists()
    }

    /// Never a folder whose `.git` file names a git dir that is gone ([`link::is_main_checkout`]).
    fn is_main_checkout(&self, ws: &Workspace) -> bool {
        ws.is_here() && find_repo(&ws.locator).is_some_and(|r| link::is_main_checkout(&r))
    }
}

/// The files on disk in a worktree, and git run in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    pub root: PathBuf,
}

impl Files {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Files { root: root.into() }
    }
}

impl Content for Files {
    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ContentError> {
        let p = self.root.join(path);
        match std::fs::read(&p) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            // A directory is not a file.
            Err(_) if p.is_dir() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn exists(&self, path: &str) -> Result<bool, ContentError> {
        Ok(self.root.join(path).is_file())
    }

    fn modified_ms(&self, path: &str) -> Option<f64> {
        let t = std::fs::metadata(self.root.join(path)).ok()?.modified().ok()?;
        Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64() * 1000.0)
    }

    fn describe(&self) -> String {
        format!("worktree {}", self.root.display())
    }

    fn head(&self) -> Option<String> {
        read_head(&find_repo(&self.root)?).commit
    }

    fn branch(&self) -> Option<String> {
        read_head(&find_repo(&self.root)?).branch
    }

    fn base(&self, target_tip: &str, head: Option<&str>) -> Option<String> {
        worktree_base(&self.root, target_tip, &self.root, head)
    }

    fn changed_since(&self, commit: &str) -> Vec<String> {
        worktree_changed_files(&self.root, commit)
    }

    fn hunks_since(&self, commit: &str, path: &str) -> Vec<Hunk> {
        worktree_hunks(&self.root, commit, path)
    }

    fn all_hunks_since(&self, commit: &str) -> Option<std::collections::HashMap<String, Vec<Hunk>>> {
        crate::git::whole_diff(&self.root, &[commit])
    }

    fn status(&self) -> Option<String> {
        files::worktree_changes(&self.root)
    }

    fn snapshot(&self) -> Option<String> {
        snapshot(&self.root.to_string_lossy())
    }

    fn list_files(&self, under: &str) -> Option<Vec<String>> {
        let mut args = vec!["ls-files", "--cached", "--others", "--exclude-standard", "--"];
        if !under.is_empty() {
            args.push(under);
        }
        Some(git_maybe(&self.root, &args)?.split('\n').filter(|f| !f.is_empty()).map(str::to_string).collect())
    }

    fn grep(&self, pattern: &str, ignore_case: bool, pathspecs: &[String]) -> Option<Vec<String>> {
        let mut args: Vec<String> = vec!["grep".into(), "-l".into(), "-I".into(), "--no-color".into()];
        if ignore_case {
            args.push("-i".into());
        }
        args.extend(["-P".into(), "-e".into(), pattern.into(), "--untracked".into(), "--".into()]);
        args.extend(pathspecs.iter().cloned());
        match crate::git::git(&self.root, &args) {
            Ok(out) => Some(out.split('\n').filter(|l| !l.is_empty()).map(str::to_string).collect()),
            Err(e) if e.code == Some(1) => Some(vec![]), // no matches
            Err(_) => None,                              // bad regex for PCRE, …
        }
    }
}

/// The workspace as a commit (src/workspace-files.ts workspaceSnapshot): HEAD when the workspace is clean, else a commit
/// (parent HEAD, on no ref) of the working files as `git add -A` would stage them, made with a copy of the index.
fn snapshot(root: &str) -> Option<String> {
    let head = git_maybe(root, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    let dirty = files::worktree_changes(root)?;
    if dirty.is_empty() {
        return Some(head);
    }
    let tmp = tempfile::Builder::new().prefix("mascc-snapshot-").tempdir().ok()?;
    let index = tmp.path().join("index");
    if let Some(real) = git_maybe(root, &["rev-parse", "--path-format=absolute", "--git-path", "index"]) {
        if Path::new(&real).exists() {
            crate::git::copy_index_keeping_time(&real, &index).ok()?;
        }
    }
    let env: Vec<(&str, &OsStr)> = vec![("GIT_INDEX_FILE", index.as_os_str())];
    git_bytes(root, &["add", "-A", "--", "."], &env).ok()?;
    let tree = String::from_utf8_lossy(&git_bytes(root, &["write-tree"], &env).ok()?).trim().to_string();
    crate::git::analysis_commit(root, &tree, &[&head], "mascc: the workspace, for validation")
}




/// Run `f` holding the repository's worktree lock (`<data_dir>/worktree.lock`): concurrent `git worktree add` /
/// `remove` / `prune` break each other (one reads the other's half-written .git/worktrees/<name>). Only mascc processes
/// that add or remove a worktree take it, never a hook's store work. Without a data dir (mascc not enabled), no lock.
pub fn worktree_lock<T>(data_dir: &Path, f: impl FnOnce() -> T) -> Result<T, LockError> {
    if !data_dir.exists() {
        return Ok(f());
    }
    with_file_lock(&data_dir.join("worktree.lock"), STORE_BUSY, f)
}

/// Roots of all worktrees sharing `common_dir` (main worktree first), as real paths.
pub fn list_worktrees(common_dir: impl AsRef<Path>) -> Vec<PathBuf> {
    let common_dir = common_dir.as_ref();
    let mut roots = Vec::new();
    if common_dir.file_name().is_some_and(|n| n == ".git") {
        if let Some(parent) = common_dir.parent() {
            roots.push(parent.to_path_buf());
        }
    }
    let wt_dir = common_dir.join("worktrees");
    let mut names: Vec<String> = fs::read_dir(&wt_dir)
        .map(|it| it.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    crate::git::sort_js(&mut names);
    for name in names {
        // A stale or half-created worktree entry is skipped.
        let Ok(git_file) = fs::read_to_string(wt_dir.join(&name).join("gitdir")) else { continue };
        let gitdir = normalize(&wt_dir.join(&name).join(git_file.trim()));
        let Some(root) = gitdir.parent() else { continue };
        if let Ok(real) = fs::canonicalize(root) {
            roots.push(real);
        }
    }
    roots
}

/// What a worktree's work stands on, beyond HEAD (see [`worktree_op`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorktreeOp {
    pub head: Option<String>,
    /// The commits a merge in progress brings in (MERGE_HEAD).
    pub merging: Vec<String>,
    /// Whether a rebase is in progress (HEAD is then on the new base, while the branch still points at the old tip).
    pub rebasing: bool,
}

/// What a worktree's work stands on, beyond HEAD: the commits a merge in progress brings in (MERGE_HEAD: a merge stopped
/// on a conflict, or run with --no-commit), and whether a rebase is in progress. Read from the files, no git process.
pub fn worktree_op(worktree_root: impl AsRef<Path>) -> WorktreeOp {
    let Some(repo) = find_repo(worktree_root.as_ref()) else { return WorktreeOp::default() };
    static OID: OnceLock<Regex> = OnceLock::new();
    let oid = OID.get_or_init(|| Regex::new(r"^[0-9a-f]{40,64}$").unwrap());
    let merging = std::fs::read_to_string(repo.git_dir.join("MERGE_HEAD"))
        .map(|t| t.split('\n').map(|l| l.trim().to_string()).filter(|l| oid.is_match(l)).collect())
        .unwrap_or_default();
    let rebasing = ["rebase-merge", "rebase-apply"].iter().any(|d| repo.git_dir.join(d).exists());
    WorktreeOp { head: read_head(&repo).commit, merging, rebasing }
}

/// Where a worktree's own work starts with respect to the target: the merge base of `target_tip` with what the worktree
/// stands on (`tip`, else its HEAD). A merge in progress counts as done (the merge base with the merge it is making), so
/// what it brings in from the target is never the work's own change; during a rebase, HEAD (already on the new base).
pub fn worktree_base(cwd: impl AsRef<Path>, target_tip: &str, worktree_root: impl AsRef<Path>, tip: Option<&str>) -> Option<String> {
    let cwd = cwd.as_ref();
    let root = worktree_root.as_ref();
    let op = if root.exists() { worktree_op(root) } else { WorktreeOp::default() };
    let at = if op.rebasing || !op.merging.is_empty() { op.head.clone() } else { None }
        .or_else(|| tip.map(str::to_string))
        .or_else(|| op.head.clone())?;
    if !op.merging.is_empty() {
        let mut args = vec!["merge-base".to_string(), target_tip.to_string(), at.clone()];
        args.extend(op.merging.iter().cloned());
        return git_maybe(cwd, &args).or_else(|| merge_base(cwd, target_tip, &at));
    }
    merge_base(cwd, target_tip, &at)
}

/// Files changed in a worktree relative to a commit: committed + staged + unstaged changes, plus untracked
/// (non-ignored) files. Paths are relative to the worktree root, sorted, unique.
pub fn worktree_changed_files(worktree_root: impl AsRef<Path>, base: &str) -> Vec<String> {
    let root = worktree_root.as_ref();
    let mut set: Vec<String> = lines(git_maybe(root, &["diff", "--no-renames", "--name-only", base]));
    set.extend(lines(git_maybe(root, &["ls-files", "--others", "--exclude-standard"])));
    let uniq: HashSet<String> = set.into_iter().collect();
    let mut out: Vec<String> = uniq.into_iter().collect();
    sort_js(&mut out);
    out
}

/// Hunks of `path` between a commit and the worktree's current file (committed + uncommitted changes).
pub fn worktree_hunks(worktree_root: impl AsRef<Path>, base: &str, path: &str) -> Vec<Hunk> {
    parse_hunks(&git_maybe(worktree_root, &["diff", "--no-renames", "-U0", base, "--", path]).unwrap_or_default())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_data_dir_no_lock() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(worktree_lock(&dir.path().join("absent"), || 1).unwrap(), 1);
        assert!(!dir.path().join("absent").exists());
        assert_eq!(worktree_lock(dir.path(), || 2).unwrap(), 2);
        assert!(dir.path().join("worktree.lock").exists());
    }

    #[test]
    fn a_worktree_is_its_directory_on_this_machine() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::write(dir.join("f.txt"), "on disk").unwrap();
        let k = GitWorktree;
        let ws = k.at("r", this_machine(), &dir.to_string_lossy());
        let c = k.content(&ws).expect("the worktree exists");
        assert_eq!(c.read_text("f.txt").unwrap().as_deref(), Some("on disk"));
        assert!(c.modified_ms("f.txt").is_some());
        assert!(c.read("sub").unwrap().is_none() && !c.exists("nope").unwrap());
        assert!(k.content(&k.at("r", this_machine(), "/no/such/worktree")).is_none());
        assert!(k.content(&k.at("r", "another-machine", &dir.to_string_lossy())).is_none(), "another machine's files are not on this disk");
    }
}
