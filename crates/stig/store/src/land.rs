//! The landing's SQL (recording a landing, the accumulated checks, adopting a detached work):
//! `commit_rec`, `gate_check`, a detached work's new branch. (The notices to an aborted work's readers are `lease::reader_notices`.)

use crate::{SqliteStore, StoreResult};
use rusqlite::params;

/// One row of `commit_rec`: a landing attempt's outcome.
#[derive(Debug, Clone, Default)]
pub struct CommitRec<'a> {
    pub txn_id: i64,
    pub target: &'a str,
    pub base: Option<&'a str>,
    pub target_tip: Option<&'a str>,
    pub candidate: Option<&'a str>,
    pub result: &'a str,
    pub reason: Option<&'a str>,
    pub attempts: i64,
    /// The check runs without their output, as JSON.
    pub checks_json: String,
    pub started_at: i64,
    pub finished_at: i64,
    pub cause: &'a str,
    /// Deferred: the transactions it waits for, as JSON.
    pub waits_for_json: Option<String>,
}

pub fn insert_commit_rec(db: &SqliteStore, r: &CommitRec<'_>) -> StoreResult<()> {
    db.conn().execute(
        "INSERT INTO commit_rec (txn_id, target, base, target_tip, candidate, result, reason, attempts, checks_json, started_at, finished_at, cause, waits_for_json)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            r.txn_id,
            r.target,
            r.base,
            r.target_tip,
            r.candidate,
            r.result,
            r.reason,
            r.attempts,
            r.checks_json,
            r.started_at,
            r.finished_at,
            r.cause,
            r.waits_for_json
        ],
    )?;
    Ok(())
}

/// The accumulated acceptance checks in force (`--accept` with landing.accumulate), oldest first.
pub fn accumulated_checks(db: &SqliteStore) -> StoreResult<Vec<(String, Option<i64>)>> {
    let mut st = db.conn().prepare_cached("SELECT command, added_by_txn FROM gate_check WHERE active = 1 ORDER BY id")?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn add_gate_check(db: &SqliteStore, command: &str, txn_id: i64, now: i64) -> StoreResult<()> {
    db.conn().execute("INSERT INTO gate_check (command, added_by_txn, added_at) VALUES (?, ?, ?)", params![command, txn_id, now])?;
    Ok(())
}

/// A detached work put on `branch`: the transaction and its calls without a branch get it.
pub fn set_txn_branch(db: &SqliteStore, txn_id: i64, branch: &str) -> StoreResult<()> {
    db.conn().execute("UPDATE txn SET branch = ? WHERE id = ?", params![branch, txn_id])?;
    db.conn().execute("UPDATE call SET branch = ? WHERE txn_id = ? AND branch IS NULL", params![branch, txn_id])?;
    Ok(())
}

/// The newest open transaction of (workspace, branch): its id.
pub fn open_txn_id(db: &SqliteStore, workspace: &str, branch: Option<&str>) -> StoreResult<Option<i64>> {
    db.one("SELECT id FROM txn WHERE workspace_id = ? AND branch IS ? AND status = 'open' ORDER BY id DESC LIMIT 1", params![workspace, branch])
}
