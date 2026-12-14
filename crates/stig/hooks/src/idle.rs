//! What changed while a work was idle (spec/hooks.md "After a pause"). A work idle past its lease loses what it held
//! (its write locks, its task's reservation); when it comes back, what matters to its agent is what others did
//! meanwhile to the files it had read or edited. Said once, at its next call that may write; nothing when nobody changed
//! them. No store words: no transaction, lease, lock or reservation.

use mascc_stig_core::agent::agent_word;
use mascc_stig_live::own::{label_of, own_words, title_of};
use mascc_stig_store::rusqlite::params;
use mascc_stig_store::{SqliteStore, Store, StoreResult};

/// One other work's writes to one of the files.
struct Change {
    path: String,
    who: String,
    lines: Option<(i64, i64)>,
    /// The idle work had edited the file (else only read it).
    edited: bool,
    /// The change is in the idle work's own workspace (a shared checkout): reading the file shows it.
    visible: bool,
}

/// The sentence for session `sid`, whose work `txn` was idle until `until` (when it came back): None when no other work
/// wrote, while it was idle, a file it had read or edited.
pub fn idle_note(db: &SqliteStore, sid: &str, txn: i64, until: i64) -> StoreResult<Option<String>> {
    let Some(t) = db.get_txn(txn)? else { return Ok(None) };
    // Idle since its last call before the expiry.
    let since: Option<i64> = db
        .one::<Option<i64>>(
            "SELECT MAX(COALESCE(c.ts_post, c.ts_pre)) FROM call c
              WHERE c.txn_id = ?1 AND c.rev_pre < (SELECT MAX(e.rev) FROM txn_event e WHERE e.txn_id = ?1 AND e.kind = 'expire')",
            params![txn],
        )?
        .flatten();
    let Some(since) = since else { return Ok(None) };
    let reader = label_of(db, sid)?;
    let mut st = db.conn().prepare(
        "WITH mine AS (
           SELECT a.resource_id AS rid, MAX(a.mode = 'write') AS edited FROM access a JOIN call c ON c.id = a.call_id
            WHERE c.txn_id = ?1 AND a.mode IN ('read', 'write') AND a.resource_id IS NOT NULL
              AND c.rev_pre < (SELECT MAX(e.rev) FROM txn_event e WHERE e.txn_id = ?1 AND e.kind = 'expire')
            GROUP BY a.resource_id)
         SELECT r.path, mine.edited, c.txn_id, ot.workspace_id, MIN(a.line_start), MAX(a.line_end),
                (SELECT c2.session_id FROM call c2 WHERE c2.txn_id = c.txn_id AND c2.session_id IS NOT NULL ORDER BY c2.id DESC LIMIT 1)
           FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id JOIN mine ON mine.rid = a.resource_id
           JOIN txn ot ON ot.id = c.txn_id
          WHERE a.mode = 'write' AND r.kind = 'file' AND c.txn_id <> ?1
            AND COALESCE(c.ts_post, c.ts_pre) > ?2 AND COALESCE(c.ts_post, c.ts_pre) <= ?3
          GROUP BY r.path, c.txn_id
          ORDER BY r.path, MIN(c.id)",
    )?;
    type Row = (String, bool, i64, Option<String>, Option<i64>, Option<i64>, Option<String>);
    let rows: Vec<Row> = st
        .query_map(params![txn, since, until], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
        .collect::<Result<_, _>>()?;
    let mut changes = Vec::new();
    for (path, edited, other, ws, a, b, session) in rows {
        let label = match &session {
            Some(s) => label_of(db, s)?,
            None => None,
        };
        let who = match (&label, &reader) {
            (Some(l), Some(r)) if l == r => own_words(title_of(db, other)?.as_deref()),
            _ => agent_word(label.as_deref(), session.as_deref().unwrap_or("")),
        };
        let lines = match (a, b) {
            (Some(a), Some(b)) if b >= a => Some((a, b)),
            _ => None,
        };
        changes.push(Change { path, who, lines, edited, visible: ws.as_deref() == Some(t.workspace.id.as_str()) });
    }
    Ok(sentence(&changes))
}

fn lines(c: &Change) -> String {
    match c.lines {
        Some((a, b)) if a == b => format!("{} line {a}", c.path),
        Some((a, b)) => format!("{} lines {a}–{b}", c.path),
        None => c.path.clone(),
    }
}

/// "While this work was idle, reviewer changed ledger/post.py lines 40–62, which you had edited. Read it again before
/// you change it."
fn sentence(changes: &[Change]) -> Option<String> {
    let first = changes.first()?;
    let files: std::collections::BTreeSet<&str> = changes.iter().map(|c| c.path.as_str()).collect();
    let one = files.len() == 1;
    let what = if changes.len() == 1 {
        format!("{} changed {}, which you had {}", first.who, lines(first), if first.edited { "edited" } else { "read" })
    } else {
        let each: Vec<String> =
            changes.iter().map(|c| format!("{} changed {} (you had {} it)", c.who, lines(c), if c.edited { "edited" } else { "read" })).collect();
        each.join("; ")
    };
    let (it, them) = if one { ("it", "it") } else { ("them", "them") };
    let todo = if changes.iter().all(|c| c.visible) {
        format!("Read {it} again before you change {them}.")
    } else {
        let change = if changes.len() == 1 { "their change is" } else { "these changes are" };
        format!("Account for what they changed before you change {them}: {change} not in your workspace yet, and both works meet when the second one lands.")
    };
    Some(format!("[mascc] While this work was idle, {what}. {todo}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(path: &str, who: &str, lines: Option<(i64, i64)>, edited: bool, visible: bool) -> Change {
        Change { path: path.into(), who: who.into(), lines, edited, visible }
    }

    #[test]
    fn it_names_the_files_and_ends_with_the_action() {
        assert_eq!(sentence(&[]), None);
        assert_eq!(
            sentence(&[c("ledger/post.py", "reviewer", Some((40, 62)), true, true)]).unwrap(),
            "[mascc] While this work was idle, reviewer changed ledger/post.py lines 40–62, which you had edited. Read it again before you change it."
        );
        assert_eq!(
            sentence(&[c("a.py", "bob", Some((3, 3)), false, true), c("b.py", "carol", None, true, true)]).unwrap(),
            "[mascc] While this work was idle, bob changed a.py line 3 (you had read it); carol changed b.py (you had edited it). Read them again before you change them."
        );
        assert_eq!(
            sentence(&[c("a.py", "bob", Some((3, 4)), true, false)]).unwrap(),
            "[mascc] While this work was idle, bob changed a.py lines 3–4, which you had edited. Account for what they changed before you change it: their change is not in your workspace yet, and both works meet when the second one lands."
        );
    }
}
