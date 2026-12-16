//! Transaction leases, as in etcd: an expired lease releases what is attached to it (the transaction's
//! write locks and its task's reservation), not the work: the transaction stays open, in the state `expired`, and
//! landable. A prepared transaction does not expire, nor a held one (its host said it waits), nor one that never had a
//! lease.

use crate::{expired_sql, FromRow, NewNotification, Store, StoreResult, SqliteStore, TxnRow};
use mascc_stig_core::agent::agent_word;
use rusqlite::{params, OptionalExtension};
use serde_json::json;

/// The reason recorded on a transaction whose lease expired.
pub const LEASE_EXPIRED: &str = "lease_expired";

/// A transaction's lease, as `status --json`, `check --json` and the SDK show it.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaseView {
    /// 'active' | 'expired' | 'none'
    pub state: &'static str,
    pub expires_at: Option<i64>,
    /// The store revision of its last renewal.
    pub renewed_at: Option<i64>,
}

pub fn lease_of(s: &SqliteStore, t: &TxnRow) -> StoreResult<LeaseView> {
    if t.status != "open" || t.lease_expires_at.is_none() {
        return Ok(LeaseView { state: "none", expires_at: None, renewed_at: t.lease_rev });
    }
    let expired: Option<i64> = s.one(&format!("SELECT {} AS x FROM txn t WHERE t.id = ?", expired_sql("t")), [t.id])?;
    Ok(LeaseView { state: if expired.unwrap_or(0) != 0 { "expired" } else { "active" }, expires_at: t.lease_expires_at, renewed_at: t.lease_rev })
}

/// Two-phase commit's prepared state (src/prepared.ts PreparedState).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedState {
    /// When it was prepared.
    pub ts: i64,
    /// The integration branch it was validated against, and its tip then.
    pub target: String,
    pub base: Option<String>,
    /// The workspace's HEAD when it was prepared.
    pub head: Option<String>,
}

impl PreparedState {
    pub fn to_json(&self) -> serde_json::Value {
        json!({ "ts": self.ts, "target": self.target, "base": self.base, "head": self.head })
    }
}

/// The transaction's prepared state (the last `prepare` / `unprepare` event is a `prepare`), or None when it is active
/// (never prepared, or a write came after). An unreadable detail is an error, as JSON.parse throws.
pub fn prepared_state(s: &SqliteStore, txn_id: i64) -> StoreResult<Option<PreparedState>> {
    let row: Option<(String, i64, Option<String>)> = s
        .conn()
        .query_row(
            "SELECT kind, ts, detail_json FROM txn_event WHERE txn_id = ? AND kind IN ('prepare', 'unprepare') ORDER BY id DESC LIMIT 1",
            [txn_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((kind, ts, detail)) = row else { return Ok(None) };
    if kind != "prepare" {
        return Ok(None);
    }
    let d: serde_json::Value = match detail.filter(|s| !s.is_empty()) {
        Some(t) => serde_json::from_str(&t).map_err(|e| crate::StoreError::Other(e.to_string()))?,
        None => json!({}),
    };
    let field = |k: &str| d.get(k).and_then(serde_json::Value::as_str).map(str::to_string);
    Ok(Some(PreparedState { ts, target: field("target").unwrap_or_default(), base: field("base"), head: field("head") }))
}

/// Expire the open transactions whose lease ran out before `now` (each in its own store transaction, which checks
/// again: two processes may notice at once). Returns the ids it expired.
pub fn expire_leases(s: &SqliteStore, now: i64) -> StoreResult<Vec<i64>> {
    // A work another host continues expires by that host's clock: its `expire` comes from its log (spec/distributed.md).
    let due = format!("t.status = 'open' AND t.lease_expires_at < ? AND NOT {} AND COALESCE(t.current_host, t.host) IS (SELECT value FROM meta WHERE key = 'host')", expired_sql("t"));
    let ids: Vec<i64> = {
        let mut st = s.conn().prepare(&format!("SELECT t.id FROM txn t WHERE {due} ORDER BY t.id"))?;
        let rows = st.query_map([now], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let mut out = vec![];
    for id in ids {
        // A prepared work does not expire, nor a held one (until its --until passes).
        if prepared_state(s, id)?.is_some() || held(s, id, now)?.is_some() {
            continue;
        }
        let done = s.with_tx(|s| {
            let t = s.conn().query_row(&format!("SELECT t.* FROM txn_workspace t WHERE t.id = ? AND {due}"), params![id, now], TxnRow::from_row).optional()?;
            let Some(t) = t else { return Ok(false) };
            s.insert_txn_event(id, "expire", now, Some(&json!({ "reason": LEASE_EXPIRED, "lease_expires_at": t.lease_expires_at })))?;
            release_reservations(s, &t.task_key_or_id(), now, LEASE_EXPIRED)?;
            reader_notices(s, id, now, false)?;
            Ok(true)
        })?;
        if done {
            out.push(id);
        }
    }
    Ok(out)
}

/// Did this session (or a subagent of it) work in the transaction before its lease last expired? Only such a session
/// is told, when its event makes the work active again, that the work had lapsed: a session arriving at an idle work
/// (a new worker reading a file in the main checkout, whose work has had no activity for hours) never had it.
pub fn worked_before_expiry(s: &SqliteStore, txn_id: i64, session_id: &str) -> StoreResult<bool> {
    let n: Option<i64> = s.one(
        "SELECT COUNT(*) FROM call c
          WHERE c.txn_id = ?1
            AND (c.session_id = ?2 OR c.session_id IN (SELECT id FROM session WHERE parent_id = ?2))
            AND c.rev_pre < (SELECT MAX(e.rev) FROM txn_event e WHERE e.txn_id = ?1 AND e.kind = 'expire')",
        params![txn_id, session_id],
    )?;
    Ok(n.unwrap_or(0) > 0)
}

/// Release a task's reservations (src/contention.ts).
pub fn release_reservations(s: &SqliteStore, task_key: &str, now: i64, reason: &str) -> StoreResult<usize> {
    Ok(s.conn().execute("UPDATE reservation SET released_at = ?, release_reason = ? WHERE task_key = ? AND released_at IS NULL", params![now, reason, task_key])?)
}

/// The live top-level sessions that worked in a transaction (src/notify-findings.ts txnRecipients).
pub fn txn_recipients(s: &SqliteStore, txn_id: i64) -> StoreResult<Vec<String>> {
    let mut st = s.conn().prepare(
        "SELECT DISTINCT COALESCE(s.parent_id, s.id) AS id FROM call c
           JOIN session s ON s.id = c.session_id
           LEFT JOIN session top ON top.id = COALESCE(s.parent_id, s.id)
          WHERE c.txn_id = ?
            AND (top.id IS NULL OR (top.parent_id IS NULL AND top.ended_at IS NULL))
          ORDER BY 1",
    )?;
    let rows = st.query_map([txn_id], |r| r.get(0))?.collect::<Result<Vec<String>, _>>()?;
    Ok(rows)
}

/// A work in words: "bob (workspace wt-b, branch b)" (src/peek.ts workName); without a label and with an opaque
/// session id, "another agent (…)".
pub fn work_name(s: &SqliteStore, txn_id: i64) -> StoreResult<String> {
    let t = s.get_txn(txn_id)?;
    let who: Option<(String, Option<String>)> = s
        .conn()
        .query_row(
            "SELECT c.session_id AS sessionId, COALESCE(s.label, ps.label) AS label FROM call c LEFT JOIN session s ON s.id = c.session_id
             LEFT JOIN session ps ON ps.id = s.parent_id WHERE c.txn_id = ? AND c.session_id IS NOT NULL ORDER BY c.id DESC LIMIT 1",
            [txn_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    // An attached work (a directory its host manages) is named by its labels, never by its directory or branch.
    let attached = match &t {
        Some(t) if t.workspace.kind == mascc_stig_core::workspace::ATTACHED => {
            let v: Option<serde_json::Value> = s.get_meta(&crate::shared::attached_labels_key(&t.workspace.id))?.and_then(|j| serde_json::from_str(&j).ok());
            let f = |k: &str| v.as_ref().and_then(|v| v.get(k)).and_then(serde_json::Value::as_str).map(str::to_string);
            Some(match (f("for"), f("title")) {
                (Some(w), Some(t)) => format!("for {w}; \"{t}\""),
                (Some(w), None) => format!("for {w}"),
                (None, Some(t)) => format!("\"{t}\""),
                (None, None) => "an attached work".into(),
            })
        }
        _ => None,
    };
    let where_ = match (&t, attached) {
        (_, Some(l)) => format!(" ({l})"),
        (Some(t), None) => {
            let base = t.workspace.short_name();
            format!(" (workspace {base}{})", t.branch.as_ref().map(|b| format!(", branch {b}")).unwrap_or_default())
        }
        (None, None) => String::new(),
    };
    let name = match who {
        Some((sid, label)) => agent_word(label.as_deref(), &sid),
        None => "another work".to_string(),
    };
    Ok(format!("{name}{where_}"))
}

/// What a reader saw of the work: (path, symbol).
type Seen = (String, Option<String>);

/// Warn the agents that read an aborted (or expired) work's unlanded changes (src/aborted.ts); a look with `mascc diff`
/// is no read of it. Inside a store
/// transaction. Returns (readers, queued, withdrawn).
pub fn reader_notices(s: &SqliteStore, aborted: i64, now: i64, abort: bool) -> StoreResult<(Vec<i64>, usize, usize)> {
    let withdrawn = s.conn().execute("DELETE FROM notification WHERE source_txn = ? AND delivered_at IS NULL AND recipient_txn IS NOT ?", params![aborted, aborted])?;
    let rows: Vec<(i64, String, Option<String>)> = {
        let mut st = s.conn().prepare("SELECT txn_id AS txnId, path, symbol FROM peek WHERE peer_txn = ? AND txn_id != ? AND source != 'command' ORDER BY id")?;
        let r = st.query_map(params![aborted, aborted], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        r
    };
    let mut by_reader: Vec<(i64, Vec<Seen>)> = vec![];
    for (reader, path, symbol) in rows {
        if s.get_txn(reader)?.is_none_or(|t| t.status != "open") {
            continue;
        }
        let i = match by_reader.iter().position(|(r, _)| *r == reader) {
            Some(i) => i,
            None => {
                by_reader.push((reader, vec![]));
                by_reader.len() - 1
            }
        };
        let list = &mut by_reader[i].1;
        if !list.iter().any(|(p, sy)| *p == path && *sy == symbol) {
            list.push((path, symbol));
        }
    }
    let who = work_name(s, aborted)?;
    let why = if abort { "abort" } else { "expire" };
    let mut queued = 0;
    for (reader, seen) in &by_reader {
        let deps: Vec<(i64, String, String)> = {
            let mut st = s.conn().prepare("SELECT id, path, symbol FROM peek_dep WHERE txn_id = ? AND peer_txn = ?")?;
            let r = st.query_map(params![reader, aborted], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
            r
        };
        let what: Vec<String> = seen.iter().map(|(p, sy)| match sy {
            Some(sy) if !sy.is_empty() => format!("{sy} ({p})"),
            _ => p.clone(),
        }).collect();
        let uses: Vec<String> = deps.iter().map(|d| d.2.clone()).collect();
        let read = format!(
            "You read its uncommitted changes: {}{}. ",
            what.iter().take(4).cloned().collect::<Vec<_>>().join(", "),
            if what.len() > 4 { ", …" } else { "" }
        );
        let mut uniq: Vec<String> = vec![];
        for u in &uses {
            if !uniq.contains(u) {
                uniq.push(u.clone());
            }
        }
        let used = uniq.join(", ");
        let message = if abort {
            format!(
                "txn #{aborted}, {who}, was aborted: its unlanded work will never land. {read}{}",
                if uses.is_empty() {
                    "Don't build on it: use the integration branch's version.".to_string()
                } else {
                    format!("Your code uses its version of {used}: change it to work with the integration branch's version, or it can't land.")
                }
            )
        } else {
            format!(
                "txn #{aborted}, {who}, has expired: its owner stopped working on it, so it may not land. {read}{}",
                if uses.is_empty() {
                    "Don't build on it unless it lands: use the integration branch's version.".to_string()
                } else {
                    format!("Your code uses its version of {used}: it can land only after theirs, which may not happen; consider changing it to work with the integration branch's version.")
                }
            )
        };
        let read_json: Vec<serde_json::Value> = seen.iter().map(|(p, sy)| json!({"path": p, "symbol": sy})).collect();
        let mut detail = serde_json::Map::new();
        detail.insert(if abort { "aborted" } else { "expired" }.into(), json!(aborted));
        detail.insert("read".into(), json!(read_json));
        detail.insert("uses".into(), json!(uses));
        for rec in txn_recipients(s, *reader)? {
            let rev_part = if abort { String::new() } else { format!(":{}", s.current_revision()?) };
            let n = NewNotification {
                recipient_session: rec.clone(),
                recipient_txn: Some(*reader),
                source_txn: Some(aborted),
                kind: "dirty_read".into(),
                severity: if uses.is_empty() { "medium" } else { "high" }.into(),
                path: Some(seen[0].0.clone()),
                message: message.clone(),
                detail_json: Some(mascc_stig_core::json::stringify(&serde_json::Value::Object(detail.clone()))),
                dedupe_key: format!("{why}:{aborted}:{reader}:{rec}{rev_part}"),
                coalesce_key: Some(format!("{why}:{aborted}:{reader}")),
                created_at: now,
                ..Default::default()
            };
            if s.enqueue_notification(&n)? {
                queued += 1;
            }
        }
        if abort {
            for d in &deps {
                s.conn().execute("UPDATE peek_dep SET dropped_warned = 1 WHERE id = ?", [d.0])?;
            }
        }
    }
    Ok((by_reader.into_iter().map(|(r, _)| r).collect(), queued, withdrawn))
}

/// A work's hold (`mascc workspace hold`, spec/store.md §5.2 "Held"): its host said it waits, for a person most often.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    /// When it was held.
    pub since: i64,
    /// What it waits for (`--reason`), as its host said it: "waiting on Alice".
    pub reason: Option<String>,
    /// When the hold ends by itself (`--until`), None: until a resume.
    pub until: Option<i64>,
}

impl Hold {
    /// Whether the hold still holds at `now` (its `--until` not passed).
    pub fn holds(&self, now: i64) -> bool {
        self.until.is_none_or(|u| now < u)
    }

    /// The hold in words, after a work's name: `is paused: waiting on Alice` (or `is paused`).
    pub fn words(&self) -> String {
        match &self.reason {
            Some(r) => format!("is paused: {r}"),
            None => "is paused".into(),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        json!({ "reason": self.reason, "since": self.since, "until": self.until })
    }
}

/// The work's last hold when its last `hold` / `resume` event is a `hold` (whether its `--until` passed or not).
pub fn last_hold(s: &SqliteStore, txn_id: i64) -> StoreResult<Option<Hold>> {
    let row: Option<(String, i64, Option<String>)> = s
        .conn()
        .prepare_cached("SELECT kind, ts, detail_json FROM txn_event WHERE txn_id = ? AND kind IN ('hold', 'resume') ORDER BY id DESC LIMIT 1")?
        .query_row([txn_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((_, ts, detail)) = row.filter(|r| r.0 == "hold") else { return Ok(None) };
    let d: serde_json::Value = detail.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    Ok(Some(Hold {
        since: ts,
        reason: d.get("reason").and_then(serde_json::Value::as_str).map(str::to_string),
        until: d.get("until").and_then(serde_json::Value::as_i64),
    }))
}

/// The work's hold if it holds at `now` (held, and its `--until` not passed): no lease expiry, no idle abandonment.
pub fn held(s: &SqliteStore, txn_id: i64, now: i64) -> StoreResult<Option<Hold>> {
    Ok(last_hold(s, txn_id)?.filter(|h| h.holds(now)))
}

/// Hold an open work (inside the caller's store transaction): a `hold` event, and its lease renewed (an expired work
/// becomes active, so it keeps what it holds from now on). A hold of a held work replaces it.
pub fn hold(s: &SqliteStore, txn_id: i64, now: i64, ttl_ms: i64, reason: Option<&str>, until: Option<i64>) -> StoreResult<()> {
    s.insert_txn_event(txn_id, "hold", now, Some(&json!({ "reason": reason, "until": until })))?;
    s.conn().execute("UPDATE txn SET lease_expires_at = ? WHERE id = ? AND status = 'open' AND lease_expires_at IS NOT NULL", params![now + ttl_ms, txn_id])?;
    Ok(())
}

/// Resume a held work (inside the caller's store transaction): a `resume` event (`detail`: `{"explicit": true}` for
/// `mascc workspace resume`, `{"explicit": false, "event": …}` for its next hook event) and its lease renewed, so
/// its TTL starts again now. False when it was not held (its last hold/resume event is not a hold).
pub fn resume(s: &SqliteStore, txn_id: i64, now: i64, ttl_ms: i64, detail: &serde_json::Value) -> StoreResult<bool> {
    if last_hold(s, txn_id)?.is_none() {
        return Ok(false);
    }
    s.insert_txn_event(txn_id, "resume", now, Some(detail))?;
    s.conn().execute("UPDATE txn SET lease_expires_at = ? WHERE id = ? AND status = 'open' AND lease_expires_at IS NOT NULL", params![now + ttl_ms, txn_id])?;
    Ok(true)
}

/// A work's liveness, as others' warnings see it (spec/store.md §5.4): `Active`; `Idle` when nothing was heard of it
/// for `warn.idle_after` (warnings about it say so, at most `low`, at `digest`); `Dormant` after `warn.dormant_after`
/// (nothing names it until it is active again). `since` is when it was last heard of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    Active,
    Idle { since: i64 },
    Dormant { since: i64 },
}

impl Liveness {
    /// When it was last heard of, if it is idle or dormant.
    pub fn since(&self) -> Option<i64> {
        match self {
            Liveness::Active => None,
            Liveness::Idle { since } | Liveness::Dormant { since } => Some(*since),
        }
    }

    pub fn is_idle(&self) -> bool {
        matches!(self, Liveness::Idle { .. })
    }

    pub fn is_dormant(&self) -> bool {
        matches!(self, Liveness::Dormant { .. })
    }

    /// `active`, `idle` or `dormant`.
    pub fn word(&self) -> &'static str {
        match self {
            Liveness::Active => "active",
            Liveness::Idle { .. } => "idle",
            Liveness::Dormant { .. } => "dormant",
        }
    }
}

/// When an open work was last heard of: its begin, its calls (by the times its host recorded, for a work synced from
/// another host), its own events (`begin`, `attach`, `prepare`, `unprepare`, `hold`, `resume`; not what mascc recorded
/// about it: an expiry, a background probe, a sync), the last event of any session in its workspace, and the end
/// (`--until`) of its last hold once it passed.
pub fn last_heard(s: &SqliteStore, t: &TxnRow, now: i64) -> StoreResult<i64> {
    let mut last = t.began_at.unwrap_or(0);
    let ev: Option<i64> = s
        .conn()
        .prepare_cached("SELECT MAX(ts) FROM txn_event WHERE txn_id = ? AND kind IN ('begin', 'attach', 'prepare', 'unprepare', 'hold', 'resume')")?
        .query_row([t.id], |r| r.get(0))?;
    let call: Option<i64> = s
        .conn()
        .prepare_cached("SELECT MAX(MAX(COALESCE(ts_pre, 0), COALESCE(ts_post, 0))) FROM call WHERE txn_id = ?")?
        .query_row([t.id], |r| r.get(0))?;
    let seen: Option<i64> = s.conn().prepare_cached("SELECT MAX(last_seen_at) FROM session WHERE workspace_id = ?")?.query_row([&t.workspace.id], |r| r.get(0))?;
    last = last.max(ev.unwrap_or(0)).max(call.unwrap_or(0)).max(seen.unwrap_or(0));
    if let Some(u) = last_hold(s, t.id)?.and_then(|h| h.until).filter(|u| *u <= now) {
        last = last.max(u);
    }
    Ok(last)
}

/// An open work's liveness at `now` for others' warnings, with `warn.idle_after` and `warn.dormant_after` (None: off).
/// A work that is not open, or that its host holds, is active (its own rules apply: landed, dropped, paused); a
/// prepared one is idle at most (it waits to land, so what it changes is about to be on the target).
pub fn liveness(s: &SqliteStore, t: &TxnRow, now: i64, idle_after: Option<i64>, dormant_after: Option<i64>) -> StoreResult<Liveness> {
    if t.status != "open" || (idle_after.is_none() && dormant_after.is_none()) || held(s, t.id, now)?.is_some() {
        return Ok(Liveness::Active);
    }
    let since = last_heard(s, t, now)?;
    let quiet = now - since;
    if dormant_after.is_some_and(|d| quiet >= d) && prepared_state(s, t.id)?.is_none() {
        return Ok(Liveness::Dormant { since });
    }
    if idle_after.is_some_and(|i| quiet >= i) || dormant_after.is_some_and(|d| quiet >= d) {
        return Ok(Liveness::Idle { since });
    }
    Ok(Liveness::Active)
}
