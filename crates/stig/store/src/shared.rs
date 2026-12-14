//! Who is working in a checkout (`working_sessions`): the query shared mode, steering and the sync's
//! "a checkout shared with another session" read. "Working": the session has not ended, was seen in the last OPEN_MS,
//! and is not idle after the end of its turn (its last event is a Stop).

use rusqlite::params;

use crate::{SqliteStore, StoreResult};

/// A session not seen for this long, and never ended, is not working in its checkout any more (src/shared.ts OPEN_MS).
pub const OPEN_MS: i64 = 2 * 60 * 60 * 1000;

/// A session working in a checkout (src/shared.ts Peer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub id: String,
    pub label: Option<String>,
    pub agent_kind: String,
    /// A generic session's harness, as its host names it (`Cursor`).
    pub harness: Option<String>,
    pub started_at: Option<i64>,
    pub last_seen_at: Option<i64>,
}

/// Options of [`working_sessions`].
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkingOpts {
    /// Only top-level sessions (subagents fold into their parent).
    pub top_level: bool,
    /// Only sessions seen after this time.
    pub active_since: Option<i64>,
    /// `exclude`'s subagents count too.
    pub with_subagents: bool,
}

/// Sessions working in `workspace`, other than `exclude` and (unless with_subagents) its subagents.
pub fn working_sessions(db: &SqliteStore, workspace: &str, exclude: &str, now: i64, o: WorkingOpts) -> StoreResult<Vec<Peer>> {
    let since = (now - OPEN_MS).max(o.active_since.unwrap_or(0));
    let sql = format!(
        "SELECT s.id, s.label, s.agent_kind, s.started_at, s.last_seen_at, s.harness FROM session s
          WHERE s.workspace_id = ? AND s.id != ? AND COALESCE(s.parent_id, '') != ? AND s.ended_at IS NULL AND s.last_seen_at > ?
            {}
            AND NOT EXISTS (SELECT 1 FROM lifecycle l WHERE l.session_id = s.id AND l.event = 'Stop' AND l.rev >= s.last_seen_rev)
          ORDER BY s.started_at",
        if o.top_level { "AND s.parent_id IS NULL" } else { "" }
    );
    let parent = if o.with_subagents { "\0" } else { exclude };
    let mut st = db.conn().prepare(&sql)?;
    let rows = st
        .query_map(params![workspace, exclude, parent, since], |r| {
            Ok(Peer { id: r.get(0)?, label: r.get(1)?, agent_kind: r.get::<_, Option<String>>(2)?.unwrap_or_default(), harness: r.get(5)?, started_at: r.get(3)?, last_seen_at: r.get(4)? })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A session of the same owner as the one asking is quiet when it has had no event for this long and has no tool call
/// in flight: it does not hold back a sync or an end-of-turn landing of the other one (one owner is one
/// party). A harness without hooks may never say its turn ended (the Codex SDK runs none).
pub const SAME_OWNER_QUIET_MS: i64 = 2_000;
/// A tool call with no Post for this long is not in flight any more (its harness lost it).
pub const PENDING_CALL_MS: i64 = 10 * 60 * 1000;

/// `peers` without the sessions of `session`'s owner that are quiet ([`SAME_OWNER_QUIET_MS`]): those that still
/// work, as a sync or an end-of-turn landing of `session` must wait for. Sessions without an owner, or of another
/// owner, are kept.
pub fn holding_back(db: &SqliteStore, session: &str, peers: Vec<Peer>, now: i64) -> StoreResult<Vec<Peer>> {
    use crate::Store;
    let root = db.get_session(session)?.and_then(|r| r.parent_id).unwrap_or_else(|| session.to_string());
    let Some(mine) = session_owner(db, &root)? else { return Ok(peers) };
    let mut out = Vec::with_capacity(peers.len());
    for p in peers {
        let p_root = db.get_session(&p.id)?.and_then(|r| r.parent_id).unwrap_or_else(|| p.id.clone());
        if session_owner(db, &p_root)?.as_deref() == Some(mine.as_str()) {
            let quiet = p.last_seen_at.is_none_or(|t| now - t >= SAME_OWNER_QUIET_MS);
            let in_flight = db
                .one::<i64>(
                    "SELECT 1 FROM call c JOIN session s ON s.id = c.session_id WHERE (s.id = ?1 OR s.parent_id = ?1) AND c.status = 'pending' AND c.ts_pre > ?2 LIMIT 1",
                    params![p.id, now - PENDING_CALL_MS],
                )?
                .is_some();
            if quiet && !in_flight {
                continue;
            }
        }
        out.push(p);
    }
    Ok(out)
}

/// The lifecycle event that names a session's owner: the person (or party) a harness says the session works for
/// (`MASCC_OWNER`, the SDK's `begin({ owner })`). Sessions of one owner in one workspace are one party:
/// they share its open work, and are not "another agent in this same checkout" to each other.
pub const OWNER_EVENT: &str = "Owner";

/// The owner a harness named for `session`, if any (its newest `Owner` event).
pub fn session_owner(db: &SqliteStore, session: &str) -> StoreResult<Option<String>> {
    Ok(db
        .one::<Option<String>>(
            "SELECT json_extract(detail_json, '$.owner') FROM lifecycle WHERE session_id = ?1 AND event = ?2 ORDER BY id DESC LIMIT 1",
            params![session, OWNER_EVENT],
        )?
        .flatten())
}

/// Was work in this store begun with a harness: a session the SDK began (its agent kind `sdk`), or one a harness named
/// an owner for? Such a harness passes the hooks itself (the SDK's `hook()`, its observations), so the repository may
/// have no hook settings files at all (`mascc status`).
pub fn begun_by_harness(db: &SqliteStore) -> StoreResult<bool> {
    Ok(db
        .one::<i64>(
            "SELECT EXISTS (SELECT 1 FROM session WHERE agent_kind = 'sdk') OR EXISTS (SELECT 1 FROM lifecycle WHERE event = ?1)",
            params![OWNER_EVENT],
        )?
        .unwrap_or(0)
        != 0)
}

/// Record that `session` works for `owner` (when it is not recorded so already), and give its workspace that user
/// when it has none yet: warnings then name the person ("user <owner>"), as for a user over TCP. A workspace a
/// user's token registered keeps that user.
pub fn set_session_owner(db: &SqliteStore, session: &str, owner: &str, workspace: Option<&mascc_stig_core::Workspace>, now: i64) -> StoreResult<()> {
    use crate::Store;
    let owner = owner.trim();
    if owner.is_empty() {
        return Ok(());
    }
    if session_owner(db, session)?.as_deref() != Some(owner) {
        db.insert_lifecycle(Some(session), OWNER_EVENT, now, Some(&serde_json::json!({ "owner": owner })))?;
    }
    // A session with no label of its own (MASCC_AGENT) is named by its owner in other agents' warnings.
    db.conn().execute("UPDATE session SET label = ?1 WHERE id = ?2 AND label IS NULL", params![owner, session])?;
    if let Some(ws) = workspace {
        db.see_workspace(ws)?;
        if db.workspace_user(&ws.id)?.is_none() {
            db.set_workspace_user(&ws.id, owner)?;
        }
    }
    Ok(())
}

/// The owner of the work in a workspace, for `automation.owners`: the workspace's user (the first owner a harness
/// named for a session there, or the token's user over TCP), else `fallback` (the owner this event's harness names).
pub fn work_owner(db: &SqliteStore, workspace_id: Option<&str>, fallback: Option<&str>) -> Option<String> {
    use crate::Store;
    workspace_id
        .and_then(|id| db.workspace_user(id).ok().flatten())
        .or_else(|| fallback.map(str::to_string))
        .filter(|o| !o.trim().is_empty())
}

/// `policy` for the work of the workspace `workspace_id`: `automation.owners.<its owner>` on top ([`work_owner`]), and
/// the delivery limits its attach set ([`work_limits`]).
pub fn for_work_owner(db: &SqliteStore, mut policy: mascc_stig_core::Policy, workspace_id: Option<&str>, fallback: Option<&str>) -> mascc_stig_core::Policy {
    if !policy.automation.owners.is_empty() {
        policy.automation = policy.automation.for_owner(work_owner(db, workspace_id, fallback).as_deref());
    }
    if let Some(ws) = workspace_id {
        let limits = work_limits(db, ws);
        if let Some(n) = limits.max_per_delivery {
            policy.warn.max_per_delivery = n;
        }
        // Its ceiling counts the work's interruptions rather than a session's: mascc-stig-live `signals::ceiling`.
        if let Some(n) = limits.interruptions_per_hour {
            policy.signals.budget = n;
        }
    }
    policy
}

/// The delivery limits an attach set for its work (`mascc workspace attach --max-per-delivery`,
/// `--interruptions-per-hour`), over the policy's `warn.max_per_delivery` and `signals.budget` for that work only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkLimits {
    pub max_per_delivery: Option<i64>,
    pub interruptions_per_hour: Option<i64>,
}

/// The meta key an attached workspace's labels, target and delivery limits are kept under (spec/store.md §7.4).
pub fn attached_labels_key(workspace_id: &str) -> String {
    format!("attached-labels:{workspace_id}")
}

/// The delivery limits of the work of `workspace_id` (none: the policy's). Only an attached workspace has them; a
/// value out of range is ignored.
pub fn work_limits(db: &SqliteStore, workspace_id: &str) -> WorkLimits {
    use crate::Store;
    let Some(v) = db.get_meta(&attached_labels_key(workspace_id)).ok().flatten().and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok()) else {
        return WorkLimits::default();
    };
    let n = |k: &str| v.get(k).and_then(serde_json::Value::as_i64);
    WorkLimits {
        max_per_delivery: n("max_per_delivery").filter(|m| (1..=mascc_stig_core::policy::MAX_PER_DELIVERY_LIMIT).contains(m)),
        interruptions_per_hour: n("interruptions_per_hour").filter(|m| *m >= 0),
    }
}

/// Do two sessions work for the same owner, as their harness said?
pub fn same_owner(db: &SqliteStore, a: &str, b: &str) -> StoreResult<bool> {
    let oa = session_owner(db, a)?;
    Ok(oa.is_some() && oa == session_owner(db, b)?)
}
