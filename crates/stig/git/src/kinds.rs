//! The kinds of workspace this build has, by name: mascc-stig-core's registry, with `git-worktree`, `clone`, `sandbox` and `attached` in it. mascc's logic
//! reaches a workspace (its content, its sync, the target, whether it is still there) only through these.

use std::sync::Arc;

use mascc_stig_core::workspace::{Content, Workspace, WorkspaceKind};

/// The kind named `name` (None: this build has no such kind).
pub fn get(name: &str) -> Option<Arc<dyn WorkspaceKind>> {
    register();
    mascc_stig_core::workspace::kind(name)
}

/// Put this build's kinds in the process's registry (once).
fn register() {
    crate::git_worktree::kind();
    crate::clone::kind();
    crate::sandbox::kind();
    crate::attached::kind();
}

/// The kind of `ws`.
pub fn of(ws: &Workspace) -> Option<Arc<dyn WorkspaceKind>> {
    get(&ws.kind)
}

/// The kind a local caller's path is resolved by (a hook's cwd, a command's directory, an SDK `begin` given a path):
/// `git-worktree`.
pub fn local() -> Arc<dyn WorkspaceKind> {
    crate::git_worktree::kind()
}

/// The id of the workspace of the local kind whose locator (its root directory) is `root`, on this machine. Only an id:
/// for store lookups by a directory a local caller is in.
pub fn local_id(root: &str) -> String {
    local().id(mascc_stig_core::this_machine(), root)
}

/// The id of the workspace on this machine whose root is `root`, for a caller in it (a hook's cwd, a command's
/// directory): a clone's own config names its id; any other root is the local kind's.
pub fn id_at(root: &str) -> String {
    here_at(root).or_else(|| attached_at(root)).map(|w| w.id).unwrap_or_else(|| local_id(root))
}

/// The attached workspace whose root is `root`, among those this process knows (None: not one).
pub fn attached_at(root: &str) -> Option<Workspace> {
    let ws = crate::attached::AttachedKind.resolve(root)?;
    (ws.locator == root || crate::gitinfo::real_path_loose(root).to_string_lossy() == ws.locator).then_some(ws)
}

/// The clone whose root is `root`, for a caller in it (None: not a clone mascc knows).
pub fn here_at(root: &str) -> Option<Workspace> {
    let ws = crate::clone::CloneKind.resolve_root(std::path::Path::new(root))?;
    (ws.locator == root || crate::gitinfo::real_path_loose(root).to_string_lossy() == ws.locator).then_some(ws)
}

/// The uncommitted changes of the workspace at `root` (see mascc-stig-core `Content::status`), for a caller in it: its own
/// files (a clone's processes read their own directory; another workspace reads a clone only through its kind).
pub fn local_status(root: &str) -> Option<String> {
    if here_at(root).is_some() || attached_at(root).is_some() {
        return crate::git_worktree::files::worktree_changes(root);
    }
    local().resolve(root).and_then(|ws| content(&ws))?.status()
}

/// The names of the kinds, sorted.
pub fn names() -> Vec<String> {
    register();
    mascc_stig_core::workspace::kind_names()
}

/// The current state of `ws`, through its kind (None: gone, unreachable, or of a kind this build doesn't have).
pub fn content(ws: &Workspace) -> Option<Box<dyn Content>> {
    of(ws)?.content(ws)
}

/// The current state of `ws` for its own processes (the hook in it, a command run in it, a `Work` that records its
/// files): its directory, as they read and record it, when it is on this machine; else as [`content`]. A clone's
/// published state lags its last write by up to the publish interval; its own processes never need to wait for that.
pub fn own_content(ws: &Workspace) -> Option<Box<dyn Content>> {
    if ws.kind == mascc_stig_core::workspace::ATTACHED {
        return content(ws);
    }
    if ws.is_here() && std::path::Path::new(&ws.locator).join(".git").exists() {
        return Some(Box::new(crate::git_worktree::Files::new(&ws.locator)));
    }
    content(ws)
}

/// The branch `ws` is on: read where it is when it is on this machine, else from what its kind published (a clone of
/// another machine: its work-in-progress commit). Never a directory of another machine.
pub fn branch_of(ws: &Workspace) -> Option<String> {
    if ws.is_here() {
        return crate::target::branch_at(&ws.locator);
    }
    content(ws)?.branch()
}

/// Whether `ws` is still there, as its kind says (false for a kind this build doesn't have).
pub fn exists(ws: &Workspace) -> bool {
    of(ws).is_some_and(|k| k.exists(ws))
}

/// Publish `ws`'s current state for the coordinator (see mascc-stig-core `WorkspaceKind::publish`), by its kind. For the
/// workspace's own processes: the hook after a recorded write, its commands.
pub fn publish(ws: &Workspace, interval_ms: i64) -> mascc_stig_core::workspace::Published {
    match of(ws) {
        Some(k) => k.publish(ws, interval_ms),
        None => mascc_stig_core::workspace::Published::NotNeeded,
    }
}
