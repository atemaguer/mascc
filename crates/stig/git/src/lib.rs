//! mascc's git layer (crate `mascc-stig-git`).
//!
//! - [`context`]: `RepoContext`, the repository and its state directory.
//! - [`kinds`]: the kinds of workspace this build has, by name (mascc-stig-core's registry, with `git-worktree` in it).
//! - [`clone`]: the `clone` kind: its own clone of a shared remote; its work-in-progress refs, the
//!   landing by push, the sync by fetch, and making, registering and removing clones.
//! - [`sandbox`]: the `sandbox` kind: a clone in a sandbox, reached through its gateway, with its
//!   identity from the gateway and traced access where the tracer is available.
//! - [`git_worktree`]: the `git-worktree` kind: its contract, and creating, adopting, removing and
//!   pruning git worktrees, its per-workspace hook files, its sync and target.
//! - [`attached`]: the `attached` kind: a directory another program manages, read through a private git dir of
//!   mascc's, never written.
//! - [`candidate`]: the landing's candidate checkouts.
//! - [`child`]: children that keep only their stdio (a long-lived child must not hold another thread's pipe open).
//! - [`git`]: running git (memoised for fixed objects), revisions, hunks, merge bases.
//! - [`gitinfo`]: repository discovery from the `.git` files, no process.
//! - [`target`]: the integration branch and its committed policy.
//! - [`githooks`]: the marked blocks in git hook files.
//! - [`udiff`], [`linediff`], [`ranges`], [`patch`]: diffs and line ranges (linediff, ranges and patch are mascc-stig-core's, re-exported).
//! - [`trace`]: file-access tracing with strace (Linux), for a kind with traced access: running a command under it,
//!   finding a tool call's trace.
//! - [`version`]: the git on PATH, and whether it is new enough (git 2.38; 2.40 for `merge-tree --merge-base`).
//! - [`hash`]: blob ids, SHA-1, JSON with sorted keys.
//! - [`ignore`]: which files git ignores in a workspace (build output: nobody's uncommitted work), cached per workspace and path.
//!
//! Writes and merges go through the git CLI.

pub mod attached;
pub mod batch;
pub mod candidate;
pub mod child;
pub mod clone;
pub mod context;
pub mod git;
pub mod git_worktree;
pub mod githooks;
pub mod gitinfo;
pub mod hash;
pub mod hoststate;
pub mod ignore;
pub mod kinds;
/// Diffs and line ranges: the one copy is in mascc-stig-core, shared with mascc-stig-lang.
pub use mascc_stig_core::{linediff, patch, ranges};
pub mod lock;
pub mod sandbox;
pub mod target;
pub mod trace;
pub mod udiff;
pub mod version;

pub use context::RepoContext;
pub use git::{git, git_maybe, GitError};
pub use gitinfo::{find_repo, RepoInfo};
pub use ranges::{EditRange, Range};
