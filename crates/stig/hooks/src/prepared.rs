//! Two-phase commit's prepare, the hook's side: a write after `mascc prepare` puts the transaction
//! back to active, and the agent is told.

use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::json;

/// After a call's accesses are recorded: if the call wrote and its transaction was prepared, put the transaction back
/// to active (an `unprepare` txn event), and return the note for the agent. None otherwise, and with
/// `automation.lander: harness`: the harness prepares, and learns it from the event (`Watch`; the SDKs' listeners).
pub fn unprepare_after_write(db: &SqliteStore, call_id: i64, now: i64, lander: &str) -> StoreResult<Option<String>> {
    let Some(txn_id) = db.call_txn(call_id)? else { return Ok(None) };
    if txn_id == 0 {
        return Ok(None);
    }
    let Some(d) = mascc_stig_store::lease::prepared_state(db, txn_id)? else { return Ok(None) };
    if db.one::<i64>("SELECT 1 FROM access WHERE call_id = ? AND mode = 'write' LIMIT 1", [call_id])?.is_none() {
        return Ok(None);
    }
    db.insert_txn_event(txn_id, "unprepare", now, Some(&json!({ "reason": "write after prepare", "callId": call_id })))?;
    if lander == "harness" {
        return Ok(None);
    }
    let target = &d.target;
    let base = d.base.as_deref().filter(|b| !b.is_empty());
    let at = base.map(|b| format!("@{}", b.chars().take(7).collect::<String>())).unwrap_or_default();
    Ok(Some(format!(
        "mascc: txn #{txn_id} was prepared (validated against {target}{at}); this write puts it back to active. Run `mascc prepare` again when the work is ready."
    )))
}
