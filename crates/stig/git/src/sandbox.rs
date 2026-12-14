//! The `sandbox` kind of workspace: a clone inside an isolated machine whose only link
//! out is a gateway the operator runs (`mascc gateway`; spec/grpc.md "Gateways").
//!
//! In everything mascc does with it, a sandbox is a clone ([`crate::clone`]): its content is the work-in-progress ref
//! it pushes, its sync is a fetch and a merge in place, it lands by the coordinator's push, its liveness is its ref.
//! Its git and its gRPC go through the gateway's socket (`mascc::<socket>` through the remote helper, and
//! `unix:<socket>`). What the kind adds:
//!
//! - **Identity from the gateway.** A sandbox's workspace is registered only through its gateway, and the coordinator
//!   names it from the gateway's tag (machine: the sandbox's id; owner: its agent; user: its user). It is worked in
//!   only through that gateway (mascc-stig-server `grpc`): another sandbox, or a caller with a user's token, is refused.
//! - **Traced access**, where the tracer is available ([`tracer_available`]): the files every process of a shell call
//!   opened, read and wrote (mascc-stig-git `trace`, strace on Linux), from the trace directory in the clone's git
//!   directory ([`trace_dir`]) that `mascc trace exec` writes to. Where there is no tracer, the sandbox works without
//!   it: capture knows reads and writes from the tool calls alone, as in a clone.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use mascc_stig_core::trace::AccessTrace;
use mascc_stig_core::workspace::{Content, Hold, Published, SyncOutcome, Target, Workspace, WorkspaceKind, SANDBOX};

use crate::clone::{config_of, CloneKind};
use crate::gitinfo::find_repo;

/// The `sandbox` kind.
#[derive(Debug, Clone, Copy, Default)]
pub struct SandboxKind;

/// The kind, registered in the process's registry the first time it is asked for.
pub fn kind() -> Arc<dyn WorkspaceKind> {
    static KIND: OnceLock<Arc<dyn WorkspaceKind>> = OnceLock::new();
    KIND.get_or_init(|| {
        let k: Arc<dyn WorkspaceKind> = Arc::new(SandboxKind);
        mascc_stig_core::workspace::register(k.clone());
        k
    })
    .clone()
}

/// The name of a sandbox's trace directory, in its git directory.
pub const TRACE_DIR: &str = "mascc-trace";

/// Whether a sandbox traces its shell calls: `MASCC_SANDBOX_TRACE` (`on`: always, even where strace is not found, so
/// that `mascc trace exec` writes headers and the command runs untraced; `off`: never), else when the tracer is here
/// (Linux, with `strace` on the PATH or `MASCC_STRACE` naming it). Asked once per process.
pub fn tracer_available() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("MASCC_SANDBOX_TRACE").ok().as_deref().map(str::trim) {
        Some("on") | Some("1") | Some("true") => true,
        Some("off") | Some("0") | Some("false") => false,
        _ => cfg!(target_os = "linux") && strace_found(),
    })
}

/// Is strace here: `MASCC_STRACE` names a file, or `strace` is on the PATH.
fn strace_found() -> bool {
    if let Some(p) = std::env::var("MASCC_STRACE").ok().filter(|s| !s.trim().is_empty()) {
        return Path::new(&p).is_file() || on_path(&p);
    }
    on_path("strace")
}

fn on_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

/// The trace directory of the sandbox workspace `ws`, when its clone is here (its directory exists and its config names
/// it): `<git dir>/mascc-trace`.
pub fn trace_dir(ws: &Workspace) -> Option<PathBuf> {
    let repo = find_repo(&ws.locator)?;
    config_of(&repo).filter(|c| c.workspace == ws.id && c.kind == SANDBOX)?;
    Some(repo.git_dir.join(TRACE_DIR))
}

/// The trace directory of the sandbox clone that contains `dir` (None: not in a sandbox's clone). For `mascc trace
/// exec` run in a sandbox: where its traces go when no `--dir` or `MASCC_TRACE_DIR` says.
pub fn trace_dir_at(dir: &Path) -> Option<PathBuf> {
    let repo = find_repo(dir)?;
    config_of(&repo).filter(|c| c.kind == SANDBOX)?;
    Some(repo.git_dir.join(TRACE_DIR))
}

impl WorkspaceKind for SandboxKind {
    fn name(&self) -> &str {
        SANDBOX
    }

    /// The sandbox's clone that contains `pointer`, on this machine (as a clone resolves).
    fn resolve(&self, pointer: &str) -> Option<Workspace> {
        CloneKind.resolve(pointer).filter(|w| w.kind == SANDBOX)
    }

    fn content(&self, ws: &Workspace) -> Option<Box<dyn Content>> {
        CloneKind.content(ws)
    }

    fn sync(&self, ws: &Workspace, tip: &str, target: &str, deadline: i64, hold: Hold) -> SyncOutcome {
        CloneKind.sync(ws, tip, target, deadline, hold)
    }

    fn fetch(&self, ws: &Workspace, tip: &str, target: &str, deadline: i64) -> Result<(), String> {
        CloneKind.fetch(ws, tip, target, deadline)
    }

    fn busy(&self, ws: &Workspace) -> Option<String> {
        CloneKind.busy(ws)
    }

    fn target(&self, repo: &Path, name: &str) -> Box<dyn Target> {
        CloneKind.target(repo, name)
    }

    fn exists(&self, ws: &Workspace) -> bool {
        CloneKind.exists(ws)
    }

    fn publish(&self, ws: &Workspace, interval_ms: i64) -> Published {
        CloneKind.publish(ws, interval_ms)
    }

    /// The strace traces of its shell calls, where the tracer is available and the sandbox's clone is here.
    fn traced_access(&self, ws: &Workspace) -> Option<Arc<dyn AccessTrace>> {
        if !tracer_available() {
            return None;
        }
        Some(Arc::new(crate::trace::StraceDir::new(trace_dir(ws)?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        assert!(std::process::Command::new("git").args(args).current_dir(dir).output().unwrap().status.success(), "git {args:?}");
    }

    /// A clone whose `[mascc]` section says `kind = sandbox` is a sandbox's: its trace directory is in its git
    /// directory; a plain clone has none.
    #[test]
    fn a_sandboxs_config_names_its_kind_and_its_trace_directory() {
        let d = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(d.path()).unwrap();
        git(&root, &["init", "-q"]);
        for (k, v) in [("mascc.workspace", "ws-0123456789abcdef"), ("mascc.repository", "r"), ("mascc.server", "unix:/s.sock"), ("mascc.machine", "box-1")] {
            git(&root, &["config", k, v]);
        }
        let ws = Workspace { id: "ws-0123456789abcdef".into(), repository: "r".into(), kind: SANDBOX.into(), machine: "box-1".into(), locator: root.to_string_lossy().into_owned() };
        assert_eq!(trace_dir(&ws), None, "no kind: a clone");
        assert_eq!(config_of(&find_repo(&root).unwrap()).unwrap().kind, mascc_stig_core::workspace::CLONE);
        git(&root, &["config", "mascc.kind", "sandbox"]);
        assert_eq!(config_of(&find_repo(&root).unwrap()).unwrap().kind, SANDBOX);
        assert_eq!(trace_dir(&ws), Some(root.join(".git").join(TRACE_DIR)));
        assert_eq!(trace_dir_at(&root), Some(root.join(".git").join(TRACE_DIR)));
        let other = Workspace { id: "ws-ffffffffffffffff".into(), ..ws };
        assert_eq!(trace_dir(&other), None, "another workspace's directory is not this one's");
        assert_eq!(crate::kinds::get(SANDBOX).map(|k| k.name().to_string()).as_deref(), Some(SANDBOX), "the kind is registered");
    }
}
