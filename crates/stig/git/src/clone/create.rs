//! Making, registering and removing clones; the repository's shared remote.
//!
//! **The remote.** Every clone of a repository shares one remote: the first clone fixes it, and a later one that names
//! another is refused. By default (no `--remote`) it is a bare repository mascc creates in the repository's state
//! directory (`<state dir>/remote.git`), next to the store. mascc does not default to the repository's own `origin`:
//! landing a clone pushes to the remote's target branch, and pushing to a shared origin (a hosting service) is a
//! publication mascc must not make unless asked; `--remote <path or URL>` names the origin (or any other) when that is
//! what is wanted. The coordinator's checkout keeps its target branch in step with the remote's (remote.rs).

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use mascc_stig_core::home::repo_key;
use mascc_stig_core::workspace::{derive_id, this_machine, Workspace, CLONE};

use crate::git::{git, git_maybe, rev_parse, GitError};
use crate::gitinfo::{find_repo, main_root, real_path_loose, RepoInfo};

use super::remote::{ls_remote, RemoteTarget};
use super::wip::{publish, wip_ref};
use super::{config_of, follow_local_target, index, update_index, IndexEntry};
use mascc_stig_core::workspace::Target;

/// What can go wrong making, registering or removing a clone.
#[derive(Debug)]
pub enum CloneError {
    /// A precondition, with the message to show.
    Invalid(String),
    Git(GitError),
    Io(io::Error),
}

impl fmt::Display for CloneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CloneError::Invalid(m) => f.write_str(m),
            CloneError::Git(e) => write!(f, "{e}"),
            CloneError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CloneError {}

impl From<GitError> for CloneError {
    fn from(e: GitError) -> Self {
        CloneError::Git(e)
    }
}

impl From<io::Error> for CloneError {
    fn from(e: io::Error) -> Self {
        CloneError::Io(e)
    }
}

/// The coordinator's checkout of the repository `coord` (its main worktree).
pub fn coordinator_root(coord: &RepoInfo) -> PathBuf {
    main_root(coord).unwrap_or_else(|| coord.workspace_root.clone())
}

/// A remote as given: a URL as it is; a path made absolute (and real, if it exists).
fn normalize_remote(given: &str) -> String {
    let is_url = given.contains("://") || (given.contains(':') && !given.starts_with('/') && !given.starts_with('.'));
    if is_url {
        return given.to_string();
    }
    let p = Path::new(given);
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    real_path_loose(abs).to_string_lossy().into_owned()
}

/// The repository's shared remote: the one its clones already share, else `given`, else a bare repository in its
/// state directory (created, with the target's history pushed to it). A path that doesn't exist is created as a bare
/// repository.
pub fn shared_remote(coord: &RepoInfo, data_dir: &Path, given: Option<&str>, target: &str) -> Result<String, CloneError> {
    let ix = index(data_dir);
    let given = given.map(normalize_remote);
    if let Some(r) = ix.remote {
        if let Some(g) = &given {
            if *g != r {
                return Err(CloneError::Invalid(format!("this repository's clones share the remote {r}; a clone can't use another ({g})")));
            }
        }
        return Ok(r);
    }
    let remote = given.unwrap_or_else(|| data_dir.join("remote.git").to_string_lossy().into_owned());
    let is_path = remote.starts_with('/');
    if is_path && !Path::new(&remote).exists() {
        fs::create_dir_all(&remote)?;
        git(&remote, &["init", "-q", "--bare"])?;
        git(&remote, &["symbolic-ref", "HEAD", &format!("refs/heads/{target}")])?;
    }
    let remote = if is_path { real_path_loose(&remote).to_string_lossy().into_owned() } else { remote };
    let root = coordinator_root(coord);
    update_index(data_dir, |ix| {
        ix.remote.get_or_insert_with(|| remote.clone());
        ix.coordinator = Some(root.to_string_lossy().into_owned());
    })?;
    Ok(index(data_dir).remote.unwrap_or(remote))
}

/// A new clone.
#[derive(Debug, Clone)]
pub struct NewClone<'a> {
    /// Its directory (must not exist, or be empty).
    pub path: &'a Path,
    /// The branch it works on (new; the coordinator gets one of the same name, at the base).
    pub branch: &'a str,
    /// What it starts from: a commit-ish of the coordinator's repository.
    pub from: &'a str,
    /// The branch its work lands on.
    pub target: &'a str,
    /// The shared remote (see [`shared_remote`]).
    pub remote: Option<&'a str>,
}

/// A clone mascc made.
#[derive(Debug, Clone)]
pub struct Created {
    pub workspace: Workspace,
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    pub remote: String,
}

/// A new clone id: unique on this machine and across machines (the machine is part of the workspace id too).
fn new_clone_id(path: &Path) -> String {
    let seed = format!("{}\n{}\n{}\n{:?}", path.display(), std::process::id(), mascc_stig_core::clock::wall_ms(), std::time::Instant::now());
    mascc_stig_core::home::sha1_hex(seed.as_bytes())[..16].to_string()
}

/// The workspace id of a clone with this clone id, on this machine.
pub fn clone_workspace_id(clone_id: &str) -> String {
    derive_id(CLONE, this_machine(), clone_id)
}

/// Write the `[mascc]` section of a clone's config.
fn configure(root: &Path, ws_id: &str, clone_id: &str, repository: &str, coordinator: &Path, target: &str) -> Result<(), CloneError> {
    let root = root.to_string_lossy();
    for (k, v) in [
        ("mascc.workspace", ws_id),
        ("mascc.cloneid", clone_id),
        ("mascc.repository", repository),
        ("mascc.coordinator", &coordinator.to_string_lossy()),
        ("mascc.machine", this_machine()),
        ("mascc.target", target),
    ] {
        git(root.as_ref(), &["config", k, v])?;
    }
    Ok(())
}

/// Make a clone of the repository's shared remote at `n.path`, on a new branch from `n.from`, and publish its first
/// state. The caller records it in the store (and copies the agents' hook files).
pub fn create(coord: &RepoInfo, data_dir: &Path, n: &NewClone<'_>) -> Result<Created, CloneError> {
    let root = coordinator_root(coord);
    let remote = shared_remote(coord, data_dir, n.remote, n.target)?;
    let Some(base) = rev_parse(&root, &format!("{}^{{commit}}", n.from)) else {
        return Err(CloneError::Invalid(format!("{} is not a commit of this repository", n.from)));
    };
    if rev_parse(&root, &format!("refs/heads/{}", n.branch)).is_some() {
        return Err(CloneError::Invalid(format!("a branch named {} already exists", n.branch)));
    }
    if n.path.exists() && fs::read_dir(n.path).map(|mut d| d.next().is_some()).unwrap_or(true) {
        return Err(CloneError::Invalid(format!("{} already exists", n.path.display())));
    }
    // The remote has the target (the coordinator's branch is pushed if the remote lacks it) and the base.
    let tip = RemoteTarget::new(&root, &remote, n.target).tip();
    let clone_id = new_clone_id(n.path);
    let ws_id = clone_workspace_id(&clone_id);
    let base_ref = format!("refs/mascc/base/{ws_id}");
    let pushed_base = tip.as_deref() != Some(base.as_str());
    if pushed_base {
        git(&root, &["push", "-q", "--no-verify", &remote, &format!("{base}:{base_ref}")])?;
    }
    if let Some(parent) = n.path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = n.path.parent().unwrap_or(Path::new("/"));
    git(parent, &["clone", "-q", "--no-checkout", "--origin", "origin", &remote, &n.path.to_string_lossy()])?;
    let path = real_path_loose(n.path);
    let at = path.to_string_lossy().into_owned();
    if pushed_base {
        git(&at, &["fetch", "-q", "--no-tags", "origin", &format!("+{base_ref}:{base_ref}")])?;
    }
    git(&at, &["checkout", "-q", "-b", n.branch, &base])?;
    if pushed_base {
        let _ = git_maybe(&at, &["update-ref", "-d", &base_ref]);
        let _ = git_maybe(&root, &["push", "-q", "--no-verify", &remote, &format!(":{base_ref}")]);
    }
    let repository = repo_key(&coord.common_dir);
    configure(&path, &ws_id, &clone_id, &repository, &root, n.target)?;
    follow_local_target(&at, n.target);
    // The branch name is the clone's in the coordinator too (a landing finds the work's commits there).
    git(&root, &["update-ref", &format!("refs/heads/{}", n.branch), &base])?;
    let ws = Workspace { id: ws_id.clone(), repository, kind: CLONE.into(), machine: this_machine().into(), locator: at.clone() };
    update_index(data_dir, |ix| {
        ix.clones.retain(|c| c.id != ws_id);
        ix.clones.push(IndexEntry { id: ws_id.clone(), path: at.clone(), machine: this_machine().into(), branch: Some(n.branch.to_string()), target: Some(n.target.to_string()), kind: None });
    })?;
    if let mascc_stig_core::workspace::Published::Failed(e) = publish(&ws, 0) {
        return Err(CloneError::Invalid(format!("the clone was made, but its state could not be pushed to the remote: {e}")));
    }
    Ok(Created { workspace: ws, path, branch: n.branch.to_string(), base, remote })
}

/// Register a clone a harness made (with plain `git clone` of the repository's shared remote, as `origin`): mascc
/// writes its `[mascc]` section, adds it to the index and publishes its state. A clone mascc already knows is
/// returned as it is. The first clone of a repository fixes the shared remote (its `origin`).
pub fn adopt(coord: &RepoInfo, data_dir: &Path, path: &Path, target: &str) -> Result<Workspace, CloneError> {
    let Some(repo) = find_repo(path) else { return Err(CloneError::Invalid(format!("not a git clone: {}", path.display()))) };
    let repository = repo_key(&coord.common_dir);
    let at = repo.workspace_root.to_string_lossy().into_owned();
    if repo.common_dir == coord.common_dir {
        return Err(CloneError::Invalid(format!("{at} is a worktree of this repository, not a clone (its kind is git-worktree)")));
    }
    if repo.git_dir != repo.common_dir {
        return Err(CloneError::Invalid(format!("{at} is a git worktree, not a clone")));
    }
    if let Some(cfg) = config_of(&repo) {
        if cfg.repository != repository {
            return Err(CloneError::Invalid(format!("{at} is a clone of another repository")));
        }
        return Ok(Workspace { id: cfg.workspace, repository, kind: cfg.kind, machine: cfg.machine, locator: at });
    }
    let Some(url) = git_maybe(&at, &["config", "--get", "remote.origin.url"]) else {
        return Err(CloneError::Invalid(format!("{at} has no remote named origin: a clone's origin is the repository's shared remote")));
    };
    let url = if url.starts_with('/') || url.starts_with('.') { normalize_remote(&Path::new(&at).join(&url).to_string_lossy()) } else { url };
    shared_remote(coord, data_dir, Some(&url), target)?;
    let clone_id = new_clone_id(&repo.workspace_root);
    let ws_id = clone_workspace_id(&clone_id);
    let root = coordinator_root(coord);
    configure(&repo.workspace_root, &ws_id, &clone_id, &repository, &root, target)?;
    let branch = crate::gitinfo::read_head(&repo).branch;
    let ws = Workspace { id: ws_id.clone(), repository, kind: CLONE.into(), machine: this_machine().into(), locator: at.clone() };
    update_index(data_dir, |ix| {
        ix.clones.retain(|c| c.id != ws_id);
        ix.clones.push(IndexEntry { id: ws_id.clone(), path: at.clone(), machine: this_machine().into(), branch: branch.clone(), target: Some(target.to_string()), kind: None });
    })?;
    if let mascc_stig_core::workspace::Published::Failed(e) = publish(&ws, 0) {
        return Err(CloneError::Invalid(format!("the clone's state could not be pushed to the remote: {e}")));
    }
    Ok(ws)
}

/// What [`remove`] did.
#[derive(Debug, Clone, Default)]
pub struct Removed {
    /// The clone's directory was deleted.
    pub files: bool,
    /// The coordinator's branch of the clone was deleted (it had no commits beyond its base).
    pub branch_deleted: Option<String>,
    /// It was kept (it has commits of its own: they may still be landing, or have landed).
    pub branch_kept: Option<String>,
}

/// Remove a clone: its work-in-progress ref (on the remote and in the coordinator), its entry in the index, and, when
/// `files` and it is on this machine and is that clone, its directory. The coordinator's branch of it is deleted when
/// it has no commits beyond `base` (what it was made from), as a git worktree's branch is.
pub fn remove(coord: &RepoInfo, data_dir: &Path, ws: &Workspace, files: bool, base: Option<&str>) -> Result<Removed, CloneError> {
    let root = coordinator_root(coord);
    let ix = index(data_dir);
    let mut out = Removed::default();
    if let Some(remote) = &ix.remote {
        let r = wip_ref(&ws.id);
        if ls_remote(&root, remote, &r).ok().flatten().is_some() {
            let _ = git_maybe(&root, &["push", "-q", "--no-verify", remote, &format!(":{r}")]);
        }
        let _ = git_maybe(&root, &["update-ref", "-d", &r]);
    }
    let branch = ix.entry(&ws.id).and_then(|e| e.branch.clone());
    if files && ws.is_here() && find_repo(&ws.locator).and_then(|r| config_of(&r)).is_some_and(|c| c.workspace == ws.id) {
        fs::remove_dir_all(&ws.locator)?;
        out.files = true;
    }
    let target = ix.entry(&ws.id).and_then(|e| e.target.clone());
    if let (Some(b), Some(base)) = (branch, base) {
        let refname = format!("refs/heads/{b}");
        if Some(b.as_str()) != target.as_deref() {
            if let Some(tip) = rev_parse(&root, &refname) {
                if crate::git::is_ancestor(&root, &tip, base) {
                    let _ = git_maybe(&root, &["update-ref", "-d", &refname, &tip]);
                    out.branch_deleted = Some(b);
                } else {
                    out.branch_kept = Some(b);
                }
            }
        }
    }
    update_index(data_dir, |ix| ix.clones.retain(|c| c.id != ws.id))?;
    Ok(out)
}
