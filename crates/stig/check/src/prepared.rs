//! Two-phase commit's prepare (`mascc prepare`): a transaction that passed validation is recorded as
//! prepared, with the integration-branch tip it was validated against. Prepared is a state of an open transaction,
//! kept as txn events ('prepare', 'unprepare').

use crate::{Db, Result};
use mascc_stig_store::Store;
use serde_json::json;

/// The state and its lookup are mascc-stig-store's (the lease expiry needs them too).
pub use mascc_stig_store::lease::PreparedState;

/// The transaction's prepared state, or None when it is active (never prepared, or a write came after).
pub fn prepared_state(db: &Db, txn_id: i64) -> Result<Option<PreparedState>> {
    Ok(mascc_stig_store::lease::prepared_state(db, txn_id)?)
}

/// Record a prepare: against `target` at `base`, with the workspace's `head`.
pub fn record_prepared(db: &Db, txn_id: i64, target: &str, base: Option<&str>, head: Option<&str>, now: i64) -> Result<()> {
    db.insert_txn_event(txn_id, "prepare", now, Some(&json!({ "target": target, "base": base, "head": head })))?;
    Ok(())
}

/// Back to active (a write after prepare, or a prepare that failed validation). `call_id`: Some to record `callId`.
pub fn record_unprepared(db: &Db, txn_id: i64, now: i64, reason: &str, call_id: Option<Option<i64>>) -> Result<()> {
    let mut why = json!({ "reason": reason });
    if let Some(c) = call_id {
        why["callId"] = json!(c);
    }
    db.insert_txn_event(txn_id, "unprepare", now, Some(&why))?;
    Ok(())
}
