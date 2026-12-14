//! One agent with several works in one repository (a host that runs the same agent on several tasks at once, each in a
//! workspace of its own): a warning about one of them, delivered to another, names it as the reader's own other work,
//! `your own other work, "<title>"` (`another session of yours` for an attached work without a title, or with the reader's own title), not as
//! another agent's (spec/hooks.md "Warning delivery").
//!
//! The text is rewritten at delivery: the name a warning was queued with is the source's agent name, and whether the
//! reader is the same agent is known only for the session that reads it. Its tier stays: the reader can no more change
//! its other work from here than another agent's (another session, another workspace), and the two meet when the
//! second one lands, as with anyone's.

use mascc_stig_core::NotificationRow;
use mascc_stig_store::{SqliteStore, Store, StoreResult};

/// The label a session goes by: its own, else its parent's. None: no label was given (its name is made from its id).
pub fn label_of(db: &SqliteStore, session_id: &str) -> StoreResult<Option<String>> {
    let Some(s) = db.get_session(session_id)? else { return Ok(None) };
    if let Some(l) = s.label.filter(|l| !l.trim().is_empty()) {
        return Ok(Some(l));
    }
    Ok(match &s.parent_id {
        Some(p) => db.get_session(p)?.and_then(|p| p.label).filter(|l| !l.trim().is_empty()),
        None => None,
    })
}

/// The agent a work's session goes by: the session's label (`MASCC_AGENT`, its own or its parent's), else, in an
/// attached workspace, the agent its attach gave (`--agent`). None: neither was given.
pub fn agent_of(db: &SqliteStore, session_id: &str, txn: Option<i64>) -> StoreResult<Option<String>> {
    if let Some(l) = label_of(db, session_id)? {
        return Ok(Some(l));
    }
    let Some(t) = txn.map(|t| db.get_txn(t)).transpose()?.flatten() else { return Ok(None) };
    if t.workspace.kind != mascc_stig_core::workspace::ATTACHED {
        return Ok(None);
    }
    Ok(labels(db, &t.workspace.id)?.and_then(|v| v.get("agent").and_then(serde_json::Value::as_str).map(str::to_string)).filter(|a| !a.trim().is_empty()))
}

/// The labels an attach gave a workspace (`{"agent", "title", "for"}`).
fn labels(db: &SqliteStore, ws_id: &str) -> StoreResult<Option<serde_json::Value>> {
    Ok(db.get_meta(&mascc_stig_git::attached::labels_key(ws_id))?.and_then(|j| serde_json::from_str(&j).ok()))
}

/// When `n` is about another work of its reader's own agent: that agent's label and the work's title (an attached
/// work's `--title`; another work's branch, else its task, else its workspace's name; None for an attached work
/// without a title: its task key is its host's id, never a name).
pub fn reader_own_work(db: &SqliteStore, n: &NotificationRow) -> StoreResult<Option<(String, Option<String>)>> {
    let (Some(src), Some(txn)) = (&n.source_session, n.source_txn) else { return Ok(None) };
    if n.recipient_txn == Some(txn) {
        return Ok(None);
    }
    let Some(label) = agent_of(db, src, Some(txn))? else { return Ok(None) };
    if agent_of(db, &n.recipient_session, n.recipient_txn)?.as_deref() != Some(label.as_str()) {
        return Ok(None);
    }
    // A host may give two works the same title (each its first prompt line): the title would name the reader's own.
    let mine = match n.recipient_txn {
        Some(r) => title_of(db, r)?,
        None => None,
    };
    let title = title_of(db, txn)?.filter(|t| mine.as_deref().is_none_or(|m| m.trim() != t.trim()));
    Ok(Some((label, title)))
}

/// How the reader's own other work `txn` is called: an attached work's `--title` (None without one); another work's
/// branch, else its task, else its workspace's name.
pub fn title_of(db: &SqliteStore, txn: i64) -> StoreResult<Option<String>> {
    let Some(t) = db.get_txn(txn)? else { return Ok(None) };
    if t.workspace.kind == mascc_stig_core::workspace::ATTACHED {
        return Ok(labels(db, &t.workspace.id)?.and_then(|v| v.get("title").and_then(serde_json::Value::as_str).map(str::to_string)).filter(|t| !t.trim().is_empty()));
    }
    Ok(Some(t.branch.clone().or_else(|| t.task_key.clone()).unwrap_or_else(|| t.workspace.short_name())))
}

/// The words for the reader's own other work: `your own other work, "<title>"`, or `another session of yours`.
pub fn own_words(title: Option<&str>) -> String {
    match title {
        Some(t) => format!("your own other work, \"{t}\""),
        None => "another session of yours".to_string(),
    }
}

/// `text` with the first mention of the agent `label` (with what follows it in parentheses: `bob (workspace wt-b,
/// branch b)`, `reviewer (for Alice; "Billing")`) said as the reader's own other work.
pub fn rewrite(text: &str, label: &str, title: Option<&str>) -> String {
    let own = own_words(title);
    let at = |from: usize| -> Option<usize> {
        let mut i = from;
        while let Some(k) = text[i..].find(label) {
            let k = i + k;
            let before = text[..k].chars().next_back();
            let after = text[k + label.len()..].chars().next();
            if before.is_none_or(|c| !c.is_alphanumeric()) && after.is_none_or(|c| !c.is_alphanumeric() && c != '-' && c != '_') {
                return Some(k);
            }
            i = k + label.len();
        }
        None
    };
    let Some(k) = at(0) else { return text.to_string() };
    let mut end = k + label.len();
    if text[end..].starts_with(" (") {
        // Up to the matching parenthesis (a title may hold one).
        let mut depth = 0;
        for (j, c) in text[end + 1..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = end + 1 + j + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = format!("{}{own}{}", &text[..k], &text[end..]);
    // What the text says of "their" work is the reader's.
    out = out.replacen(" in their uncommitted work", ", not committed yet", 1);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_and_its_workspace_become_the_readers_own_work() {
        assert_eq!(
            rewrite("a.py: bob (workspace wt-b, branch b) is also changing lines 3–4 in their uncommitted work. Coordinate.", "bob", Some("b")),
            "a.py: your own other work, \"b\" is also changing lines 3–4, not committed yet. Coordinate."
        );
        assert_eq!(
            rewrite("a.py: reviewer (for Alice; \"Billing (v2)\") changed f.", "reviewer", Some("Billing (v2)")),
            "a.py: your own other work, \"Billing (v2)\" changed f."
        );
        assert_eq!(rewrite("bobby changed it; bob changed it", "bob", Some("t")), "bobby changed it; your own other work, \"t\" changed it");
        assert_eq!(rewrite("a.py: builder (for local) is also changing line 6 in their uncommitted work.", "builder", None), "a.py: another session of yours is also changing line 6, not committed yet.");
        assert_eq!(rewrite("nobody here", "bob", Some("t")), "nobody here");
    }
}
