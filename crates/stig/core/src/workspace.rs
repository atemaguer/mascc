//! The workspace model: a **workspace** is an isolated copy of the repository where one piece of work
//! happens. It is the unit of isolation: a transaction is the work of one workspace. Every workspace has a **kind**
//! (`git-worktree`, `clone`, `sandbox`, `attached`) and the kind is the only code that knows where the workspace
//! is and how to reach it.
//!
//! [`WorkspaceKind`] is the contract every kind fulfils. mascc's logic uses only these six things:
//!
//! 1. **Identity**: [`WorkspaceKind::id`] and [`WorkspaceKind::resolve`]. A stable id, never a path; a local caller
//!    may point at a workspace with something only its kind understands (a path, for `git-worktree`).
//! 2. **Snapshot**: [`Content::head`] and [`Content::base`]: the commit the work is on, and where it started from the
//!    target.
//! 3. **Content**: [`WorkspaceKind::content`]: the workspace's current, uncommitted files, as the coordinator reads
//!    them ([`Content`]), and what changed since a commit.
//! 4. **Sync**: [`WorkspaceKind::sync`]: bring the target's new commits in, keeping uncommitted changes, or say why
//!    not ([`WorkspaceKind::busy`]: what is in the way).
//! 5. **Land**: [`WorkspaceKind::target`]: the target as a compare-and-swap ([`Target`]).
//! 6. **Liveness**: [`WorkspaceKind::exists`]: whether the workspace is still there. The lease that a workspace's
//!    activity keeps alive is the store's (spec/store.md §5.2); a kind adds only this.
//!
//! A kind may also have **traced access** ([`WorkspaceKind::traced_access`], optional; docs/tracing.md):
//! the files every process of one tool call read and wrote, as the system saw them
//! ([`crate::trace`]). A kind without it is captured from the tool calls alone, as before.
//!
//! The [`Registry`] maps a kind's name to its implementation. The process has one ([`register`], [`kind`]); mascc-stig-git
//! puts `git-worktree` in it (`mascc_stig_git::kinds`).

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::home::{blob_oid, sha1_hex};
use crate::ranges::Range;

/// The name of the kind of a workspace that is a git worktree of the coordinator's clone, on its machine.
pub const GIT_WORKTREE: &str = "git-worktree";

/// The name of the kind of a workspace that is its own git clone of a shared remote: the
/// coordinator learns its uncommitted state only from the work-in-progress ref it pushes.
pub const CLONE: &str = "clone";

/// The name of the kind of a workspace that is a clone inside an isolated machine whose only link out is a gateway the
/// operator runs: a clone in everything it does, with its identity (user, agent, sandbox) given by
/// the gateway, never by the sandbox, and traced access where the tracer is available.
pub const SANDBOX: &str = "sandbox";

/// The name of the kind of a workspace that is a directory another program manages (an orchestrator's own checkout):
/// its files are the repository at a base commit plus the agent's edits; mascc writes nothing in it, reads it through a
/// private git dir of its own, never syncs it, and lands it only when its host says it landed (mascc-stig-git `attached`).
pub const ATTACHED: &str = "attached";

/// Whether a workspace of `kind` is a git clone of the repository's shared remote (`clone` or `sandbox`): the
/// coordinator learns its state only from the work-in-progress ref it pushes.
pub fn is_clone_kind(kind: &str) -> bool {
    kind == CLONE || kind == SANDBOX
}

/// The machine id of this machine when nothing names one: every process on one machine agrees on it.
pub const DEFAULT_MACHINE: &str = "local";

/// The machine (or sandbox) this process runs on: `MASCC_MACHINE` (trimmed; a sandbox or a test names itself), else
/// [`DEFAULT_MACHINE`]. Read once per process.
pub fn this_machine() -> &'static str {
    static MACHINE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    MACHINE.get_or_init(|| machine_or_default(std::env::var("MASCC_MACHINE").ok().as_deref()))
}

/// The user this process acts for on its own machine: `MASCC_USER` (trimmed), else the login name (`USER`, `LOGNAME`),
/// else `local`. On the coordinator's machine it is the owner of the workspaces with no recorded user (spec/grpc.md
/// "Identity"); over TCP the user comes from the token, never from this.
pub fn this_user() -> String {
    ["MASCC_USER", "USER", "LOGNAME"].iter().find_map(|k| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())).unwrap_or_else(|| "local".into())
}

/// A machine id as given (the environment's), trimmed; [`DEFAULT_MACHINE`] when absent or blank.
pub fn machine_or_default(given: Option<&str>) -> String {
    given.map(str::trim).filter(|m| !m.is_empty()).unwrap_or(DEFAULT_MACHINE).to_string()
}

/// One workspace, as the store and the wire name it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Workspace {
    /// Stable and unique across machines; never a path (see [`derive_id`]).
    pub id: String,
    /// The repository it is a copy of: the key of the repository's state directory (spec/store.md §1.1).
    pub repository: String,
    /// The name of its kind (`git-worktree`).
    pub kind: String,
    /// The machine (or sandbox) it is on.
    pub machine: String,
    /// Where it is, in terms only its kind understands: for `git-worktree`, the worktree's root directory.
    pub locator: String,
}

impl Workspace {
    /// Is the workspace on this machine?
    pub fn is_here(&self) -> bool {
        self.machine == this_machine()
    }

    /// A short name for messages: the last part of the locator (`wt-a` for `/src/wt-a`).
    pub fn short_name(&self) -> String {
        let l = self.locator.trim_end_matches('/');
        l.rsplit('/').next().unwrap_or(l).to_string()
    }
}

/// The id of a workspace of `kind` on `machine` at `locator`: `ws-` and the first 16 hex digits of
/// sha1(`<kind>\n<machine>\n<locator>`). The same place on two machines is two workspaces; the id carries no path.
pub fn derive_id(kind: &str, machine: &str, locator: &str) -> String {
    let h = sha1_hex(format!("{kind}\n{machine}\n{locator}").as_bytes());
    format!("ws-{}", &h[..16])
}

/// Why content could not be read (absence is not an error: `Ok(None)`).
#[derive(Debug)]
pub enum ContentError {
    Io(io::Error),
    /// Any other cause (a failed git command, for example), as text.
    Other(String),
}

impl fmt::Display for ContentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ContentError::Io(e) => write!(f, "{e}"),
            ContentError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ContentError {}

impl From<io::Error> for ContentError {
    fn from(e: io::Error) -> Self {
        ContentError::Io(e)
    }
}

/// A hunk of a diff with no context (`git diff -U0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hunk {
    /// Changed lines in the old version; for a pure insertion, (p, p-1) = "before line p".
    pub old: Range,
    /// Changed lines in the new version; for a pure deletion, (p, p-1).
    pub new: Range,
}

/// A workspace's current state, as the coordinator reads it (capabilities 2 and 3). Paths are repository-relative,
/// with forward slashes.
pub trait Content {
    /// The file's bytes, or None if it doesn't exist.
    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ContentError>;

    /// The file as text (invalid UTF-8 replaced).
    fn read_text(&self, path: &str) -> Result<Option<String>, ContentError> {
        Ok(self.read(path)?.map(|b| String::from_utf8_lossy(&b).into_owned()))
    }

    /// The file's git blob id, or None if it doesn't exist.
    fn blob_oid(&self, path: &str) -> Result<Option<String>, ContentError> {
        Ok(self.read(path)?.map(|b| blob_oid(&b)))
    }

    /// Whether the file exists.
    fn exists(&self, path: &str) -> Result<bool, ContentError> {
        Ok(self.blob_oid(path)?.is_some())
    }

    /// When the file last changed (ms since the epoch), if the kind knows.
    fn modified_ms(&self, _path: &str) -> Option<f64> {
        None
    }

    /// Where the content comes from, for messages.
    fn describe(&self) -> String;

    /// The commit the workspace is on (its HEAD), if it has one.
    fn head(&self) -> Option<String>;

    /// The branch the workspace is on (None: detached, or the kind can't tell).
    fn branch(&self) -> Option<String> {
        None
    }

    /// The reflog of the workspace's branch, as `git reflog show --date=unix --format=%H%x09%gd%x09%gs` prints it,
    /// when the coordinator's repository doesn't have it (a clone's commits were made in the clone). None: read the
    /// coordinator's own.
    fn branch_reflog(&self) -> Option<String> {
        None
    }

    /// The commit of the target the work stands on: the merge base of `target_tip` and the work's commit (`head`
    /// when the caller knows it, else the workspace's own), taking a merge or rebase in progress into account.
    fn base(&self, target_tip: &str, head: Option<&str>) -> Option<String>;

    /// Files that differ between `commit` and the current state (committed, staged, unstaged, and new files that
    /// are not ignored), sorted, unique.
    fn changed_since(&self, commit: &str) -> Vec<String>;

    /// The hunks of `path` between `commit` and its current text.
    fn hunks_since(&self, commit: &str, path: &str) -> Vec<Hunk>;

    /// Every changed file's hunks between `commit` and the current state, from one diff. None when the kind can't
    /// give them at once: then each file is asked with [`Content::hunks_since`].
    fn all_hunks_since(&self, _commit: &str) -> Option<std::collections::HashMap<String, Vec<Hunk>>> {
        None
    }

    /// Every file of the current state (tracked and new, not ignored) under the directory `under` (`""`: all; else
    /// `dir/`), repository-relative. None when it can't be listed.
    fn list_files(&self, under: &str) -> Option<Vec<String>>;

    /// The files of the current state whose text matches `pattern` (a Perl-compatible regular expression; `ignore_case`)
    /// among `pathspecs` (git pathspecs; tracked and new files, not ignored, not binary). Some(empty): none matches;
    /// None: the search can't be evaluated (a bad pattern, for example).
    fn grep(&self, pattern: &str, ignore_case: bool, pathspecs: &[String]) -> Option<Vec<String>>;

    /// The current state as a commit of the coordinator's repository, on no ref: the workspace's HEAD when it has no
    /// uncommitted changes, else a commit (parent HEAD) of its files as `git add -A` would stage them. None when it
    /// can't be made.
    fn snapshot(&self) -> Option<String>;

    /// The uncommitted changes, one line per changed path in git's short status format (`M a.py`, `?? b.py`),
    /// without the agents' local hook files; empty when there are none. None when the kind can't tell.
    fn status(&self) -> Option<String>;
}

/// Why a sync did not bring the target in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    NotClean,
    InProgressOp,
    Budget,
    Policy,
    NoChange,
    NotRelevant,
    Failed,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::NotClean => "not_clean",
            SkipReason::InProgressOp => "in_progress_op",
            SkipReason::Budget => "budget",
            SkipReason::Policy => "policy",
            SkipReason::NoChange => "no_change",
            SkipReason::NotRelevant => "not_relevant",
            SkipReason::Failed => "failed",
        }
    }
}

/// Asked by a kind's sync right before its first write (capability 4): `Some(why)` holds the writes back (another
/// tool call is running in the workspace, say), and the sync is skipped with `why`.
pub type Hold<'a> = &'a dyn Fn() -> Option<String>;

/// What a kind's sync did (capability 4).
#[derive(Debug, Clone, PartialEq)]
pub enum SyncOutcome {
    /// The target's commits are in: the work was on `from`, is on `head` now; `files` changed.
    Merged { from: String, head: String, fast_forward: bool, files: Vec<String> },
    /// Nothing changed in the workspace. reason: not_clean, in_progress_op, budget, no_change or failed.
    Skipped { reason: SkipReason, files: Vec<String>, detail: String },
}

/// What a compare-and-swap of the target did (capability 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Swap {
    /// The target was at the expected tip and is at the new commit now.
    Done,
    /// The target was not at the expected tip (another landing moved it first): nothing changed. `tip` is the tip it
    /// has now (None: the target does not exist).
    Elsewhere { tip: Option<String> },
    /// Another process held a lock the swap needs, for longer than the target waits. `lock` names it (for git, the
    /// lock file's path); `waited` is how long the target waited. `at` is where the swap was tried, if not the
    /// repository itself.
    Locked { lock: String, waited: Duration, at: Option<String> },
    /// Any other failure, as the tool reported it. `at` as for `Locked`.
    Failed { error: String, at: Option<String> },
}

/// The target of a landing: read its tip, and move it with a compare-and-swap.
pub trait Target {
    /// The target's name (a branch name, for example `main`).
    fn name(&self) -> &str;
    /// The target's tip as the coordinator sees it: what a landing validates against and builds its candidate on.
    /// None when the target does not exist.
    fn tip(&self) -> Option<String>;
    /// Move the target from `expected` to `new`, only if its tip is `expected`. Atomic: either the target is at `new`
    /// afterwards, or it was not changed by this call.
    fn swap(&self, expected: &str, new: &str) -> Swap;
    /// After a landing moved the target with [`Target::swap`] and recorded itself: what follows a move of the target
    /// (for `git-worktree`, the post-merge hook of the checkout that has it checked out, as git's own merge runs it).
    fn landed(&self) {}
}

/// A kind of workspace: the contract described at the top of this module.
pub trait WorkspaceKind: Send + Sync {
    /// The kind's name (`git-worktree`).
    fn name(&self) -> &str;

    /// Identity (capability 1): the id of this kind's workspace at `locator` on `machine`.
    fn id(&self, machine: &str, locator: &str) -> String {
        derive_id(self.name(), machine, locator)
    }

    /// Identity (capability 1): the workspace a local caller points at (for `git-worktree`: any directory inside the worktree),
    /// on this machine. None: it points at no workspace of this kind.
    fn resolve(&self, pointer: &str) -> Option<Workspace>;

    /// Identity (capability 1): the workspace of this kind at `locator` on `machine`, in `repository` (as a store row names it).
    fn at(&self, repository: &str, machine: &str, locator: &str) -> Workspace {
        Workspace { id: self.id(machine, locator), repository: repository.into(), kind: self.name().into(), machine: machine.into(), locator: locator.into() }
    }

    /// Snapshot and content (capabilities 2 and 3): the workspace's current state, or None when it can't be read (it is gone, or
    /// on a machine the kind can't reach).
    fn content(&self, ws: &Workspace) -> Option<Box<dyn Content>>;

    /// Sync (capability 4): merge `tip` (the tip of the target `target`) into the workspace, keeping uncommitted changes, without
    /// touching anything until the merge is known to be clean. `deadline` (wall-clock ms): the checks give up after
    /// it. `hold`: asked once the merge is ready, right before the first write; `Some(why)`: nothing is written, and
    /// the sync is skipped (`InProgressOp`, `why`), to be tried again later.
    fn sync(&self, ws: &Workspace, tip: &str, target: &str, deadline: i64, hold: Hold) -> SyncOutcome;

    /// Sync (capability 4), first step: make the target's tip `tip` (of the target `target`) available in the workspace,
    /// so that a sync can judge and merge it there. A kind that shares the coordinator's objects has nothing to do; a
    /// clone fetches. Err: why it isn't there.
    fn fetch(&self, _ws: &Workspace, _tip: &str, _target: &str, _deadline: i64) -> Result<(), String> {
        Ok(())
    }

    /// Sync (capability 4): an operation in progress in the workspace that a sync must not run into (`a merge`), by name.
    fn busy(&self, ws: &Workspace) -> Option<String>;

    /// Land (capability 5): the target `name` of the coordinator's clone at `repo`, as a compare-and-swap.
    fn target(&self, repo: &Path, name: &str) -> Box<dyn Target>;

    /// Liveness (capability 6): whether the workspace is still there.
    fn exists(&self, ws: &Workspace) -> bool;

    /// Whether the workspace is the repository's own checkout (the coordinator's: mascc never merges into it).
    fn is_main_checkout(&self, _ws: &Workspace) -> bool {
        false
    }

    /// Content (capability 3), the workspace's side: make its current state readable by the coordinator, at most
    /// once per `interval_ms` (a call inside the interval publishes when it is over). Called by the workspace's own
    /// processes (its hooks, its commands), on its machine, after they record a write. A kind the coordinator reads
    /// directly has nothing to do.
    fn publish(&self, _ws: &Workspace, _interval_ms: i64) -> Published {
        Published::NotNeeded
    }

    /// Traced access (optional): the tracer of the workspace's processes, when the kind runs them under one (a
    /// sandbox kind on Linux: `strace`, mascc-stig-git `trace`). None (the default): no tracing; capture knows reads and
    /// writes from the tool calls only.
    fn traced_access(&self, _ws: &Workspace) -> Option<Arc<dyn crate::trace::AccessTrace>> {
        None
    }
}

/// What [`WorkspaceKind::publish`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Published {
    /// The kind needs no publishing: the coordinator reads the workspace directly (`git-worktree`).
    NotNeeded,
    /// The current state was published (for `clone`: the work-in-progress ref was pushed; `id` is its commit).
    Pushed { id: String },
    /// The state published last is still the current one.
    Unchanged,
    /// Published less than the interval ago: it will be published when the interval is over.
    Later { in_ms: i64 },
    /// It could not be published (the remote refused it, or git failed), as text.
    Failed(String),
}

/// Kinds by name.
#[derive(Default, Clone)]
pub struct Registry {
    kinds: BTreeMap<String, Arc<dyn WorkspaceKind>>,
}

impl Registry {
    pub fn new() -> Registry {
        Registry::default()
    }

    /// Add a kind (a kind of the same name is replaced).
    pub fn register(&mut self, kind: Arc<dyn WorkspaceKind>) {
        self.kinds.insert(kind.name().to_string(), kind);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn WorkspaceKind>> {
        self.kinds.get(name).cloned()
    }

    /// The names of the kinds, sorted.
    pub fn names(&self) -> Vec<String> {
        self.kinds.keys().cloned().collect()
    }
}

static REGISTRY: RwLock<Option<Registry>> = RwLock::new(None);

/// Add a kind to this process's registry.
pub fn register(kind: Arc<dyn WorkspaceKind>) {
    REGISTRY.write().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Registry::new).register(kind);
}

/// The kind named `name` in this process's registry.
pub fn kind(name: &str) -> Option<Arc<dyn WorkspaceKind>> {
    REGISTRY.read().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(name)
}

/// The names of the kinds in this process's registry.
pub fn kind_names() -> Vec<String> {
    REGISTRY.read().unwrap_or_else(|e| e.into_inner()).as_ref().map(Registry::names).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kind for testing the registry: content from memory, a target that is never there.
    struct Memory;

    struct Files;

    impl Content for Files {
        fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ContentError> {
            Ok((path == "f.txt").then(|| b"from memory".to_vec()))
        }
        fn describe(&self) -> String {
            "memory".into()
        }
        fn head(&self) -> Option<String> {
            None
        }
        fn base(&self, _: &str, _: Option<&str>) -> Option<String> {
            None
        }
        fn changed_since(&self, _: &str) -> Vec<String> {
            vec!["f.txt".into()]
        }
        fn hunks_since(&self, _: &str, _: &str) -> Vec<Hunk> {
            vec![]
        }
        fn status(&self) -> Option<String> {
            Some(String::new())
        }
        fn snapshot(&self) -> Option<String> {
            None
        }
        fn list_files(&self, _: &str) -> Option<Vec<String>> {
            Some(vec!["f.txt".into()])
        }
        fn grep(&self, _: &str, _: bool, _: &[String]) -> Option<Vec<String>> {
            Some(vec![])
        }
    }

    struct Nowhere;

    impl Target for Nowhere {
        fn name(&self) -> &str {
            "main"
        }
        fn tip(&self) -> Option<String> {
            None
        }
        fn swap(&self, _: &str, _: &str) -> Swap {
            Swap::Elsewhere { tip: None }
        }
    }

    impl WorkspaceKind for Memory {
        fn name(&self) -> &str {
            "test-memory"
        }
        fn resolve(&self, pointer: &str) -> Option<Workspace> {
            pointer.starts_with("mem:").then(|| self.at("r", this_machine(), pointer))
        }
        fn content(&self, ws: &Workspace) -> Option<Box<dyn Content>> {
            self.exists(ws).then(|| Box::new(Files) as Box<dyn Content>)
        }
        fn sync(&self, _: &Workspace, _: &str, _: &str, _: i64, _: Hold) -> SyncOutcome {
            SyncOutcome::Skipped { reason: SkipReason::NoChange, files: vec![], detail: String::new() }
        }
        fn busy(&self, _: &Workspace) -> Option<String> {
            None
        }
        fn target(&self, _: &Path, _: &str) -> Box<dyn Target> {
            Box::new(Nowhere)
        }
        fn exists(&self, ws: &Workspace) -> bool {
            ws.locator != "mem:gone"
        }
    }

    #[test]
    fn ids_are_stable_carry_no_path_and_differ_by_machine_and_kind() {
        let a = derive_id(GIT_WORKTREE, "m1", "/w");
        assert_eq!(a, derive_id(GIT_WORKTREE, "m1", "/w"));
        assert!(a.starts_with("ws-") && a.len() == 19 && !a.contains('/'), "{a}");
        assert_ne!(a, derive_id(GIT_WORKTREE, "m2", "/w"), "the same path on two machines is two workspaces");
        assert_ne!(a, derive_id("clone", "m1", "/w"));
    }

    #[test]
    fn machines() {
        assert_eq!(machine_or_default(None), DEFAULT_MACHINE);
        assert_eq!(machine_or_default(Some("  ")), DEFAULT_MACHINE);
        assert_eq!(machine_or_default(Some(" m2 ")), "m2");
        let ws = Memory.at("r", this_machine(), "mem:a");
        assert!(ws.is_here());
        assert!(!Workspace { machine: "elsewhere".into(), ..ws }.is_here());
    }

    /// The only test of this crate that touches the process's registry.
    #[test]
    fn the_registry_finds_a_kind_by_name_and_the_contract_through_it() {
        assert!(kind("test-memory").is_none());
        register(Arc::new(Memory));
        assert!(kind_names().contains(&"test-memory".to_string()));
        let k = kind("test-memory").expect("registered");
        let ws = k.resolve("mem:a").expect("a workspace of this kind");
        assert_eq!((ws.kind.as_str(), ws.id.clone()), ("test-memory", k.id(this_machine(), "mem:a")));
        assert!(k.resolve("/a/path").is_none());
        let c = k.content(&ws).expect("there");
        assert_eq!(c.read_text("f.txt").unwrap().as_deref(), Some("from memory"));
        assert!(c.exists("f.txt").unwrap() && !c.exists("g.txt").unwrap());
        assert_eq!(c.changed_since("x"), vec!["f.txt".to_string()]);
        assert!(k.content(&k.at("r", "m", "mem:gone")).is_none());
        assert_eq!(k.target(Path::new("."), "main").swap("a", "b"), Swap::Elsewhere { tip: None });
        assert_eq!(ws.short_name(), "mem:a");
    }
}
