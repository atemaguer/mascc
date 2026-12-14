//! Which repository and which store: the one `RepoContext` (mascc-stig-git's), and opening its store
//! (mascc-stig-hooks's `require_enabled`, with the commands' error type).

use mascc_stig_store::{SqliteStore, StoreOptions};
use std::path::{Path, PathBuf};

pub use mascc_stig_core::home::log_error;
pub use mascc_stig_git::context::{cwd, resolve_context, RepoContext};
pub use mascc_stig_git::gitinfo::{find_repo, read_head_dirs as read_head};

/// Map an absolute path to (workspace, relative path), longest prefix first.
pub fn locate(abs: &Path, roots: &[PathBuf]) -> Option<(PathBuf, String)> {
    mascc_stig_git::gitinfo::locate(abs, roots).map(|l| (l.workspace_root, l.rel))
}

/// Open the store of a context (commands: the 30 s wait).
pub fn open_store(path: &Path) -> Result<SqliteStore, crate::Error> {
    SqliteStore::open(path, StoreOptions::default()).map_err(crate::Error::from)
}

/// For commands that need an enabled repository: resolve it, or say why not (None: the caller exits 1).
pub fn require_enabled() -> Result<Option<(RepoContext, SqliteStore)>, crate::Error> {
    mascc_stig_hooks::context::require_enabled().map_err(crate::Error::from)
}

/// For a host's commands (`--task`, `--record`): the repository of `--repo`, else of `MASCC_REPO`, else of the current
/// directory, as [`require_enabled`].
pub fn require_enabled_for_host(repo: Option<&str>) -> Result<Option<(RepoContext, SqliteStore)>, crate::Error> {
    let given = repo.map(str::to_string).or_else(|| std::env::var("MASCC_REPO").ok().filter(|v| !v.trim().is_empty()));
    match given {
        Some(r) => mascc_stig_hooks::context::require_enabled_in(Path::new(&r)).map_err(crate::Error::from),
        None => require_enabled(),
    }
}

/// [`require_enabled_for_host`] for the commands that record (sync, `land --record`): under `$MASCC_STORE` the store is
/// made at its first use (spec/distributed.md §5).
pub fn require_store_for_host(repo: Option<&str>) -> Result<Option<(RepoContext, SqliteStore)>, crate::Error> {
    let given = repo.map(str::to_string).or_else(|| std::env::var("MASCC_REPO").ok().filter(|v| !v.trim().is_empty()));
    let dir = given.map(PathBuf::from).unwrap_or_else(cwd);
    mascc_stig_hooks::context::require_store_in(&dir, &format!("mascc {}", std::env::args().nth(1).unwrap_or_default())).map_err(crate::Error::from)
}
