//! Which repository and which store, as the hook and the capture commands resolve them: the
//! repository from its `.git` files (no git process), its state directory, and "enabled" (the directory exists).
//! The context itself is mascc-stig-git's; this module opens its store.

use mascc_stig_core::home::write_repo_info;
use mascc_stig_store::{SqliteStore, StoreError, StoreOptions};
use std::fs;

pub use mascc_stig_core::clock::iso;
pub use mascc_stig_core::home::log_error;
pub use mascc_stig_git::context::{cwd, resolve_context, RepoContext};

/// Enable mascc for the repository (idempotent) and open its store (src/context.ts initStore).
pub fn init_store(ctx: &mut RepoContext) -> Result<SqliteStore, StoreError> {
    fs::create_dir_all(&ctx.data_dir).map_err(|e| StoreError::Other(e.to_string()))?;
    shared_objects(ctx)?;
    write_repo_info(&ctx.data_dir, &ctx.repo.common_dir, &iso(mascc_stig_core::clock::wall_ms()));
    SqliteStore::open(&ctx.db_path, StoreOptions::default())
}

/// Under `$MASCC_STORE`, the store's object database (made once): from then on every object mascc makes goes there,
/// none into the repository (mascc-stig-git `git::in_store`).
fn shared_objects(ctx: &RepoContext) -> Result<(), StoreError> {
    if mascc_stig_core::home::shared_store().is_some() {
        crate::sync::objects_dir(&ctx.data_dir).map_err(|e| StoreError::Other(e.to_string()))?;
    }
    Ok(())
}

/// For commands that need an enabled repository: resolve it and open its store (expiring the leases that ran out),
/// or say why not on stderr (None: the caller exits 1).
pub fn require_enabled() -> Result<Option<(RepoContext, SqliteStore)>, StoreError> {
    require_enabled_in(&cwd())
}

/// [`require_enabled`] for the repository containing `dir` (a host's `--repo`, `MASCC_REPO`).
pub fn require_enabled_in(dir: &std::path::Path) -> Result<Option<(RepoContext, SqliteStore)>, StoreError> {
    let Some(ctx) = resolve_context(dir) else {
        eprintln!("mascc: not inside a git repository: {}", dir.display());
        return Ok(None);
    };
    if !ctx.is_enabled() {
        eprintln!("mascc: not enabled for this repo (run `mascc setup`): {}", mascc_stig_core::home::not_set_up_cause(&ctx.repo.common_dir));
        return Ok(None);
    }
    shared_objects(&ctx)?;
    let db = SqliteStore::open(&ctx.db_path, StoreOptions::default())?;
    if let Err(e) = mascc_stig_store::lease::expire_leases(&db, mascc_stig_core::clock::now_ms()) {
        log_error(Some(&ctx.data_dir), &e.to_string());
    }
    abandon_idle_attached(&ctx, &db);
    Ok(Some((ctx, db)))
}

/// Abandon the attached works nothing was heard of for `lease.abandon_attached_after` (spec/store.md §7.4): every
/// command that opens the store, as for lease expiry. Errors are logged.
pub fn abandon_idle_attached(ctx: &RepoContext, db: &SqliteStore) {
    if ctx.attached.is_empty() {
        return;
    }
    let after = mascc_stig_core::load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir).unwrap_or_else(|_| mascc_stig_core::default_policy()).lease_abandon_attached_ms;
    if let Some(after) = after {
        if let Err(e) = mascc_stig_check::attached::abandon_idle(db, ctx, after, mascc_stig_core::clock::now_ms()) {
            log_error(Some(&ctx.data_dir), &e.to_string());
        }
    }
}

/// The folder `cwd` is in, when it is a git worktree of an enabled repository whose link to it is broken: its
/// git dir is gone (pruned, or the repository replaced or re-initialised under it), or its branch is
/// gone. Files only, no git process (the hook asks at every event).
#[derive(Debug, Clone)]
pub struct BrokenHere {
    pub link: mascc_stig_git::git_worktree::link::LinkBreak,
    /// The sentence for a person.
    pub sentence: String,
    /// The worktree's folder, and the state directory of the repository it was a worktree of.
    pub root: std::path::PathBuf,
    pub data_dir: std::path::PathBuf,
}

pub fn broken_here(cwd: &std::path::Path) -> Option<BrokenHere> {
    use mascc_stig_git::git_worktree::link;
    if mascc_stig_git::gitinfo::overlay_of(cwd).is_some() {
        return None; // an attached directory: never a worktree of the repository
    }
    let r = mascc_stig_git::gitinfo::find_repo(cwd)?;
    if link::is_main_checkout(&r) || mascc_stig_git::clone::config_of(&r).is_some() {
        return None;
    }
    // A bare repository (a host's state repository, its hooks run from it) is its own git dir: no linked worktree.
    if r.git_dir == r.common_dir && r.git_dir.join("HEAD").is_file() {
        return None;
    }
    // A linked worktree: its common dir, or, its git dir gone, the repository it was a worktree of.
    let common = if r.git_dir.join("HEAD").is_file() { r.common_dir.clone() } else { mascc_stig_git::gitinfo::lost_worktree_common_dir(&r.git_dir)? };
    let data_dir = mascc_stig_core::home::state_dir_for(&common);
    if !data_dir.exists() {
        return None;
    }
    let b = link::check(&r.workspace_root, &common)?;
    let sentence = b.sentence(&r.workspace_root.to_string_lossy(), &link::repo_name(&common));
    Some(BrokenHere { link: b, sentence, root: r.workspace_root, data_dir })
}
