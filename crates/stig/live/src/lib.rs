//! Live awareness: warnings
//! delivered at hook time, peeks (`mascc diff --uncommitted`) and the dirty reads they make, the sync that brings landed
//! work into a workspace, the hook's lease check. mascc-stig-hooks's hook and mascc-cli's `diff` call it; mascc-stig-sdk builds on
//! `txn::Work`.

pub mod arrival;
pub mod dup;
pub mod envelope;
pub mod events;
pub mod harness;
pub mod host;
pub mod live;
pub mod names;
pub mod own;
pub mod peek;
pub mod plain;
pub mod privacy;
pub mod refresh;
pub mod signals;
pub mod symbols;
pub mod takeover;
pub mod tiers;
pub mod txn;
pub mod util;

pub use live::{check_lease, format_notices, generate_live_notices, take_notices, LeaseDecision, Who};
pub use txn::{where_is, Where, Work};
