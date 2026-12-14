//! mascc's validation: snapshot isolation over the recorded accesses, the rules, and the landing
//! check's validation. Synchronous; the store is `SqliteStore`, git runs as
//! a subprocess (mascc-stig-git), parsing goes through mascc-stig-lang (one parse per file version in a `parse_scope`).

// Analysis code reads rows into tuples, as the TypeScript build reads them into object literals.
#![allow(clippy::type_complexity, clippy::too_many_arguments)]

pub mod attached;
pub mod autoland;
pub mod branch_intent;
pub mod branches;
pub mod breaches;
pub mod breakscallers;
pub mod breaksrefs;
pub mod check;
pub mod checkpoints;
pub mod compat;
pub mod contention;
pub mod context;
pub mod gate;
pub mod gitcache;
pub mod history;
pub mod js;
pub mod land;
pub mod landable;
pub mod lifecycle;
pub mod moves;
pub mod notify;
pub mod peek;
pub mod phantoms;
pub mod policy_watch;
pub mod prepared;
pub mod refresh;
pub mod resting;
pub mod selective;
pub mod si;
pub mod state;
pub mod symbolic;
pub mod workspaces;
pub mod wwsymbols;

pub use context::{Error, RepoContext, Result};

/// The store the analyses read (src/store.ts Db).
pub type Db = mascc_stig_store::SqliteStore;
