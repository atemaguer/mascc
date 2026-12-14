//! Isolation-breach and coverage analyses for `mascc check`.
//! Pure functions over the store: no git, no filesystem.

use crate::{Db, Result};
use mascc_stig_core::types::{Coverage, Finding, Other, Severity, TxnRow};
use mascc_stig_store::rusqlite::params;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// What the policy and the main checkout allow outside a work's workspace, by (checkout root, path in it).
pub struct Allowances<'a> {
    /// A read (or search) the policy allows (`workspaces.allow_reads`).
    pub read: &'a dyn Fn(&str, &str) -> bool,
    /// A write the policy allows (`workspaces.allow_writes`).
    pub write: &'a dyn Fn(&str, &str) -> bool,
    /// The paths among these (relative to the checkout `root`) that git ignores there: nobody's uncommitted work. A
    /// read or search of them is no violation; a write there is a warning, never blocking.
    pub ignored: &'a dyn Fn(&str, &[String]) -> HashSet<String>,
}

impl Allowances<'_> {
    /// Nothing allowed (every access outside the workspace is a finding).
    pub fn none() -> Allowances<'static> {
        Allowances { read: &|_, _| false, write: &|_, _| false, ignored: &|_, _| HashSet::new() }
    }
}

/// Findings for accesses and sessions that break the one-workspace-per-agent snapshot model, with what `allow` allows.
pub fn breach_findings(db: &Db, txn: &TxnRow, allow: &Allowances) -> Result<Vec<Finding>> {
    let mut out = cross_workspace_findings(db, txn, allow)?;
    out.extend(shared_workspace_findings(db, txn)?);
    Ok(out)
}

fn basename(p: &str) -> String {
    Path::new(p).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

struct Group {
    path: Option<String>,
    other: String,
    modes: Vec<String>,
    call_ids: Vec<i64>,
    /// Some write here was to a path the main checkout ignores (and every write was).
    ignored_writes: bool,
}

fn cross_workspace_findings(db: &Db, txn: &TxnRow, allow: &Allowances) -> Result<Vec<Finding>> {
    let mut stmt = db.conn().prepare(
        "SELECT a.call_id, a.mode, w.locator, r.path, r.predicate
       FROM access a JOIN call c ON c.id = a.call_id LEFT JOIN resource r ON r.id = a.resource_id JOIN workspace w ON w.id = a.workspace_id
       WHERE c.txn_id = ? AND a.workspace_id != ?
       ORDER BY a.id",
    )?;
    let rows: Vec<(i64, String, String, Option<String>, Option<String>)> = stmt
        .query_map(params![txn.id, txn.workspace.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<std::result::Result<_, _>>()?;
    // What git ignores in each workspace, asked once per workspace for the paths accessed there.
    let mut asked: HashMap<String, Vec<String>> = HashMap::new();
    for (_, mode, wt, path, predicate) in &rows {
        let p = path.as_deref().filter(|p| !p.is_empty());
        if let Some(rel) = scope(mode, p, predicate.as_deref(), wt) {
            let v = asked.entry(wt.clone()).or_default();
            if !v.contains(&rel) {
                v.push(rel);
            }
        }
    }
    let ignored_in: HashMap<String, HashSet<String>> = asked
        .into_iter()
        .map(|(wt, rels)| {
            let ig = (allow.ignored)(&wt, &rels);
            (wt, ig)
        })
        .collect();
    let is_ignored = |mode: &str, p: Option<&str>, predicate: Option<&str>, wt: &str| {
        scope(mode, p, predicate, wt).is_some_and(|rel| ignored_in.get(wt).is_some_and(|s| s.contains(&rel)))
    };
    let mut order: Vec<(Option<String>, String)> = vec![];
    let mut groups: HashMap<(Option<String>, String), Group> = HashMap::new();
    for (call_id, mode, wt, path, predicate) in rows {
        let p = path.filter(|p| !p.is_empty()); // predicates have path ''
        if allowed_read(&mode, p.as_deref(), predicate.as_deref(), &wt, allow.read) {
            continue;
        }
        if mode == "write" && p.as_deref().is_some_and(|p| (allow.write)(&wt, &rel_to(&wt, p))) {
            continue;
        }
        let ignored = is_ignored(&mode, p.as_deref(), predicate.as_deref(), &wt);
        // A read or search of what git ignores there (build output) reads nobody's uncommitted work.
        if ignored && (mode == "read" || mode == "predicate") {
            continue;
        }
        let ignored_write = mode == "write" && ignored;
        let key = (p.clone(), wt.clone());
        let g = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            Group { path: p, other: wt, modes: vec![], call_ids: vec![], ignored_writes: true }
        });
        if mode == "write" && !ignored_write {
            g.ignored_writes = false;
        }
        if !g.modes.contains(&mode) {
            g.modes.push(mode);
        }
        if !g.call_ids.contains(&call_id) {
            g.call_ids.push(call_id);
        }
    }
    Ok(order
        .into_iter()
        .filter_map(|k| groups.remove(&k))
        .map(|mut g| {
            g.call_ids.sort();
            let has = |m: &str| g.modes.iter().any(|x| x == m);
            // A write the main checkout ignores (notes, scratch) is a warning: nothing of it can land or be landed on.
            let only_ignored = has("write") && g.ignored_writes && !g.modes.iter().any(|m| m != "write");
            let severity = if has("write") && !g.ignored_writes {
                Severity::High
            } else if only_ignored {
                Severity::Low
            } else {
                Severity::Medium
            };
            let mut f = Finding::new(
                "isolation_violation",
                severity,
                txn.id,
                &format!(
                    "{} {} workspace {} (another agent's uncommitted snapshot){}",
                    verbs(&g.modes),
                    match &g.path {
                        Some(p) => format!("{p} from"),
                        None => "in".into(),
                    },
                    basename(&g.other),
                    if has("write") && g.ignored_writes { "; git ignores it there, so this warns and never blocks (workspaces.allow_writes allows it)" } else { "" }
                ),
            );
            f.violation = Some("cross_workspace".into());
            f.path = g.path.clone();
            f.precision = "file".into();
            f.other = Some(Other { workspace: Some(g.other.clone()), ..Default::default() });
            f.call_ids = g.call_ids.clone();
            f
        })
        .collect())
}

/// `p` relative to the checkout `root` (as it is, when outside it).
fn rel_to(root: &str, p: &str) -> String {
    let r = root.trim_end_matches('/');
    p.strip_prefix(r).and_then(|x| x.strip_prefix('/')).unwrap_or(p).trim_start_matches("./").to_string()
}

/// The path (relative to the checkout `root`) whose ignore rules decide an access: a read's or write's file, a
/// search's scope (a file or a directory). None for the whole checkout or a command.
fn scope(mode: &str, path: Option<&str>, predicate: Option<&str>, root: &str) -> Option<String> {
    let s = match mode {
        "read" | "write" => path.map(str::to_string),
        "predicate" => predicate
            .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
            .and_then(|v| v.get("path").and_then(serde_json::Value::as_str).map(str::to_string))
            .or_else(|| path.map(str::to_string)),
        _ => None,
    }?;
    let rel = rel_to(root, &s);
    (!rel.is_empty() && rel != "." && !rel.starts_with('/') && !rel.starts_with("../")).then_some(rel)
}

/// A read of an allowed file, or a search whose scope (a file, or a directory under an allowed glob) is allowed.
fn allowed_read(mode: &str, path: Option<&str>, predicate: Option<&str>, root: &str, read_allowed: &dyn Fn(&str, &str) -> bool) -> bool {
    let rel = |p: &str| rel_to(root, p);
    match mode {
        "read" => path.is_some_and(|p| read_allowed(root, &rel(p))),
        "predicate" => {
            let scope = predicate
                .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
                .and_then(|v| v.get("path").and_then(serde_json::Value::as_str).map(str::to_string));
            match scope.or_else(|| path.map(str::to_string)) {
                Some(s) if !s.is_empty() && s != "." => {
                    let s = rel(&s);
                    read_allowed(root, &s) || read_allowed(root, &format!("{}/", s.trim_end_matches('/')))
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn verbs(modes: &[String]) -> String {
    let has = |m: &str| modes.iter().any(|x| x == m);
    let mut out = vec![];
    if has("read") {
        out.push("read");
    }
    if has("predicate") {
        out.push("searched");
    }
    if has("write") {
        out.push("wrote");
    }
    if has("exec") {
        out.push("ran commands");
    }
    out.join(" and ")
}

struct Activity {
    id: String,
    label: Option<String>,
    start: i64,
    end: i64,
    calls: Vec<(i64, i64)>,
}

/// Top-level session that owns `id`: subagents (`<sid>/<agent>` or parent_id set) fold into their parent.
fn top_level(id: &str, parent_id: Option<&str>) -> String {
    if let Some(p) = parent_id.filter(|p| !p.is_empty()) {
        return p.to_string();
    }
    match id.find('/') {
        Some(slash) if slash > 0 => id[..slash].to_string(),
        _ => id.to_string(),
    }
}

fn shared_workspace_findings(db: &Db, txn: &TxnRow) -> Result<Vec<Finding>> {
    let mut stmt = db.conn().prepare(
        "SELECT c.id, c.session_id, s.parent_id, s.label, p.label AS parent_label, COALESCE(c.rev_pre, c.rev_post) AS ts
       FROM call c LEFT JOIN session s ON s.id = c.session_id
       LEFT JOIN session p ON p.id = COALESCE(s.parent_id, CASE WHEN instr(c.session_id, '/') > 1
                                       THEN substr(c.session_id, 1, instr(c.session_id, '/') - 1) END)
       WHERE c.txn_id = ? AND c.session_id IS NOT NULL AND COALESCE(c.rev_pre, c.rev_post) IS NOT NULL
       ORDER BY ts, c.id",
    )?;
    let rows: Vec<(i64, String, Option<String>, Option<String>, Option<String>, i64)> = stmt
        .query_map(params![txn.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut order: Vec<String> = vec![];
    let mut acts: HashMap<String, Activity> = HashMap::new();
    for (id, session_id, parent_id, label, parent_label, ts) in rows {
        let top = top_level(&session_id, parent_id.as_deref());
        let is_top = top == session_id;
        let a = acts.entry(top.clone()).or_insert_with(|| {
            order.push(top.clone());
            Activity { id: top.clone(), label: None, start: ts, end: ts, calls: vec![] }
        });
        if a.label.is_none() {
            a.label = if is_top { label } else { parent_label };
        }
        a.start = a.start.min(ts);
        a.end = a.end.max(ts);
        a.calls.push((id, ts));
    }
    let mut list: Vec<Activity> = order.into_iter().filter_map(|k| acts.remove(&k)).collect();
    list.sort_by(|x, y| x.start.cmp(&y.start).then_with(|| if x.id.encode_utf16().lt(y.id.encode_utf16()) { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater }));
    let mut out = vec![];
    for i in 0..list.len() {
        for j in i + 1..list.len() {
            let (a, b) = (&list[i], &list[j]);
            // Two chats of one owner (as their harness named it) are one party: one person's work.
            if mascc_stig_store::shared::same_owner(db, &a.id, &b.id)? {
                continue;
            }
            let lo = a.start.max(b.start);
            let hi = a.end.min(b.end);
            if lo > hi {
                continue;
            }
            let mut call_ids: Vec<i64> = a.calls.iter().chain(b.calls.iter()).filter(|(_, ts)| *ts >= lo && *ts <= hi).map(|(id, _)| *id).collect();
            call_ids.sort();
            let mut f = Finding::new(
                "isolation_violation",
                Severity::Medium,
                txn.id,
                &format!(
                    "sessions {} and {} worked concurrently in workspace {}: they share one snapshot, so isolation degrades to read-uncommitted",
                    describe(a),
                    describe(b),
                    txn.workspace.short_name()
                ),
            );
            f.violation = Some("shared_workspace".into());
            f.other = Some(Other { session_id: Some(b.id.clone()), ..Default::default() });
            f.call_ids = call_ids;
            out.push(f);
        }
    }
    Ok(out)
}

fn describe(a: &Activity) -> String {
    let short: String = a.id.chars().take(8).collect();
    match &a.label {
        Some(l) if !l.is_empty() => format!("{short} ({l})"),
        _ => short,
    }
}

/// What mascc observed of the transaction; the caller fills `unobserved_writes` (and the predicate counts).
pub fn coverage_stats(db: &Db, txn: &TxnRow) -> Result<Coverage> {
    let (calls, failed, exec): (i64, i64, i64) = db.conn().query_row(
        "SELECT COUNT(*) AS calls,
              COALESCE(SUM(status IN ('failed', 'denied')), 0) AS failed,
              COALESCE(SUM(tool_name = 'Bash'), 0) AS exec
       FROM call WHERE txn_id = ?",
        [txn.id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let (reads, predicates, writes, understood): (i64, i64, i64, i64) = db.conn().query_row(
        "SELECT COALESCE(SUM(a.mode = 'read'), 0) AS reads,
              COALESCE(SUM(a.mode = 'predicate'), 0) AS predicates,
              COALESCE(SUM(a.mode = 'write'), 0) AS writes,
              COALESCE(SUM(a.mode = 'exec' AND json_extract(a.detail_json, '$.opaque') = 0), 0) AS understoodExec
       FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ?",
        [txn.id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(Coverage {
        calls,
        failed_calls: failed,
        reads,
        predicates,
        writes,
        // Bash calls whose reads mascc couldn't fully determine.
        exec_calls: (exec - understood).max(0),
        unobserved_writes: vec![],
        predicates_evaluated: None,
        predicates_unevaluable: None,
    })
}

/// Low-confidence marker: Bash calls hide their reads from stale-read validation.
pub fn opaque_finding(txn: &TxnRow, cov: &Coverage) -> Option<Finding> {
    if cov.exec_calls <= 0 {
        return None;
    }
    let n = cov.exec_calls;
    Some(Finding::new(
        "opaque",
        Severity::Info,
        txn.id,
        &format!(
            "{n} Bash call{} mascc couldn't fully analyze: their reads are unobservable, so stale-read checks may miss dependencies",
            if n == 1 { "" } else { "s" }
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_folds_subagents() {
        assert_eq!(top_level("abc/agent", None), "abc");
        assert_eq!(top_level("abc", Some("p")), "p");
        assert_eq!(top_level("/x", None), "/x");
    }

    #[test]
    fn verbs_in_order() {
        assert_eq!(verbs(&["write".into(), "read".into()]), "read and wrote");
        assert_eq!(verbs(&["exec".into(), "predicate".into()]), "searched and ran commands");
    }
}
