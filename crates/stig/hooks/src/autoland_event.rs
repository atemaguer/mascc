//! What the background runner records about a probe or an automatic landing: the `ready` and
//! `auto` txn events, read without the landing check.

use mascc_stig_store::{SqliteStore, StoreResult};
use serde_json::{Map, Value};

/// A `ready` or `auto` event: its detail (as recorded), its kind, its time.
pub type AutoEvent = (Map<String, Value>, String, i64);

/// The last probe or background landing of a transaction: its detail (as recorded), its kind ('ready' | 'auto') and
/// time. An event whose detail isn't JSON is skipped (the one before it counts) and reported to `on_bad`.
pub fn last_auto(db: &SqliteStore, txn_id: i64, mut on_bad: impl FnMut(String)) -> StoreResult<Option<AutoEvent>> {
    let mut st = db.conn().prepare("SELECT id, kind, ts, detail_json FROM txn_event WHERE txn_id = ? AND kind IN ('ready', 'auto') ORDER BY id DESC")?;
    let rows = st
        .query_map([txn_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    for (id, kind, ts, d) in rows {
        match serde_json::from_str::<Value>(d.as_deref().unwrap_or("")) {
            Ok(Value::Object(o)) => return Ok(Some((o, kind, ts))),
            Ok(_) => return Ok(Some((Map::new(), kind, ts))),
            Err(e) => on_bad(format!("txn_event {id} ({kind}) of txn #{txn_id}: its detail is not JSON ({e}); skipped")),
        }
    }
    Ok(None)
}
