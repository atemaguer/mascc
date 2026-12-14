//! Which repository and which store: the repository from its `.git` files (no git
//! process), its state directory, and "enabled" (the directory exists). One type for every crate above this one.

use mascc_stig_core::home::state_dir_for;
use std::path::{Path, PathBuf};

use crate::git_worktree::list_worktrees;
use crate::gitinfo::{find_repo, RepoInfo};

#[derive(Debug, Clone)]
pub struct RepoContext {
    /// The coordinator's repository: where the store's repository is checked out, and where mascc runs git for it (a
    /// landing's candidate, the target). For a directory inside one of its clones, the clone's coordinator.
    pub repo: RepoInfo,
    /// `$MASCC_HOME/repos/<repo>-<id>` (mascc-stig-core's home): its existence means mascc is enabled for this repository.
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    /// Every workspace root of the repository on this machine (real paths): its git worktrees, then its clones.
    pub workspaces: Vec<PathBuf>,
    /// The repository's clones on this machine, by root (from its state directory's index; `clone::index`).
    pub clones: Vec<(PathBuf, mascc_stig_core::Workspace)>,
    /// The clone the context was resolved in, when it was resolved in one (its root).
    pub in_clone: Option<PathBuf>,
    /// The repository's attached workspaces on this machine, by root (from its state directory: `attached`); their
    /// directories read through mascc's private git dirs from here on in this process. Not in [`RepoContext::workspaces`]:
    /// nothing mascc does to its own workspaces (hooks installed, worktrees listed) is done to a host's directory; only
    /// finding the workspace of a path ([`RepoContext::roots`]) sees them.
    pub attached: Vec<(PathBuf, mascc_stig_core::Workspace)>,
}

impl RepoContext {
    /// The context for the repository containing `dir`, or None outside a git repository. Inside a clone mascc made
    /// or registered (its `.git/config` names its coordinator), the coordinator's repository, with the clone as the
    /// workspace the context was resolved in.
    pub fn resolve(dir: &Path) -> Option<RepoContext> {
        let found = find_repo(dir)?;
        let (repo, in_clone) = match crate::clone::config_of(&found) {
            Some(cfg) => match cfg.coordinator.as_deref().and_then(find_repo) {
                Some(coord) => (coord, Some(found.workspace_root.clone())),
                None => (found, None),
            },
            None => (found, None),
        };
        let data_dir = state_dir_for(&repo.common_dir);
        let mut workspaces = list_worktrees(&repo.common_dir);
        let repository = mascc_stig_core::home::repo_key(&repo.common_dir);
        let ix = crate::clone::index(&data_dir);
        let mut clones: Vec<(PathBuf, mascc_stig_core::Workspace)> = ix.here().map(|e| (PathBuf::from(&e.path), crate::clone::workspace_of(&repository, e))).collect();
        if let Some(root) = &in_clone {
            if !clones.iter().any(|(r, _)| r == root) {
                // A clone whose entry is not (yet) in the index: its own config says which it is.
                if let Some(ws) = crate::clone::CloneKind.resolve_root(root) {
                    clones.push((root.clone(), ws));
                }
            }
        }
        let attached: Vec<(PathBuf, mascc_stig_core::Workspace)> =
            crate::attached::list(&data_dir).into_iter().filter(|a| a.machine == mascc_stig_core::this_machine()).map(|a| (PathBuf::from(&a.root), a.workspace())).collect();
        if !clones.is_empty() {
            for (r, _) in &clones {
                if !workspaces.contains(r) {
                    workspaces.push(r.clone());
                }
            }
            // The main checkout first, then every other workspace by its directory's name, whatever its kind (as git
            // lists its worktrees).
            let main = crate::gitinfo::main_root(&repo);
            let (mut first, mut rest): (Vec<PathBuf>, Vec<PathBuf>) = workspaces.into_iter().partition(|w| Some(w) == main.as_ref());
            rest.sort_by(|a, b| a.file_name().cmp(&b.file_name()).then_with(|| a.cmp(b)));
            first.extend(rest);
            workspaces = first;
        }
        Some(RepoContext { db_path: data_dir.join("state.db"), data_dir, repo, workspaces, clones, in_clone, attached })
    }

    pub fn is_enabled(&self) -> bool {
        self.data_dir.exists()
    }

    /// The coordinator's checkout the context was resolved for (`ctx.repo.workspaceRoot`), as a string: where mascc
    /// runs git for the repository.
    pub fn cwd(&self) -> String {
        self.repo.workspace_root.to_string_lossy().into_owned()
    }

    /// The workspace on this machine whose root is `root` (one of [`RepoContext::workspaces`]): a clone of the index,
    /// else a git worktree.
    pub fn workspace_at(&self, root: &Path) -> mascc_stig_core::Workspace {
        if let Some((_, ws)) = self.clones.iter().chain(self.attached.iter()).find(|(r, _)| r == root) {
            return ws.clone();
        }
        crate::git_worktree::GitWorktree.at_root(&self.repo.common_dir, root)
    }

    /// The root of the workspace the context was resolved in.
    pub fn here_root(&self) -> &Path {
        self.in_clone.as_deref().unwrap_or(&self.repo.workspace_root)
    }

    /// The workspace the context was resolved in.
    pub fn here(&self) -> mascc_stig_core::Workspace {
        self.workspace_at(self.here_root())
    }

    /// The workspaces whose roots aren't the local kind's (clones, attached directories), by root: for mascc-stig-lang's extract.
    pub fn workspace_ids(&self) -> std::collections::HashMap<String, String> {
        self.clones.iter().chain(self.attached.iter()).map(|(r, ws)| (r.to_string_lossy().into_owned(), ws.id.clone())).collect()
    }

    /// The workspace on this machine that contains the directory `dir`, if any.
    pub fn workspace_of(&self, dir: &Path) -> Option<mascc_stig_core::Workspace> {
        crate::gitinfo::locate(dir, &self.roots()).map(|l| self.workspace_at(&l.workspace_root))
    }

    /// The roots a path may be in: [`RepoContext::workspaces`], then the attached directories.
    pub fn roots(&self) -> Vec<PathBuf> {
        self.workspaces.iter().cloned().chain(self.attached.iter().map(|(r, _)| r.clone())).collect()
    }

    /// The roots a path may be in, as strings (mascc-stig-lang's extract takes them so).
    pub fn workspace_strings(&self) -> Vec<String> {
        self.roots().iter().map(|p| p.to_string_lossy().into_owned()).collect()
    }

}

/// The context for the repository containing `dir`, or None outside a git repository.
pub fn resolve_context(dir: &Path) -> Option<RepoContext> {
    RepoContext::resolve(dir)
}

/// The current directory (`process.cwd()`).
pub fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
