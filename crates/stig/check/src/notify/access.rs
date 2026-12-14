//! The warnings about a work's accesses to another workspace's files (`isolation_violation` `cross_workspace`): one
//! per (recipient session, other workspace) while the recipient's work is open, not one per file
//! (one review pass over another worktree would otherwise make a row per file it read).
//!
//! `mascc check` still has one finding per (file, workspace); here a report's findings about one workspace become one
//! notification for each session that made them. The first creates it; a later access to another file of that
//! workspace (by a later check of the same work) updates it: its files (`detail_json.workspaceAccess.files`), their
//! count, the last time, its severity (the highest), its calls and its message, while it is undelivered. Once it was
//! delivered (the tiers decide; by default these are recorded, never delivered), what it did not tell (another file,
//! a write after a read: a higher severity) goes to a new row, the next of that chain, so it can be told in turn. A
//! new chain for a new work of the recipient (its transaction id is in the key) or a new work in the other workspace
//! (that work's id is in the key).

use std::collections::HashMap;

use mascc_stig_core::types::Other;
use mascc_stig_core::{Finding, NewNotification, Severity};
use mascc_stig_store::rusqlite::params;
use mascc_stig_store::Store;
use serde_json::{json, Value};

use super::{basename, finding_message, name_list, slice_to, utf16_len, MAX_MESSAGE};
use crate::check::TxnReport;
use crate::{Db, Result};

/// What became of a group's accesses.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// A new notification.
    Queued,
    /// An undelivered one now tells more.
    Updated,
    /// Already told (or queued): nothing changed.
    Same,
}

/// One file of the other workspace (None: the workspace as a whole, a search or a command with no path).
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    path: Option<String>,
    severity: Severity,
    /// "read", "searched", "wrote", "ran commands" (breaches.rs `verbs`), in that order.
    verbs: Vec<String>,
    call_ids: Vec<i64>,
}

const VERBS: &[&str] = &["read", "searched", "wrote", "ran commands"];

/// The verbs a cross-workspace finding's message starts with (breaches.rs: "read and wrote <path> from workspace …").
fn verbs_of(message: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = message;
    'next: loop {
        for v in VERBS {
            if let Some(r) = rest.strip_prefix(v) {
                out.push(v.to_string());
                match r.strip_prefix(" and ") {
                    Some(r) => {
                        rest = r;
                        continue 'next;
                    }
                    None => break 'next,
                }
            }
        }
        break;
    }
    out
}

fn entry_of(f: &Finding) -> Entry {
    let mut call_ids = f.call_ids.clone();
    call_ids.sort();
    Entry { path: f.path.clone(), severity: f.severity, verbs: verbs_of(&f.message), call_ids }
}

fn entry_json(e: &Entry) -> Value {
    json!({ "path": e.path, "severity": e.severity.as_str(), "verbs": e.verbs, "callIds": e.call_ids })
}

fn entries_of(detail: Option<&str>) -> Vec<Entry> {
    let d: Value = detail.and_then(|d| serde_json::from_str(d).ok()).unwrap_or(Value::Null);
    d["workspaceAccess"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| Entry {
            path: e["path"].as_str().map(str::to_string),
            severity: e["severity"].as_str().and_then(Severity::parse).unwrap_or(Severity::Medium),
            verbs: e["verbs"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect(),
            call_ids: e["callIds"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect(),
        })
        .collect()
}

/// `e` adds nothing to what `told` says: its file, at a severity as high, with every verb. (A re-read of a told file
/// tells nothing new; a write after a told read does.)
fn covered(e: &Entry, told: &[Entry]) -> bool {
    told.iter().any(|t| t.path == e.path && t.severity >= e.severity && e.verbs.iter().all(|v| t.verbs.contains(v)))
}

/// Merge `e` into `into`; whether anything changed.
fn merge(into: &mut Vec<Entry>, e: &Entry) -> bool {
    let Some(t) = into.iter_mut().find(|t| t.path == e.path) else {
        into.push(e.clone());
        return true;
    };
    let before = t.clone();
    t.severity = t.severity.max(e.severity);
    for v in &e.verbs {
        if !t.verbs.contains(v) {
            t.verbs.push(v.clone());
        }
    }
    t.verbs.sort_by_key(|v| VERBS.iter().position(|x| x == v));
    for c in &e.call_ids {
        if !t.call_ids.contains(c) {
            t.call_ids.push(*c);
        }
    }
    t.call_ids.sort();
    *t != before
}

/// The open work in the workspace at `locator` (None: none, as for the main checkout).
fn open_work_in(db: &Db, locator: &str) -> Result<Option<i64>> {
    Ok(db.one(
        "SELECT t.id FROM txn t JOIN workspace w ON w.id = t.workspace_id WHERE w.locator = ? AND t.status = 'open' ORDER BY t.id DESC LIMIT 1",
        [locator],
    )?)
}

/// What the agent did there: "read", "read and wrote"; "accessed" with a command.
fn verb_phrase(entries: &[Entry]) -> String {
    let all: Vec<&str> = VERBS.iter().copied().filter(|v| entries.iter().any(|e| e.verbs.iter().any(|x| x == v))).collect();
    if all.is_empty() || all.contains(&"ran commands") {
        return "accessed".into();
    }
    all.join(" and ")
}

/// The agent-facing sentence for more than one file: the workspace, how many files, the first few.
fn many_message(entries: &[Entry], workspace: &str) -> String {
    let wt = basename(workspace);
    let paths: Vec<&str> = entries.iter().filter_map(|e| e.path.as_deref()).collect();
    let n = paths.len();
    let what = match (n, entries.iter().any(|e| e.path.is_none())) {
        (1, false) => "1 file".to_string(),
        (n, false) => format!("{n} files"),
        (1, true) => "1 file and the workspace as a whole".to_string(),
        (n, true) => format!("{n} files and the workspace as a whole"),
    };
    let say = |list: &str| {
        format!(
            "Isolation broken: you {} {what} in workspace {wt} (another agent's uncommitted work){list}, so your transaction is no longer isolated from theirs. To get back: use the copies in your own workspace, and read those files there again.",
            verb_phrase(entries)
        )
    };
    let m = say(&format!(": {}", name_list(&paths)));
    if utf16_len(&m) <= MAX_MESSAGE {
        return m;
    }
    let m = say("");
    if utf16_len(&m) <= MAX_MESSAGE {
        m
    } else {
        format!("{}…", slice_to(&m, MAX_MESSAGE - 1))
    }
}

/// The finding a group of entries stands for (the notification's detail), and its sentence.
fn summary(report: &TxnReport, first: &Finding, entries: &[Entry], workspace: &str, recipient: &str) -> (Finding, String) {
    let severity = entries.iter().map(|e| e.severity).max().unwrap_or(Severity::Medium);
    let mut call_ids: Vec<i64> = entries.iter().flat_map(|e| e.call_ids.iter().copied()).collect();
    call_ids.sort();
    call_ids.dedup();
    let one = entries.len() == 1;
    let message = if one && first.path == entries[0].path && verbs_of(&first.message) == entries[0].verbs {
        first.message.clone()
    } else if one {
        let e = &entries[0];
        format!(
            "{} {} workspace {} (another agent's uncommitted snapshot)",
            if e.verbs.is_empty() { "accessed".to_string() } else { e.verbs.join(" and ") },
            match &e.path {
                Some(p) => format!("{p} from"),
                None => "in".into(),
            },
            basename(workspace)
        )
    } else {
        let n = entries.iter().filter(|e| e.path.is_some()).count();
        format!("{} {n} file{} in workspace {} (another agent's uncommitted snapshot)", verb_phrase(entries), if n == 1 { "" } else { "s" }, basename(workspace))
    };
    let mut f = Finding::new("isolation_violation", severity, report.txn.id, &message);
    f.violation = Some("cross_workspace".into());
    f.precision = "file".into();
    f.path = if one { entries[0].path.clone() } else { None };
    f.other = Some(Other { workspace: Some(workspace.to_string()), ..Default::default() });
    f.call_ids = call_ids;
    f.level = first.level.clone();
    let text = if one { finding_message(&f, &report.target, Some(recipient)) } else { many_message(entries, workspace) };
    (f, text)
}

fn detail(f: &Finding, entries: &[Entry], other_txn: Option<i64>, now: i64) -> String {
    let mut d = f.to_json();
    d.as_object_mut().unwrap().insert(
        "workspaceAccess".into(),
        json!({
            "files": entries.iter().map(entry_json).collect::<Vec<_>>(),
            "fileCount": entries.iter().filter(|e| e.path.is_some()).count(),
            "lastAt": now,
            "otherTxnId": other_txn,
        }),
    );
    mascc_stig_core::json::stringify(&d)
}

/// Queue (or update) the warning to `recipient` about the report's accesses to `workspace` (`findings`: the report's
/// cross-workspace findings about it that `recipient`'s calls made). The rows for one (recipient work, workspace, its
/// open work, recipient) are a chain: `<key>`, then `<key>#1`, `<key>#2` …; only the last can be undelivered.
pub(super) fn enqueue(db: &Db, report: &TxnReport, recipient: &str, workspace: &str, findings: &[&Finding], now: i64) -> Result<Outcome> {
    let other_txn = open_work_in(db, workspace)?;
    let key = format!(
        "check:isolation_violation:cross_workspace:{}:{workspace}:{}:{recipient}",
        report.txn.id,
        other_txn.map_or_else(|| "-".to_string(), |t| format!("txn{t}"))
    );
    let rows: Vec<(i64, Option<i64>, Option<String>)> = {
        let mut st =
            db.conn().prepare_cached("SELECT id, delivered_at, detail_json FROM notification WHERE dedupe_key = ?1 OR substr(dedupe_key, 1, length(?1) + 1) = ?1 || '#' ORDER BY id")?;
        let v = st.query_map([&key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?;
        v
    };
    let mut fresh: Vec<Entry> = vec![];
    for f in findings {
        merge(&mut fresh, &entry_of(f));
    }
    // Accesses made before the other workspace's work began were of an earlier work there (told under its key).
    if let Some(t) = other_txn {
        let began: Option<i64> = db.one("SELECT began_rev FROM txn WHERE id = ?", [t])?.flatten();
        if let Some(began) = began {
            let mut st = db.conn().prepare_cached("SELECT COALESCE(rev_pre, rev_post) FROM call WHERE id = ?")?;
            for e in &mut fresh {
                let mut kept = vec![];
                for c in &e.call_ids {
                    let rev: Option<i64> = st.query_map([c], |r| r.get::<_, Option<i64>>(0))?.next().transpose()?.flatten();
                    if rev.is_none_or(|r| r >= began) {
                        kept.push(*c);
                    }
                }
                e.call_ids = kept;
            }
            fresh.retain(|e| !e.call_ids.is_empty());
        }
    }
    if fresh.is_empty() {
        return Ok(Outcome::Same);
    }
    // What the delivered rows told; the last row, while undelivered, is still to be told and grows.
    let mut told: Vec<Entry> = vec![];
    let mut open: Option<(i64, Vec<Entry>)> = None;
    for (i, (id, delivered, d)) in rows.iter().enumerate() {
        let es = entries_of(d.as_deref());
        if delivered.is_none() && i + 1 == rows.len() {
            open = Some((*id, es));
        } else {
            told.extend(es);
        }
    }
    let new: Vec<Entry> = fresh.into_iter().filter(|e| !covered(e, &told)).collect();
    if let Some((id, mut entries)) = open {
        let mut changed = false;
        for e in &new {
            changed |= merge(&mut entries, e);
        }
        if !changed {
            return Ok(Outcome::Same);
        }
        let (f, text) = summary(report, findings[0], &entries, workspace, recipient);
        db.conn().execute(
            "UPDATE notification SET severity = ?, path = ?, message = ?, detail_json = ? WHERE id = ?",
            params![f.severity.as_str(), f.path, text, detail(&f, &entries, other_txn, now), id],
        )?;
        return Ok(Outcome::Updated);
    }
    if new.is_empty() {
        return Ok(Outcome::Same);
    }
    let (f, text) = summary(report, findings[0], &new, workspace, recipient);
    let inserted = db.enqueue_notification(&NewNotification {
        recipient_session: recipient.to_string(),
        recipient_txn: Some(report.txn.id),
        source_session: None,
        source_txn: None,
        source_call: None,
        kind: f.kind.clone(),
        severity: f.severity.as_str().into(),
        path: f.path.clone(),
        message: text,
        detail_json: Some(detail(&f, &new, other_txn, now)),
        dedupe_key: if rows.is_empty() { key } else { format!("{key}#{}", rows.len()) },
        coalesce_key: None,
        created_at: now,
    })?;
    Ok(if inserted { Outcome::Queued } else { Outcome::Same })
}

/// Group a report's cross-workspace findings by (recipient, other workspace), in the order they come.
pub(super) struct Groups<'a> {
    order: Vec<(String, String)>,
    by: HashMap<(String, String), Vec<&'a Finding>>,
}

impl<'a> Groups<'a> {
    pub(super) fn new() -> Groups<'a> {
        Groups { order: vec![], by: HashMap::new() }
    }

    pub(super) fn add(&mut self, recipient: &str, f: &'a Finding) {
        let ws = f.other.as_ref().and_then(|o| o.workspace.clone()).unwrap_or_default();
        let k = (recipient.to_string(), ws);
        self.by
            .entry(k.clone())
            .or_insert_with(|| {
                self.order.push(k);
                vec![]
            })
            .push(f);
    }

    pub(super) fn into_iter(mut self) -> impl Iterator<Item = (String, String, Vec<&'a Finding>)> {
        self.order.into_iter().map(move |k| {
            let v = self.by.remove(&k).unwrap_or_default();
            (k.0, k.1, v)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(path: &str, sev: Severity, verbs: &[&str], calls: &[i64]) -> Entry {
        Entry { path: Some(path.into()), severity: sev, verbs: verbs.iter().map(|s| s.to_string()).collect(), call_ids: calls.to_vec() }
    }

    #[test]
    fn verbs_from_the_findings_message() {
        assert_eq!(verbs_of("read and wrote README.md from workspace wt-b (…)"), ["read", "wrote"]);
        assert_eq!(verbs_of("searched and ran commands in workspace wt-b"), ["searched", "ran commands"]);
        assert_eq!(verbs_of("read readme.md from workspace x"), ["read"]);
        assert!(verbs_of("Something else").is_empty());
    }

    #[test]
    fn merging_a_file_again_adds_only_what_is_new() {
        let mut v = vec![e("a.py", Severity::Medium, &["read"], &[1])];
        assert!(!merge(&mut v, &e("a.py", Severity::Medium, &["read"], &[1])));
        assert!(merge(&mut v, &e("a.py", Severity::High, &["wrote"], &[3])));
        assert_eq!(v, [e("a.py", Severity::High, &["read", "wrote"], &[1, 3])]);
        assert!(merge(&mut v, &e("b.py", Severity::Medium, &["read"], &[2])));
        assert_eq!(v.len(), 2);
        assert!(covered(&e("a.py", Severity::Medium, &["read"], &[9]), &v), "a re-read of a told file tells nothing new");
        assert!(!covered(&e("b.py", Severity::High, &["wrote"], &[9]), &v), "a write after a told read does");
        assert!(!covered(&e("c.py", Severity::Medium, &["read"], &[9]), &v));
    }

    #[test]
    fn the_sentence_names_the_workspace_and_counts_the_files() {
        let v: Vec<Entry> = (0..19).map(|i| e(&format!("src/f{i}.rs"), Severity::Medium, &["read"], &[i])).collect();
        let m = many_message(&v, "/w/st-trace2");
        assert!(m.starts_with("Isolation broken: you read 19 files in workspace st-trace2 (another agent's uncommitted work): src/f0.rs, src/f1.rs, src/f2.rs (+16 more), so"), "{m}");
        assert!(utf16_len(&m) <= MAX_MESSAGE, "{m}");
        let long: Vec<Entry> = (0..3).map(|i| e(&format!("{}{i}.rs", "deep/".repeat(30)), Severity::Medium, &["read"], &[i])).collect();
        let m = many_message(&long, "/w/b");
        assert!(m.starts_with("Isolation broken: you read 3 files in workspace b (another agent's uncommitted work), so"), "{m}");
        let mixed = vec![e("a", Severity::Medium, &["read"], &[1]), e("b", Severity::High, &["read", "wrote"], &[2])];
        assert!(many_message(&mixed, "/w/b").starts_with("Isolation broken: you read and wrote 2 files"));
    }
}
