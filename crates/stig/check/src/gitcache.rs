//! Diffs for a validation, one diff per pair of versions instead of one per file: `diff_hunks(cwd, from, to, path)` and
//! `workspace_hunks(ws, base, path)` answer as one diff per file would (`git diff --no-renames -U0 … -- <path>`), from
//! one diff of every file. Commit-to-commit diffs are kept for the process (their objects never change); workspace
//! diffs (through the workspace's kind) only inside a `scope` (one validation), since the workspace may change between
//! two.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use mascc_stig_core::Workspace;
use mascc_stig_git::git::{whole_diff, Hunk};

type Files = Option<HashMap<String, Vec<Hunk>>>;

thread_local! {
    static DEPTH: RefCell<usize> = const { RefCell::new(0) };
    static WORKSPACE: RefCell<HashMap<(String, String), Files>> = RefCell::new(HashMap::new());
    static COMMITS: RefCell<HashMap<(String, String, String), Files>> = RefCell::new(HashMap::new());
}

/// Run `f` with workspace diffs kept until the outermost scope ends. Scopes nest.
pub fn scope<T>(f: impl FnOnce() -> T) -> T {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            let last = DEPTH.with(|d| {
                let mut d = d.borrow_mut();
                *d -= 1;
                *d == 0
            });
            if last {
                WORKSPACE.with(|w| w.borrow_mut().clear());
            }
        }
    }
    DEPTH.with(|d| *d.borrow_mut() += 1);
    let _g = Guard;
    f()
}

fn in_scope() -> bool {
    DEPTH.with(|d| *d.borrow() > 0)
}

/// Hunks of `path` between two commits (old = from, new = to).
pub fn diff_hunks(cwd: impl AsRef<Path>, from: &str, to: &str, path: &str) -> Vec<Hunk> {
    let cwd = cwd.as_ref().to_string_lossy().into_owned();
    let key = (cwd.clone(), from.to_string(), to.to_string());
    let files = COMMITS.with(|c| c.borrow().get(&key).cloned());
    let files = match files {
        Some(f) => f,
        None => {
            let f = whole_diff(&cwd, &[from, to]);
            COMMITS.with(|c| {
                let mut c = c.borrow_mut();
                if c.len() > 64 {
                    c.clear();
                }
                c.insert(key, f.clone());
            });
            f
        }
    };
    match files {
        Some(m) => m.get(path).cloned().unwrap_or_default(),
        None => mascc_stig_git::git::diff_hunks(&cwd, from, to, path),
    }
}

/// Hunks of `path` between a commit and the workspace's current file, through its kind.
pub fn workspace_hunks(ws: &Workspace, base: &str, path: &str) -> Vec<Hunk> {
    let Some(content) = crate::workspaces::content(ws) else { return vec![] };
    if !in_scope() {
        return content.hunks_since(base, path);
    }
    let key = (ws.id.clone(), base.to_string());
    let files = WORKSPACE.with(|w| w.borrow().get(&key).cloned());
    let files = match files {
        Some(f) => f,
        None => {
            let f = content.all_hunks_since(base);
            WORKSPACE.with(|w| w.borrow_mut().insert(key, f.clone()));
            f
        }
    };
    match files {
        Some(m) => m.get(path).cloned().unwrap_or_default(),
        None => content.hunks_since(base, path),
    }
}
