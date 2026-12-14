//! Contention management for the commit gate ("Contention management"): deferred
//! landings, the wait-for graph that bounds them, and reservations that give a starving task priority on its files.

use crate::{Db, Result};
use mascc_stig_core::{Policy, TxnRow};
use mascc_stig_store::rusqlite::{params, params_from_iter, OptionalExtension, Params};
use mascc_stig_store::{FromRow, Store};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// Landing failures that count towards starvation: the gate (or the target) turned the work away.
pub const STARVATION_CAUSES: [&str; 4] = ["findings", "conflict", "check", "moved"];

/// A land cause: one of STARVATION_CAUSES, or 'precondition' | 'deferred' | 'landed'.
pub type LandCause = &'static str;

/// A task: the orchestrator's MASCC_TASK, shared across retries; else the transaction itself.
pub fn task_key_of(t: &TxnRow) -> String {
    t.task_key_or_id()
}

fn txn_rows(db: &Db, sql: &str, p: impl Params) -> Result<Vec<TxnRow>> {
    let mut st = db.conn().prepare(sql)?;
    let rows = st.query_map(p, TxnRow::from_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn txns_of_task(db: &Db, key: &str) -> Result<Vec<TxnRow>> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^txn:(\d+)$").unwrap());
    if let Some(m) = re.captures(key) {
        let id: i64 = m[1].parse().unwrap_or(-1);
        return Ok(db.get_txn(id)?.into_iter().collect());
    }
    Ok(db.txns_of_task(key)?)
}

/// What a dirty read can wait for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyReadWait {
    /// The transaction to wait for (None: a retry that hasn't started).
    pub wait_for: Option<i64>,
    pub label: String,
}

/// What a dirty read of `sender_id`'s uncommitted work can wait for (stall): the sender while open
/// or landed; if aborted, its continuation (the retry of its task, else the next transaction on the same workspace
/// and branch), or the retry itself within `reservation_grace` of the abort. None: nothing to wait for.
pub fn dirty_read_wait(db: &Db, policy: &Policy, sender_id: i64, now: i64) -> Result<Option<DirtyReadWait>> {
    let Some(t) = db.get_txn(sender_id)? else { return Ok(None) };
    if t.status != "aborted" {
        return Ok(Some(DirtyReadWait { wait_for: Some(t.id), label: format!("txn #{}", t.id) }));
    }
    let later = match &t.task_key {
        Some(k) => txn_rows(db, "SELECT * FROM txn_workspace WHERE task_key = ? AND id > ? ORDER BY id", params![k, t.id])?,
        None => txn_rows(
            db,
            "SELECT * FROM txn_workspace WHERE workspace_id = ? AND branch IS ? AND id > ? ORDER BY id",
            params![t.workspace.id, t.branch, t.id],
        )?,
    };
    let of = match &t.task_key {
        Some(k) => format!("task {k}"),
        None => t.branch.clone().unwrap_or_else(|| "its workspace".into()),
    };
    if let Some(open) = later.iter().find(|x| x.status == "open") {
        return Ok(Some(DirtyReadWait { wait_for: Some(open.id), label: format!("txn #{} ({of}, redoing aborted txn #{})", open.id, t.id) }));
    }
    if later.iter().any(|x| x.status == "committed") {
        return Ok(None);
    }
    let abort: Option<Option<String>> = db.one("SELECT detail_json AS d FROM txn_event WHERE txn_id = ? AND kind = 'abort' ORDER BY id DESC LIMIT 1", [t.id])?;
    let released = abort.flatten().is_some_and(|d| d.contains("\"release\":true"));
    if !later.is_empty() || released || now - t.ended_at.unwrap_or(0) >= policy.landing.contention.reservation_grace_ms {
        return Ok(None);
    }
    Ok(Some(DirtyReadWait { wait_for: None, label: format!("the redo of aborted txn #{} ({of})", t.id) }))
}

/// Rejections of the task so far (all its transactions).
pub fn rejection_count(db: &Db, t: &TxnRow) -> Result<i64> {
    let ids: Vec<i64> = txns_of_task(db, &task_key_of(t))?.iter().map(|x| x.id).collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let causes = STARVATION_CAUSES.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ");
    let sql = format!(
        "SELECT COUNT(*) AS n FROM commit_rec WHERE result IN ('rejected', 'partial') AND cause IN ({causes}) AND txn_id IN ({})",
        ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ")
    );
    Ok(db.conn().query_row(&sql, params_from_iter(ids.iter()), |r| r.get(0))?)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reservation {
    pub id: i64,
    pub task_key: String,
    pub paths: Vec<String>,
    pub rejections: i64,
    pub created_at: i64,
    /// The task's open transaction, if any (None while a redo's transaction hasn't opened yet).
    pub holder: Option<TxnRow>,
}

/// Reservations in force: not released, and their task either has an open transaction or closed its last one less
/// than `reservation_grace` ago. Expired ones are released as a side effect.
pub fn active_reservations(db: &Db, policy: &Policy, now: i64) -> Result<Vec<Reservation>> {
    let mut st = db.conn().prepare("SELECT id, task_key, paths_json, rejections, created_at FROM reservation WHERE released_at IS NULL ORDER BY created_at, id")?;
    let rows: Vec<(i64, String, String, i64, i64)> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<std::result::Result<_, _>>()?;
    drop(st);
    let mut out = vec![];
    for (id, task_key, paths_json, rejections, created_at) in rows {
        let txns = txns_of_task(db, &task_key)?;
        let open = txns.iter().rfind(|t| t.status == "open").cloned();
        let last_ended = txns.iter().map(|t| t.ended_at.unwrap_or(0)).fold(0, i64::max);
        let is_txn_key = task_key.starts_with("txn:");
        let live = open.is_some() || (!is_txn_key && now - last_ended < policy.landing.contention.reservation_grace_ms);
        if !live {
            release_reservations(db, &task_key, now, if open.is_none() && is_txn_key { "transaction closed" } else { "grace expired" })?;
            continue;
        }
        out.push(Reservation { id, task_key, paths: serde_json::from_str(&paths_json).unwrap_or_default(), rejections, created_at, holder: open });
    }
    Ok(out)
}

/// Sort and dedupe as `[...new Set(x)].sort()`.
fn sorted_unique(v: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out: Vec<String> = v.into_iter().filter(|x| seen.insert(x.clone())).collect();
    mascc_stig_git::git::sort_js(&mut out);
    out
}

/// Reserve `paths` for the task of `t` (merged into its existing reservation, if any).
pub fn grant_reservation(db: &Db, t: &TxnRow, paths: &[String], rejections: i64, now: i64) -> Result<()> {
    let key = task_key_of(t);
    let cur: Option<(i64, String)> = db
        .conn()
        .query_row("SELECT id, paths_json FROM reservation WHERE task_key = ? AND released_at IS NULL ORDER BY id DESC LIMIT 1", [&key], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    if let Some((id, pj)) = cur {
        let old: Vec<String> = serde_json::from_str(&pj).unwrap_or_default();
        let merged = sorted_unique(old.into_iter().chain(paths.iter().cloned()));
        db.conn().execute(
            "UPDATE reservation SET paths_json = ?, rejections = ?, txn_id = ? WHERE id = ?",
            params![serde_json::to_string(&merged).unwrap(), rejections, t.id, id],
        )?;
        return Ok(());
    }
    db.conn().execute(
        "INSERT INTO reservation (task_key, txn_id, paths_json, rejections, created_at) VALUES (?, ?, ?, ?, ?)",
        params![key, t.id, serde_json::to_string(&sorted_unique(paths.iter().cloned())).unwrap(), rejections, now],
    )?;
    Ok(())
}

pub fn release_reservations(db: &Db, task_key: &str, now: i64, reason: &str) -> Result<i64> {
    Ok(mascc_stig_store::lease::release_reservations(db, task_key, now, reason)? as i64)
}

/// When the transaction's current streak of deferred landings began (None: its last landing wasn't deferred).
pub fn deferral_streak_start(db: &Db, txn_id: i64) -> Result<Option<i64>> {
    let mut st = db.conn().prepare("SELECT result, started_at FROM commit_rec WHERE txn_id = ? ORDER BY id DESC")?;
    let rows: Vec<(String, i64)> = st.query_map([txn_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
    let mut start = None;
    for (result, started_at) in rows {
        if result != "deferred" {
            break;
        }
        start = Some(started_at);
    }
    Ok(start)
}

/// Whom each open transaction is currently waiting for: its latest landing attempt, if deferred.
fn waits_for_graph(db: &Db) -> Result<HashMap<i64, Vec<i64>>> {
    let mut st = db.conn().prepare(
        "SELECT c.txn_id AS txn, c.result, c.waits_for_json AS w FROM commit_rec c JOIN txn t ON t.id = c.txn_id
       WHERE t.status = 'open' AND c.id = (SELECT MAX(id) FROM commit_rec WHERE txn_id = c.txn_id)",
    )?;
    let rows: Vec<(i64, String, Option<String>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?;
    let mut g = HashMap::new();
    for (txn, result, w) in rows {
        if let (true, Some(w)) = (result == "deferred", w.filter(|w| !w.is_empty())) {
            g.insert(txn, serde_json::from_str::<Vec<i64>>(&w).unwrap_or_default());
        }
    }
    Ok(g)
}

/// Would T waiting for `targets` close a cycle in the wait-for graph?
pub fn would_deadlock(db: &Db, t: i64, targets: &[i64]) -> Result<bool> {
    let g = waits_for_graph(db)?;
    let mut seen = HashSet::new();
    let mut stack: Vec<i64> = targets.to_vec();
    while let Some(x) = stack.pop() {
        if x == t {
            return Ok(true);
        }
        if !seen.insert(x) {
            continue;
        }
        if let Some(next) = g.get(&x) {
            stack.extend(next);
        }
    }
    Ok(false)
}

/// The starvation guard (src/gate.ts reserveIfStarving): after the task's n-th failure (landing.contention
/// starvation_after) for a cause that counts, reserve the files this landing writes and the blocking findings' files for
/// the task. Call inside a store transaction, after the failure is recorded. Some(the reserved paths) when the task is
/// starving (empty: nothing to reserve), None otherwise.
pub fn reserve_if_starving(db: &Db, policy: &Policy, t: &TxnRow, write_set: &[String], blocking: &[mascc_stig_core::Finding], cause: &str, now: i64) -> Result<Option<Vec<String>>> {
    let c = &policy.landing.contention;
    if c.starvation_after <= 0 || !STARVATION_CAUSES.contains(&cause) {
        return Ok(None);
    }
    let n = rejection_count(db, t)?;
    if n < c.starvation_after {
        return Ok(None);
    }
    let reserved = sorted_unique(write_set.iter().cloned().chain(blocking.iter().filter_map(|f| f.path.clone()).filter(|p| !p.is_empty())));
    if !reserved.is_empty() {
        grant_reservation(db, t, &reserved, n, now)?;
    }
    Ok(Some(reserved))
}
