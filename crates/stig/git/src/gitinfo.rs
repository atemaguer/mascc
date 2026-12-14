//! Git repository discovery without spawning git: hooks run on every tool call, so the
//! `.git` files are read directly (a `git rev-parse` costs ~10 ms each).

use std::fs;
use std::path::{Component, Path, PathBuf};

/// Where a repository's files are, for the workspace containing a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    /// Per-workspace git dir (holds HEAD).
    pub git_dir: PathBuf,
    /// Shared git dir across all workspaces (holds refs, objects).
    pub common_dir: PathBuf,
    /// Root of the workspace containing the start directory.
    pub workspace_root: PathBuf,
}

/// The branch and commit HEAD names.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HeadInfo {
    /// None when detached.
    pub branch: Option<String>,
    /// None on an unborn branch.
    pub commit: Option<String>,
}

/// `path.resolve`: absolute (against the current directory) and lexically normalised (`.` and `..` removed).
pub fn resolve(p: impl AsRef<Path>) -> PathBuf {
    let p = p.as_ref();
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(p) };
    normalize(&abs)
}

/// Lexical normalisation of an absolute path.
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// realpath of `p`, or of its nearest existing ancestor with the rest re-appended (for not-yet-created files).
pub fn real_path_loose(p: impl AsRef<Path>) -> PathBuf {
    let start = resolve(p);
    let mut cur = start.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(real) = fs::canonicalize(&cur) {
            let mut out = real;
            for r in rest.iter().rev() {
                out.push(r);
            }
            return out;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent.to_path_buf();
            }
            _ => return start,
        }
    }
}

/// Directories whose git is not their own `.git` but a git dir mascc keeps elsewhere (an attached workspace,
/// `crate::attached`): its root, its private git dir and the repository's common dir. Registered by the process
/// that learns of them (`RepoContext::resolve`, the kind); [`find_repo`] and every git mascc runs there use them.
fn overlays() -> &'static std::sync::RwLock<Vec<RepoInfo>> {
    static O: std::sync::OnceLock<std::sync::RwLock<Vec<RepoInfo>>> = std::sync::OnceLock::new();
    O.get_or_init(|| std::sync::RwLock::new(Vec::new()))
}

/// Make the directory `root` read as a worktree whose git dir is `git_dir` (a private git dir whose `commondir` names
/// the repository's `common_dir`), for this process: never its own `.git`, which belongs to another program.
pub fn register_overlay(root: &Path, git_dir: &Path, common_dir: &Path) {
    let info = RepoInfo { git_dir: git_dir.to_path_buf(), common_dir: common_dir.to_path_buf(), workspace_root: real_path_loose(root) };
    let mut o = overlays().write().unwrap_or_else(|e| e.into_inner());
    o.retain(|r| r.workspace_root != info.workspace_root && r.git_dir != info.git_dir);
    o.push(info);
}

/// Forget the overlay whose private git dir is `git_dir` (its attachment was closed or moved).
pub fn unregister_overlay(git_dir: &Path) {
    overlays().write().unwrap_or_else(|e| e.into_inner()).retain(|r| r.git_dir != git_dir);
}

/// The overlay containing `dir` (the deepest root), if `dir` is in a registered one.
pub fn overlay_of(dir: impl AsRef<Path>) -> Option<RepoInfo> {
    let o = overlays().read().unwrap_or_else(|e| e.into_inner());
    if o.is_empty() {
        return None;
    }
    let real = real_path_loose(dir);
    o.iter().filter(|r| real.starts_with(&r.workspace_root)).max_by_key(|r| r.workspace_root.as_os_str().len()).cloned()
}

/// The repository containing `start_dir`, found by walking up to a `.git` directory or file (in a registered overlay:
/// its private git dir).
pub fn find_repo(start_dir: impl AsRef<Path>) -> Option<RepoInfo> {
    if let Some(o) = overlay_of(start_dir.as_ref()) {
        return Some(o);
    }
    let mut dir = real_path_loose(start_dir);
    loop {
        let dotgit = dir.join(".git");
        match fs::metadata(&dotgit) {
            Ok(st) if st.is_dir() => return Some(RepoInfo { git_dir: dotgit.clone(), common_dir: dotgit, workspace_root: dir }),
            Ok(st) if st.is_file() => {
                if let Some(target) = fs::read_to_string(&dotgit).ok().as_deref().and_then(gitdir_line) {
                    let git_dir = real_path_loose(dir.join(target));
                    // Not a linked workspace (e.g. a submodule): gitDir is the common dir. A linked worktree whose git
                    // dir is gone stays a repository of its own here (none mascc knows); it is never a main checkout
                    // (git_worktree::link::is_main_checkout), and git_worktree::link says how it is broken.
                    let common_dir = fs::read_to_string(git_dir.join("commondir"))
                        .map(|c| real_path_loose(git_dir.join(c.trim())))
                        .unwrap_or_else(|_| git_dir.clone());
                    return Some(RepoInfo { git_dir, common_dir, workspace_root: dir });
                }
            }
            _ => {}
        }
        if is_bare_repo(&dir) {
            return Some(RepoInfo { git_dir: dir.clone(), common_dir: dir.clone(), workspace_root: dir });
        }
        match dir.parent() {
            Some(parent) if parent != dir => dir = parent.to_path_buf(),
            _ => return None,
        }
    }
}

/// Is `dir` a bare repository (`HEAD`, `objects`, `refs`, and `bare = true` in its `config`)? Its git dir, common dir
/// and "workspace root" are the directory itself: mascc runs git there, and it has no working tree.
pub fn is_bare_repo(dir: &Path) -> bool {
    if !dir.join("HEAD").is_file() || !dir.join("objects").is_dir() || !dir.join("refs").is_dir() {
        return false;
    }
    fs::read_to_string(dir.join("config")).is_ok_and(|c| c.lines().any(|l| l.split('=').map(str::trim).collect::<Vec<_>>() == ["bare", "true"]))
}

/// The common dir a linked worktree's missing git dir `<common>/worktrees/<name>` was in, when that directory still
/// is a repository's git dir (it has `HEAD`).
pub fn lost_worktree_common_dir(git_dir: &Path) -> Option<PathBuf> {
    if git_dir.exists() {
        return None;
    }
    let parent = git_dir.parent()?;
    let common = (parent.file_name()? == "worktrees").then(|| parent.parent())??;
    common.join("HEAD").is_file().then(|| common.to_path_buf())
}

/// The value of a `gitdir: <path>` line (the first that has one).
fn gitdir_line(text: &str) -> Option<String> {
    for line in text.split('\n') {
        if let Some(rest) = line.strip_prefix("gitdir:") {
            let v = rest.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// HEAD's branch and commit, from the files. A detached HEAD during a rebase belongs to the branch being rebased.
pub fn read_head(repo: &RepoInfo) -> HeadInfo {
    read_head_dirs(&repo.git_dir, &repo.common_dir)
}

/// [`read_head`] from the two directories (the main workspace's HEAD: both are the common dir).
pub fn read_head_dirs(git_dir: &Path, common_dir: &Path) -> HeadInfo {
    let Ok(head) = fs::read_to_string(git_dir.join("HEAD")) else { return HeadInfo::default() };
    let head = head.trim();
    if let Some(r) = head.strip_prefix("ref:") {
        let r = r.trim();
        let branch = r.strip_prefix("refs/heads/").unwrap_or(r).to_string();
        return HeadInfo { branch: Some(branch), commit: resolve_ref(git_dir, common_dir, r, 0) };
    }
    let commit = if head.is_empty() { None } else { Some(head.to_string()) };
    // Detached HEAD during a rebase still belongs to the branch being rebased: git records it in
    // rebase-merge/head-name (interactive / merge backend) or rebase-apply/head-name (apply backend).
    // Without this, an agent resolving rebase conflicts would be attributed to a separate
    // detached-HEAD transaction and its branch could no longer land (found by the benchmark).
    for d in ["rebase-merge", "rebase-apply"] {
        if let Ok(name) = fs::read_to_string(git_dir.join(d).join("head-name")) {
            if let Some(b) = name.trim().strip_prefix("refs/heads/") {
                return HeadInfo { branch: Some(b.to_string()), commit };
            }
        }
    }
    HeadInfo { branch: None, commit }
}

/// The commit a ref points to (`refs/heads/main`), read from the files: no git process.
pub fn read_ref(repo: &RepoInfo, r: &str) -> Option<String> {
    resolve_ref(&repo.git_dir, &repo.common_dir, r, 0)
}

fn resolve_ref(git_dir: &Path, common_dir: &Path, r: &str, depth: u32) -> Option<String> {
    if depth > 5 {
        return None;
    }
    for base in [git_dir, common_dir] {
        if let Ok(v) = fs::read_to_string(base.join(r)) {
            let v = v.trim();
            if let Some(next) = v.strip_prefix("ref:") {
                return resolve_ref(git_dir, common_dir, next.trim(), depth + 1);
            }
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    let packed = fs::read_to_string(common_dir.join("packed-refs")).ok()?;
    for line in packed.split('\n') {
        if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        if let Some(sp) = line.find(' ') {
            if sp > 0 && line[sp + 1..].trim() == r {
                return Some(line[..sp].to_string());
            }
        }
    }
    None
}

/// The root of the repository's own checkout (the main checkout), or None for a bare repository.
pub fn main_root(repo: &RepoInfo) -> Option<PathBuf> {
    if repo.common_dir.file_name().is_some_and(|n| n == ".git") {
        repo.common_dir.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

/// An absolute path mapped to its workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub workspace_root: PathBuf,
    /// Workspace-relative path with forward slashes.
    pub rel: String,
}

/// Map an absolute path to (workspace, relative path) using longest-prefix match, so nested workspaces win.
pub fn locate(abs_path: impl AsRef<Path>, workspace_roots: &[PathBuf]) -> Option<Located> {
    let real = real_path_loose(abs_path);
    let best = workspace_roots
        .iter()
        .filter(|root| real.starts_with(root))
        .max_by_key(|root| root.as_os_str().len())?;
    let rel = real.strip_prefix(best).ok()?;
    let rel = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
    Some(Located { workspace_root: best.clone(), rel })
}
