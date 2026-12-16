//! Two hosts that attached one task key before either knew of the other's work end with one work (spec/distributed.md
//! "Two works of one task", review R9). Each host decides it alone, from the logs it applied, and every host decides
//! the same:
//!
//! - a work's **begin clock** is the clock of its first entry in its host's log (`MIN(hlc)` of the entries about its
//!   global id); two works are ordered by (begin clock, host);
//! - an open work in an attached workspace, of a task key, **joins** the earliest work of that key that another host
//!   began before it (by that order) and that had not ended by then (its log names no end with an earlier clock): it
//!   is closed (`aborted`), with an `abort` event whose detail says `reason: "joined"` and `joined: {into: <global id>}`
//!   (recorded here, logged by no host: every host derives it), its sessions superseded, its readers told as for an
//!   abort. Its events stay, and its host keeps its work-in-progress ref while the work it joined is open;
//! - a host decides only what it knows for good: whether the earlier work had ended by the later's begin is known once
//!   the log of the host that continues it reached a later clock here (its entries, or the clock its last batch
//!   names: [`saw_clock`]); before that the join waits for the next exchange.
//!
//! The joined work's later entries (its host's, made before it learnt of the join) are kept in its log; elsewhere its
//! work entries are recorded as events (they never reopen it) and its hook and state entries change nothing.

use crate::log::{read_body, store_host, Entry, KIND_TXN};
use crate::{SqliteStore, Store, StoreResult};
use rusqlite::params;
use serde_json::{json, Value};

/// The reason of the `abort` event that joins a work into another.
pub const JOINED: &str = "joined";

/// The meta key prefix of the clock another host's log reached here: `host_clock:<host>`, the clock its last batch
/// applied in full names (`Mascc-Hlc`). Any later entry of that host has a later clock.
pub const HOST_CLOCK: &str = "host_clock:";

/// The log of `host` was applied here in full up to a batch whose clock is `hlc`: remember it (only ever forward).
pub fn saw_clock(db: &SqliteStore, host: &str, hlc: i64) -> StoreResult<()> {
    let key = format!("{HOST_CLOCK}{host}");
    let was = db.get_meta(&key)?.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    if hlc > was {
        db.set_meta(&key, Some(&hlc.to_string()))?;
    }
    Ok(())
}

/// The clock `host`'s log has reached here: every entry of it applied later has a later clock. This store's own host:
/// none can come that this store did not write (`i64::MAX`).
fn known_clock(db: &SqliteStore, host: &str, me: &str) -> StoreResult<i64> {
    if host == me {
        return Ok(i64::MAX);
    }
    let entries: Option<i64> = db.one::<Option<i64>>("SELECT MAX(hlc) FROM event_log WHERE host = ?", [host])?.flatten();
    let named = db.get_meta(&format!("{HOST_CLOCK}{host}"))?.and_then(|v| v.parse::<i64>().ok());
    Ok(entries.unwrap_or(0).max(named.unwrap_or(0)))
}

/// The begin clock of the work `gid`: its first entry's (None: no entry of it here yet).
fn begin_clock(db: &SqliteStore, gid: &str) -> StoreResult<Option<i64>> {
    Ok(db.one::<Option<i64>>("SELECT MIN(hlc) FROM event_log WHERE work = ?", [gid])?.flatten())
}

/// The clock of the first work entry that names the work `gid` ended (its status no longer open), if any.
fn end_clock(db: &SqliteStore, gid: &str) -> StoreResult<Option<i64>> {
    let mut st = db.conn().prepare("SELECT hlc, body_json, body_zlib FROM event_log WHERE work = ? AND kind = ? ORDER BY hlc")?;
    let mut rows = st.query(params![gid, KIND_TXN])?;
    while let Some(r) = rows.next()? {
        let hlc: i64 = r.get(0)?;
        let body: Value = serde_json::from_str(&read_body(r, 1)?).unwrap_or(Value::Null);
        if body.pointer("/work/status").and_then(Value::as_str).is_some_and(|s| s != "open") {
            return Ok(Some(hlc));
        }
    }
    Ok(None)
}

/// The work the work `txn_id` joined (its global id), if it was joined into another.
pub fn joined_into(db: &SqliteStore, txn_id: i64) -> StoreResult<Option<String>> {
    db.one(
        "SELECT json_extract(detail_json, '$.joined.into') FROM txn_event WHERE txn_id = ? AND kind = 'abort' AND json_extract(detail_json, '$.joined.into') IS NOT NULL ORDER BY id LIMIT 1",
        [txn_id],
    )
}

/// The newest work of the workspace `ws`, when it was joined into another and the workspace has no open work: (its id,
/// the global id of the work it joined).
pub fn joined_in_workspace(db: &SqliteStore, ws: &str) -> StoreResult<Option<(i64, String)>> {
    let open: Option<i64> = db.one("SELECT 1 FROM txn WHERE workspace_id = ? AND status = 'open' LIMIT 1", [ws])?;
    if open.is_some() {
        return Ok(None);
    }
    let Some(id) = db.one::<i64>("SELECT id FROM txn WHERE workspace_id = ? ORDER BY id DESC LIMIT 1", [ws])? else { return Ok(None) };
    Ok(joined_into(db, id)?.map(|into| (id, into)))
}

/// Is `e` (another host's hook or state entry) about a work that was joined into another: its work, or, an entry that
/// names no work, its workspace's newest work (and the workspace has none open)? Such an entry changes nothing here.
pub fn of_joined(db: &SqliteStore, e: &Entry) -> StoreResult<bool> {
    if let Some(t) = e.work.as_deref().map(|w| crate::log::txn_of_global(db, w)).transpose()?.flatten() {
        return Ok(joined_into(db, t)?.is_some());
    }
    let ws = e.body.pointer("/workspace/id").or_else(|| e.body.get("workspace")).and_then(Value::as_str);
    Ok(match ws {
        Some(ws) => joined_in_workspace(db, ws)?.is_some(),
        None => false,
    })
}

/// A work this exchange joined into another ([`join_concurrent`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    /// This store's id of the joined work, and its global id.
    pub id: i64,
    pub gid: String,
    /// The global id of the work it joined.
    pub into: String,
    /// Its workspace.
    pub workspace: String,
    /// This store's host continued it: its attachment here closes, and its session is told.
    pub mine: bool,
}

/// One candidate work of a task key.
struct Work {
    id: i64,
    gid: String,
    host: String,
    current: String,
    status: String,
    workspace: String,
    begin: i64,
}

/// Join every open attached work that another host's earlier work of its task key makes a second work of the task
/// (module doc), in the caller's store transaction, at `now`. The works joined.
pub fn join_concurrent(db: &SqliteStore, now: i64) -> StoreResult<Vec<Joined>> {
    let keys: Vec<String> = {
        let mut st = db.conn().prepare(
            "SELECT t.task_key FROM txn t JOIN workspace w ON w.id = t.workspace_id
              WHERE w.kind = ? AND t.task_key IS NOT NULL AND t.task_key != '' AND t.host IS NOT NULL AND t.host_id IS NOT NULL
              GROUP BY t.task_key HAVING COUNT(DISTINCT t.host) > 1 AND SUM(t.status = 'open') > 0",
        )?;
        let r = st.query_map([mascc_stig_core::workspace::ATTACHED], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
        r
    };
    let me = store_host(db)?;
    let mut out = vec![];
    for key in keys {
        let mut works: Vec<Work> = vec![];
        {
            let mut st = db.conn().prepare(
                "SELECT t.id, t.host, t.host_id, COALESCE(t.current_host, t.host), t.status, t.workspace_id FROM txn t JOIN workspace w ON w.id = t.workspace_id
                  WHERE w.kind = ? AND t.task_key = ? AND t.host IS NOT NULL AND t.host_id IS NOT NULL ORDER BY t.id",
            )?;
            let rows = st
                .query_map(params![mascc_stig_core::workspace::ATTACHED, key], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (id, host, host_id, current, status, workspace) in rows {
                let gid = format!("{host}:{host_id}");
                let Some(begin) = begin_clock(db, &gid)? else { continue };
                works.push(Work { id, gid, host, current, status, workspace, begin });
            }
        }
        works.sort_by(|a, b| (a.begin, &a.host).cmp(&(b.begin, &b.host)));
        for (i, x) in works.iter().enumerate() {
            if x.status != "open" || joined_into(db, x.id)?.is_some() {
                continue;
            }
            // The earliest work of another host that began before x and had not ended by then; undecided while the log
            // that would say it ended is not known past x's begin.
            let mut into: Option<&Work> = None;
            let mut undecided = false;
            for y in &works[..i] {
                if y.host == x.host {
                    continue;
                }
                match end_clock(db, &y.gid)? {
                    Some(end) if end < x.begin => continue,
                    Some(_) => {}
                    None if y.status == "open" && !y.current.is_empty() && known_clock(db, &y.current, &me)? <= x.begin => {
                        undecided = true;
                        break;
                    }
                    None => {}
                }
                into = Some(y);
                break;
            }
            let Some(y) = into.filter(|_| !undecided) else { continue };
            // The work it joined, or the one that work joined in turn: the one work of the task.
            let mut root = y.gid.clone();
            for _ in 0..works.len() {
                match crate::log::txn_of_global(db, &root)?.map(|t| joined_into(db, t)).transpose()?.flatten() {
                    Some(next) if next != root => root = next,
                    _ => break,
                }
            }
            join(db, x.id, &root, now)?;
            out.push(Joined { id: x.id, gid: x.gid.clone(), into: root, workspace: x.workspace.clone(), mine: x.current == me });
        }
    }
    Ok(out)
}

/// Join the work `id` into the work `into` (a global id) at `now`: closed, an `abort` event (recorded, not logged), its
/// sessions superseded, the readers of its changes told, its undelivered warnings to others withdrawn.
fn join(db: &SqliteStore, id: i64, into: &str, now: i64) -> StoreResult<()> {
    let ws: String = db.conn().query_row("SELECT workspace_id FROM txn WHERE id = ?", [id], |r| r.get(0))?;
    db.conn().execute("UPDATE txn SET status = 'aborted', ended_at = ? WHERE id = ?", params![now, id])?;
    let detail = json!({ "reason": JOINED, "joined": { "into": into } });
    crate::log::recording_only(|| db.insert_txn_event(id, "abort", now, Some(&detail)))?;
    db.conn().execute(
        "UPDATE session SET ended_at = ?, end_reason = 'superseded' WHERE workspace_id = ? AND ended_at IS NULL",
        params![now, ws],
    )?;
    crate::lease::reader_notices(db, id, now, true)?;
    Ok(())
}

/// Keep the work-in-progress ref of the workspace `ws` although its work ended: its work was joined into a work that
/// is still open (its state is what that host did of the task, kept until the task's work ends).
pub fn keeps_wip(db: &SqliteStore, ws: &str) -> StoreResult<bool> {
    let Some((_, into)) = joined_in_workspace(db, ws)? else { return Ok(false) };
    let open: Option<i64> = match crate::log::txn_of_global(db, &into)? {
        Some(t) => db.one("SELECT 1 FROM txn WHERE id = ? AND status = 'open'", [t])?,
        None => None,
    };
    Ok(open.is_some())
}
