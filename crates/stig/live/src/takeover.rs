//! A work's queue follows it to its next session (spec/hooks.md "The feed and the hook", spec/store.md §7.4
//! "Attempts"). Warnings are queued per session (`notification.recipient_session`), but they are for a work: a host
//! that runs each attempt of a task as a new session (a re-attach, a harness whose session id changed with its
//! transcript) must still get what was queued for the earlier one.
//!
//! - When a top-level session makes its first event in a workspace, the undelivered warnings of the workspace's open
//!   work queued for its other top-level sessions that are no longer live (ended: `SessionEnd`, a re-attach, superseded)
//!   move to it: one copy each, the same rows (so the same warning ids).
//! - In an attached workspace (one task, one agent at a time), that first event also supersedes the other top-level
//!   sessions of the workspace that have no call in flight (`end_reason` `superseded`): they are the same work's earlier
//!   sessions, which their harness will not end.
//! - Two live sessions of one work (a shared checkout) keep their own queues.

use mascc_stig_store::rusqlite::params;
use mascc_stig_store::shared::PENDING_CALL_MS;
use mascc_stig_store::{FromRow, NotificationRow, SqliteStore, StoreResult};

/// The `end_reason` of a session a re-attach of its task ended (`mascc workspace attach`).
pub const REATTACHED: &str = "reattached";
/// The `end_reason` of a session a newer session of its attached work replaced.
pub const SUPERSEDED: &str = "superseded";

/// The `end_reason` of a session whose work its host released (`mascc workspace release --task`).
pub const RELEASED: &str = "released";

/// Was a session with this `end_reason` ended by mascc for a newer one (its next event makes it live again)?
pub fn ended_by_mascc(reason: Option<&str>) -> bool {
    matches!(reason, Some(REATTACHED) | Some(SUPERSEDED) | Some(RELEASED))
}

/// `session`'s first event in `workspace` (an attached one: `attached`): supersede the attached work's other idle
/// sessions, and move the queues of the workspace's ended top-level sessions to it. How many warnings moved.
pub fn take_over(db: &SqliteStore, session: &str, workspace: &str, attached: bool, now: i64) -> StoreResult<usize> {
    if attached {
        db.conn().execute(
            "UPDATE session SET ended_at = ?1, end_reason = ?2
              WHERE workspace_id = ?3 AND id != ?4 AND parent_id IS NULL AND ended_at IS NULL
                AND NOT EXISTS (SELECT 1 FROM call c WHERE (c.session_id = session.id OR c.session_id IN (SELECT s.id FROM session s WHERE s.parent_id = session.id))
                                AND c.status = 'pending' AND c.ts_pre > ?5)",
            params![now, SUPERSEDED, workspace, session, now - PENDING_CALL_MS],
        )?;
    }
    let rows: Vec<NotificationRow> = {
        let mut st = db.conn().prepare(
            "SELECT n.* FROM notification n
              WHERE n.delivered_at IS NULL AND n.recipient_session != ?1
                AND n.recipient_session IN (SELECT s.id FROM session s WHERE s.workspace_id = ?2 AND s.parent_id IS NULL AND s.ended_at IS NOT NULL)
                AND n.recipient_txn IN (SELECT t.id FROM txn t WHERE t.workspace_id = ?2 AND t.status = 'open')
              ORDER BY n.id",
        )?;
        let r = st.query_map(params![session, workspace], NotificationRow::from_row)?.collect::<Result<Vec<_>, _>>()?;
        r
    };
    let mut moved = 0;
    for n in rows {
        let (id, from) = (n.id, n.recipient_session.as_str());
        let coalesce = n.coalesce_key.as_deref().map(|k| rekey(k, from, session));
        let dedupe = rekey(&n.dedupe_key, from, session);
        // The same warning already queued for this session (each live session had its row): keep that one.
        let dup: Option<i64> = db.one(
            "SELECT id FROM notification WHERE recipient_session = ?1 AND delivered_at IS NULL AND kind = ?2 AND path IS ?3 AND source_txn IS ?4 AND recipient_txn IS ?5
                AND (coalesce_key IS ?6 OR message = ?7) LIMIT 1",
            params![session, n.kind, n.path, n.source_txn, n.recipient_txn, coalesce, n.message],
        )?;
        let clash = db.one::<i64>("SELECT id FROM notification WHERE dedupe_key = ?", [&dedupe])?.is_some_and(|x| x != id);
        if dup.is_some() || clash {
            db.conn().execute("DELETE FROM notification WHERE id = ?", [id])?;
            continue;
        }
        db.conn().execute(
            "UPDATE notification SET recipient_session = ?1, coalesce_key = ?2, dedupe_key = ?3 WHERE id = ?4",
            params![session, coalesce, dedupe, id],
        )?;
        moved += 1;
    }
    Ok(moved)
}

/// A live warning's key (`live:<kind>:<recipient>:<source>:<path>…`) for another recipient; other keys as they are.
fn rekey(key: &str, from: &str, to: &str) -> String {
    let mut parts = key.splitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("live"), Some(kind), Some(rest)) => match rest.strip_prefix(from).and_then(|r| r.strip_prefix(':')) {
            Some(r) => format!("live:{kind}:{to}:{r}"),
            None => key.to_string(),
        },
        _ => key.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rekeys_live_keys_only() {
        assert_eq!(rekey("live:ww:s1:12:docs/a.txt", "s1", "s2"), "live:ww:s2:12:docs/a.txt");
        assert_eq!(rekey("live:ww:s1:12:docs/a.txt:7", "s1", "s2"), "live:ww:s2:12:docs/a.txt:7");
        assert_eq!(rekey("live:ww:s10:12:a", "s1", "s2"), "live:ww:s10:12:a");
        assert_eq!(rekey("landed:3:s1", "s1", "s2"), "landed:3:s1");
    }
}
