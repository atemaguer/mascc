//! mascc log: tool calls across all workspaces, newest first, with the boundaries of work between
//! them; `--follow` polls for new calls.

use super::out;
use crate::args::{flag, parse_cli, string, with_short, Cli};
use crate::context::{cwd, locate, require_enabled, RepoContext};
use crate::format::*;
use mascc_stig_core::json::{pretty, stringify};
use mascc_stig_store::{ACCESS_AT, CALL_AT};
use mascc_stig_store::rusqlite::types::Value as Sql;
use mascc_stig_store::rusqlite::{params_from_iter, Row};
use mascc_stig_store::SqliteStore;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

const USAGE: &str = include_str!("../../help/log.txt");
/// Pending calls are printed by --follow once they complete, or once they are this old.
const FOLLOW_PENDING_MS: i64 = 30_000;
const FOLLOW_POLL_MS: u64 = 1000;

#[derive(Default)]
struct Filters {
    since: Option<i64>,
    until: Option<i64>,
    agent: Option<String>,
    paths: Vec<String>,
    workspace: Option<String>,
    session: Option<String>,
    tool: Option<String>,
    path: Option<String>,
}

#[derive(Clone)]
struct Call {
    id: i64,
    call_key: String,
    tool_use_id: Option<String>,
    session_id: Option<String>,
    txn_id: Option<i64>,
    tool_name: Option<String>,
    status: String,
    workspace_root: Option<String>,
    branch: Option<String>,
    head_commit: Option<String>,
    cwd: Option<String>,
    ts_pre: Option<i64>,
    ts_post: Option<i64>,
    duration_ms: Option<i64>,
    input_json: Option<String>,
    error: Option<String>,
    ts: Option<i64>,
}

const CALL_COLS: &str = "id, call_key, tool_use_id, session_id, txn_id, tool_name, status, workspace_root, branch, head_commit, cwd,
  ts_pre, ts_post, duration_ms, input_json, error, COALESCE(ts_pre, ts_post) AS ts";

fn call_of(r: &Row) -> mascc_stig_store::rusqlite::Result<Call> {
    Ok(Call {
        id: r.get(0)?,
        call_key: r.get(1)?,
        tool_use_id: r.get(2)?,
        session_id: r.get(3)?,
        txn_id: r.get(4)?,
        tool_name: r.get(5)?,
        status: r.get(6)?,
        workspace_root: r.get(7)?,
        branch: r.get(8)?,
        head_commit: r.get(9)?,
        cwd: r.get(10)?,
        ts_pre: r.get(11)?,
        ts_post: r.get(12)?,
        duration_ms: r.get(13)?,
        input_json: r.get(14)?,
        error: r.get(15)?,
        ts: r.get(16)?,
    })
}

/// An access joined with its resource (resource fields None for exec accesses).
#[derive(Clone)]
pub struct AccessView {
    id: i64,
    call_id: i64,
    resource_id: Option<i64>,
    mode: String,
    workspace_root: Option<String>,
    line_start: Option<i64>,
    line_end: Option<i64>,
    old_start: Option<i64>,
    old_end: Option<i64>,
    version_before: Option<String>,
    version_after: Option<String>,
    detail_json: Option<String>,
    kind: Option<String>,
    scope: Option<String>,
    path: Option<String>,
    symbol: Option<String>,
    facet: Option<String>,
    predicate: Option<String>,
}

fn strs(v: &[String]) -> Vec<Sql> {
    v.iter().map(|s| Sql::Text(s.clone())).collect()
}

fn in_list(n: usize) -> String {
    if n == 0 {
        "NULL".into()
    } else {
        vec!["?"; n].join(",")
    }
}

fn where_for(db: &SqliteStore, f: &Filters) -> crate::Result<(String, Vec<Sql>)> {
    let mut conds: Vec<String> = vec![];
    let mut params: Vec<Sql> = vec![];
    if let Some(s) = f.since {
        conds.push("COALESCE(ts_pre, ts_post) >= ?".into());
        params.push(Sql::Integer(s));
    }
    if let Some(u) = f.until {
        conds.push("COALESCE(ts_pre, ts_post) <= ?".into());
        params.push(Sql::Integer(u));
    }
    if let Some(a) = &f.agent {
        let ids = agent_sessions(db, a)?;
        conds.push(format!("session_id IN ({})", in_list(ids.len())));
        params.extend(strs(&ids));
    }
    if !f.paths.is_empty() {
        let one = "(r.path = ? OR substr(r.path, 1, length(?) + 1) = ? || '/')";
        let via_input = "substr(COALESCE(json_extract(input_json, '$.file_path'), json_extract(input_json, '$.notebook_path'), ''), 1, length(workspace_root) + 1) = workspace_root || '/'
                 AND (substr(COALESCE(json_extract(input_json, '$.file_path'), json_extract(input_json, '$.notebook_path')), length(workspace_root) + 2) = ?
                   OR substr(COALESCE(json_extract(input_json, '$.file_path'), json_extract(input_json, '$.notebook_path')), length(workspace_root) + 2, length(?) + 1) = ? || '/')";
        conds.push(format!(
            "(EXISTS (SELECT 1 FROM access a JOIN resource r ON r.id = a.resource_id
                         WHERE a.call_id = call.id AND r.kind <> 'predicate' AND ({}))
             OR (NOT EXISTS (SELECT 1 FROM access a WHERE a.call_id = call.id) AND json_valid(input_json) AND workspace_root IS NOT NULL
                 AND ({})))",
            f.paths.iter().map(|_| one).collect::<Vec<_>>().join(" OR "),
            f.paths.iter().map(|_| format!("({via_input})")).collect::<Vec<_>>().join(" OR ")
        ));
        for _ in 0..2 {
            for p in &f.paths {
                params.extend(strs(&[p.clone(), p.clone(), p.clone()]));
            }
        }
    }
    if let Some(t) = &f.tool {
        conds.push("tool_name = ?".into());
        params.push(Sql::Text(t.clone()));
    }
    if let Some(w) = &f.workspace {
        let mut roots: Vec<String> = vec![];
        let mut st = db.conn().prepare(&format!("SELECT DISTINCT workspace_root, branch FROM {CALL_AT} call"))?;
        for r in st.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)))? {
            let (root, branch) = r?;
            if workspace_matches(root.as_deref(), branch.as_deref(), w) {
                if let Some(root) = root {
                    if !roots.contains(&root) {
                        roots.push(root);
                    }
                }
            }
        }
        conds.push(format!("(workspace_root IN ({}) OR branch = ?)", in_list(roots.len())));
        params.extend(strs(&roots));
        params.push(Sql::Text(w.clone()));
    }
    if let Some(s) = &f.session {
        let mut st = db.conn().prepare("SELECT DISTINCT session_id FROM call WHERE session_id IS NOT NULL")?;
        let ids: Vec<String> = st.query_map([], |r| r.get::<_, String>(0))?.filter_map(|r| r.ok()).filter(|id| session_matches(Some(id), s)).collect();
        conds.push(format!("session_id IN ({})", in_list(ids.len())));
        params.extend(strs(&ids));
    }
    if let Some(p) = &f.path {
        conds.push(
            "(EXISTS (SELECT 1 FROM access a JOIN resource r ON r.id = a.resource_id
                         WHERE a.call_id = call.id AND r.kind <> 'predicate' AND instr(r.path, ?) > 0)
             OR (NOT EXISTS (SELECT 1 FROM access a WHERE a.call_id = call.id) AND json_valid(input_json)
                 AND instr(COALESCE(json_extract(input_json, '$.file_path'), json_extract(input_json, '$.notebook_path'), ''), ?) > 0))"
                .into(),
        );
        params.extend(strs(&[p.clone(), p.clone()]));
    }
    Ok((if conds.is_empty() { String::new() } else { format!("WHERE {}", conds.join(" AND ")) }, params))
}

/// Sessions of an agent: by label, kind or subagent type (case-insensitive), and their subagents.
fn agent_sessions(db: &SqliteStore, name: &str) -> crate::Result<Vec<String>> {
    let n = name.to_lowercase();
    let mut st = db.conn().prepare("SELECT id, parent_id, label, agent_kind, agent_type FROM session")?;
    let rows: Vec<(String, Option<String>, [Option<String>; 3])> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, [r.get(2)?, r.get(3)?, r.get(4)?])))?.collect::<Result<_, _>>()?;
    let top: HashSet<String> = rows.iter().filter(|r| r.2.iter().any(|x| x.as_ref().is_some_and(|x| x.to_lowercase() == n))).map(|r| r.0.clone()).collect();
    Ok(rows.iter().filter(|r| top.contains(&r.0) || r.1.as_ref().is_some_and(|p| top.contains(p))).map(|r| r.0.clone()).collect())
}

fn query_calls(db: &SqliteStore, f: &Filters, limit: i64) -> crate::Result<Vec<Call>> {
    let (w, mut params) = where_for(db, f)?;
    params.push(Sql::Integer(limit));
    let mut st = db.conn().prepare(&format!("SELECT {CALL_COLS} FROM {CALL_AT} call {w} ORDER BY COALESCE(ts_pre, ts_post) DESC, id DESC LIMIT ?"))?;
    let mut rows = st.query_map(params_from_iter(params), call_of)?.collect::<Result<Vec<_>, _>>()?;
    rows.reverse();
    Ok(rows)
}

/// A `boundary` txn event, shown between the calls.
struct Mark {
    id: i64,
    ts: i64,
    workspace_root: String,
    branch: Option<String>,
    session: Option<String>,
    text: String,
}

fn query_marks(db: &SqliteStore, f: &Filters, since: i64, after_id: i64) -> crate::Result<Vec<Mark>> {
    if f.tool.is_some() || f.path.is_some() || !f.paths.is_empty() {
        return Ok(vec![]);
    }
    let agent_ids: Option<HashSet<String>> = match &f.agent {
        Some(a) => Some(agent_sessions(db, a)?.into_iter().collect()),
        None => None,
    };
    let mut st = db.conn().prepare(
        "SELECT e.id, e.ts, e.detail_json, t.locator, t.branch FROM txn_event e JOIN txn_workspace t ON t.id = e.txn_id
          WHERE e.kind = 'boundary' AND e.id > ? AND e.ts >= ? ORDER BY e.id",
    )?;
    let rows: Vec<(i64, i64, Option<String>, String, Option<String>)> =
        st.query_map([after_id, since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_, _>>()?;
    Ok(rows
        .into_iter()
        .map(|(id, ts, d, workspace_root, branch)| {
            let session = d.as_deref().and_then(|d| serde_json::from_str::<Value>(d).ok()).and_then(|v| v.get("session").and_then(|s| s.as_str()).map(String::from));
            Mark { id, ts, workspace_root, branch, session, text: describe_boundary(d.as_deref()) }
        })
        .filter(|m| {
            f.workspace.as_ref().is_none_or(|w| workspace_matches(Some(&m.workspace_root), m.branch.as_deref(), w))
                && f.session.as_ref().is_none_or(|s| session_matches(m.session.as_deref(), s))
                && f.until.is_none_or(|u| m.ts <= u)
                && agent_ids.as_ref().is_none_or(|ids| m.session.as_ref().is_some_and(|s| ids.contains(s)))
        })
        .collect())
}

/// A `boundary` event's detail in words (src/auto.ts describeBoundary).
pub fn describe_boundary(detail: Option<&str>) -> String {
    let d: Value = detail.and_then(|d| serde_json::from_str(d).ok()).unwrap_or(json!({}));
    let s = |k: &str| d.get(k).and_then(|v| v.as_str()).filter(|v| !v.is_empty());
    if let Some(c) = s("committed") {
        return format!("mascc committed {}", js_slice(c, 7));
    }
    let why = |r: &str| -> Option<&'static str> {
        Some(match r {
            "commit" => "you committed",
            "green" => "the tests passed",
            "subagent" => "a subagent finished",
            "task" => "a task was completed",
            "turn" => "your turn ended",
            _ => return None,
        })
    };
    let Some(reason) = s("reason") else { return "a boundary".into() };
    let Some(w) = why(reason) else { return "a boundary".into() };
    match reason {
        "green" if s("command").is_some() => format!("`{}` passed", s("command").unwrap()),
        "subagent" if s("agent").is_some() => format!("subagent `{}` finished", s("agent").unwrap()),
        "task" if s("task").is_some() => format!("task \"{}\" was completed", s("task").unwrap()),
        "commit" if d.get("commit").is_some_and(|c| c.is_object()) => {
            let c = &d["commit"];
            let id = c.get("id").and_then(|v| v.as_str()).unwrap_or("undefined");
            let subject = c.get("subject").and_then(|v| v.as_str()).unwrap_or("");
            format!("you committed {id}{}", if subject.is_empty() { String::new() } else { format!(" \"{subject}\"") })
        }
        _ => w.into(),
    }
}

fn load_accesses(db: &SqliteStore, ids: &[i64]) -> crate::Result<HashMap<i64, Vec<AccessView>>> {
    let mut out: HashMap<i64, Vec<AccessView>> = HashMap::new();
    for chunk in ids.chunks(500) {
        let sql = format!(
            "SELECT a.id, a.call_id, a.resource_id, a.mode, a.workspace_root, a.line_start, a.line_end, a.old_start, a.old_end, a.version_before,
                    a.version_after, a.detail_json, r.kind, r.scope, r.path, r.symbol, r.facet, r.predicate
               FROM {ACCESS_AT} a LEFT JOIN resource r ON r.id = a.resource_id
              WHERE a.call_id IN ({}) ORDER BY a.id",
            in_list(chunk.len())
        );
        let mut st = db.conn().prepare(&sql)?;
        for r in st.query_map(params_from_iter(chunk), |r| {
            Ok(AccessView {
                id: r.get(0)?,
                call_id: r.get(1)?,
                resource_id: r.get(2)?,
                mode: r.get(3)?,
                workspace_root: r.get(4)?,
                line_start: r.get(5)?,
                line_end: r.get(6)?,
                old_start: r.get(7)?,
                old_end: r.get(8)?,
                version_before: r.get(9)?,
                version_after: r.get(10)?,
                detail_json: r.get(11)?,
                kind: r.get(12)?,
                scope: r.get(13)?,
                path: r.get(14)?,
                symbol: r.get(15)?,
                facet: r.get(16)?,
                predicate: r.get(17)?,
            })
        })? {
            let a = r?;
            out.entry(a.call_id).or_default().push(a);
        }
    }
    Ok(out)
}

fn access_json(a: &AccessView) -> Value {
    let resource = match a.resource_id {
        None => Value::Null,
        Some(id) => json!({
            "id": id, "kind": a.kind, "scope": a.scope, "path": a.path.clone().unwrap_or_default(), "symbol": a.symbol.clone().unwrap_or_default(),
            "facet": a.facet.clone().unwrap_or_default(), "predicate": a.predicate.clone().unwrap_or_default(),
        }),
    };
    let detail = parse_json(a.detail_json.as_deref()).unwrap_or_else(|| json!(a.detail_json));
    json!({
        "id": a.id, "call_id": a.call_id, "mode": a.mode, "resource": resource, "workspace_root": a.workspace_root,
        "line_start": a.line_start, "line_end": a.line_end, "old_start": a.old_start, "old_end": a.old_end,
        "version_before": a.version_before, "version_after": a.version_after, "detail": detail,
    })
}

fn as_object(v: Option<Value>) -> Option<Map<String, Value>> {
    match v {
        Some(Value::Object(o)) => Some(o),
        _ => None,
    }
}

fn access_path(a: &AccessView, call_wt: Option<&str>) -> String {
    let mut p = a.path.clone().unwrap_or_else(|| "?".into());
    if let Some(s) = a.symbol.as_deref().filter(|s| !s.is_empty()) {
        p.push('#');
        p.push_str(s);
    }
    if let (Some("repo"), Some(w), Some(cw)) = (a.scope.as_deref(), a.workspace_root.as_deref().filter(|w| !w.is_empty()), call_wt.filter(|c| !c.is_empty())) {
        if w != cw {
            p.push_str(&format!(" @{}", basename(w)));
        }
    }
    p
}

fn predicate_text(a: &AccessView) -> String {
    let mut text = match as_object(parse_json(a.predicate.as_deref())) {
        Some(pred) => {
            let pat = pred.get("pattern").filter(|v| !v.is_null()).or(pred.get("glob").filter(|v| !v.is_null())).or(pred.get("query"));
            let mut t = match pat.and_then(|p| p.as_str()) {
                Some(s) => s.to_string(),
                None => stringify(&Value::Object(pred.clone())),
            };
            if let Some(w) = pred.get("path").and_then(|v| v.as_str()).filter(|w| !w.is_empty()) {
                t.push_str(&format!(" in {w}"));
            }
            if let Some(g) = pred.get("glob").and_then(|v| v.as_str()) {
                if pat.and_then(|p| p.as_str()) != Some(g) {
                    t.push_str(&format!(" [{g}]"));
                }
            }
            t
        }
        None => a.predicate.clone().unwrap_or_else(|| "?".into()),
    };
    let detail = as_object(parse_json(a.detail_json.as_deref()));
    let n = detail.as_ref().and_then(|d| match d.get("matches") {
        Some(Value::Array(m)) => Some(m.len() as f64),
        _ => d.get("count").and_then(|c| c.as_f64()),
    });
    if let Some(n) = n {
        text.push_str(&format!(" ({} match{})", mascc_stig_core::json::js_number(n), if n == 1.0 { "" } else { "es" }));
    }
    text
}

/// One access in timeline form: `R src/app.py:L1-5`, `W f:L3-4→L3-6`, `P foo in src (3 matches)`, `X npm test`.
fn access_summary(a: &AccessView, call_wt: Option<&str>, cmd_max: usize) -> String {
    let letter = mode_letter(&a.mode);
    if a.mode == "exec" {
        let cmd = as_object(parse_json(a.detail_json.as_deref())).and_then(|d| d.get("command").and_then(|c| c.as_str()).map(String::from));
        return format!("{letter} {}", cmd.map(|c| truncate(&c, cmd_max)).unwrap_or_else(|| "?".into()));
    }
    if a.mode == "predicate" || a.kind.as_deref() == Some("predicate") {
        return format!("{letter} {}", predicate_text(a));
    }
    let p = access_path(a, call_wt);
    let now = fmt_range(a.line_start, a.line_end);
    if a.mode == "write" && a.old_start.is_some() {
        return format!("{letter} {p}:{}→{}", fmt_range(a.old_start, a.old_end), if now.is_empty() { "∅".into() } else { now });
    }
    if now.is_empty() {
        format!("{letter} {p}")
    } else {
        format!("{letter} {p}:{now}")
    }
}

fn target_summary(acc: &[AccessView], input_json: Option<&str>, call_wt: Option<&str>) -> String {
    if let Some(first) = acc.first() {
        return access_summary(first, call_wt, 60) + &if acc.len() > 1 { format!(" (+{})", acc.len() - 1) } else { String::new() };
    }
    let Some(input) = as_object(parse_json(input_json)) else { return String::new() };
    for k in ["file_path", "notebook_path"] {
        let Some(v) = input.get(k).and_then(|v| v.as_str()).filter(|v| !v.is_empty()) else { continue };
        let rel = match call_wt.filter(|w| !w.is_empty()) {
            Some(w) if v.starts_with(&format!("{w}/")) => &v[w.len() + 1..],
            _ => v,
        };
        let chars: Vec<char> = rel.chars().collect();
        return if chars.len() > 60 { format!("…{}", chars[chars.len() - 59..].iter().collect::<String>()) } else { rel.to_string() };
    }
    for k in ["pattern", "command", "path", "url", "description"] {
        if let Some(v) = input.get(k).and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
            return truncate(v, 60);
        }
    }
    String::new()
}

fn call_duration(c: &Call) -> Option<i64> {
    c.duration_ms.or(match (c.ts_pre, c.ts_post) {
        (Some(a), Some(b)) => Some(b - a),
        _ => None,
    })
}

fn call_json(c: &Call, acc: &[AccessView]) -> Value {
    let input = parse_json(c.input_json.as_deref()).unwrap_or_else(|| json!(c.input_json));
    json!({
        "id": c.id, "call_key": c.call_key, "tool_use_id": c.tool_use_id, "session_id": c.session_id, "txn_id": c.txn_id,
        "tool_name": c.tool_name, "status": c.status, "workspace_root": c.workspace_root, "branch": c.branch, "head_commit": c.head_commit,
        "cwd": c.cwd, "ts": c.ts, "ts_pre": c.ts_pre, "ts_post": c.ts_post, "duration_ms": call_duration(c), "input": input, "error": c.error,
        "accesses": acc.iter().map(access_json).collect::<Vec<_>>(),
    })
}

/// Renders text lines; keeps column widths and the current day across --follow batches.
struct Printer {
    c: Colors,
    show_accesses: bool,
    newest_first: bool,
    oneline: bool,
    widths: [usize; 3],
    day: String,
}

enum Entry {
    Line(String),
    Block(i64, Vec<String>),
}

impl Printer {
    fn render(&mut self, calls: &[Call], acc: &HashMap<i64, Vec<AccessView>>, marks: &[Mark]) -> String {
        if self.oneline {
            let list: Vec<Call> = if self.newest_first { calls.iter().rev().cloned().collect() } else { calls.to_vec() };
            return self.oneline(&list, acc);
        }
        if !self.newest_first {
            let lines = self.chronological(calls, acc, marks, false);
            return lines_text(lines.into_iter().map(|e| match e {
                Entry::Line(l) => l,
                Entry::Block(_, b) => b.join("\n"),
            }));
        }
        let saved = self.day.clone();
        let blocks = self.chronological(calls, acc, marks, true);
        self.day = saved;
        let mut out: Vec<String> = vec![];
        for e in blocks.into_iter().rev() {
            if let Entry::Block(ts, lines) = e {
                if fmt_day(ts) != self.day {
                    self.day = fmt_day(ts);
                    out.push(self.c.dim(&format!("── {} ──", self.day)));
                }
                out.extend(lines);
            }
        }
        lines_text(out.into_iter())
    }

    fn oneline(&self, calls: &[Call], acc: &HashMap<i64, Vec<AccessView>>) -> String {
        let id_w = calls.iter().map(|c| c.id.to_string().len()).max().unwrap_or(0);
        let wt_w = calls.iter().map(|c| js_len(&workspace_label(c.workspace_root.as_deref(), c.branch.as_deref()))).max().unwrap_or(0);
        lines_text(calls.iter().map(|call| {
            [
                self.c.yellow(&pad_start(&call.id.to_string(), id_w)),
                self.c.cyan(&pad_end(&workspace_label(call.workspace_root.as_deref(), call.branch.as_deref()), wt_w)),
                self.c.bold(call.tool_name.as_deref().unwrap_or("?")),
                status_mark(&call.status, &self.c),
                target_summary(acc.get(&call.id).map(Vec::as_slice).unwrap_or(&[]), call.input_json.as_deref(), call.workspace_root.as_deref()),
            ]
            .join(" ")
            .trim_end()
            .to_string()
        }))
    }

    /// Oldest first. `blocks`: one entry per call or mark, with its time (for the newest-first order).
    fn chronological(&mut self, calls: &[Call], acc: &HashMap<i64, Vec<AccessView>>, marks: &[Mark], blocks: bool) -> Vec<Entry> {
        let cells: Vec<[String; 3]> = calls
            .iter()
            .map(|c| [workspace_label(c.workspace_root.as_deref(), c.branch.as_deref()), short_session(c.session_id.as_deref()), c.tool_name.clone().unwrap_or_else(|| "?".into())])
            .collect();
        let mark_cells: Vec<[String; 3]> =
            marks.iter().map(|m| [workspace_label(Some(&m.workspace_root), m.branch.as_deref()), short_session(m.session.as_deref()), "boundary".into()]).collect();
        for row in cells.iter().chain(mark_cells.iter()) {
            for (i, v) in row.iter().enumerate() {
                self.widths[i] = self.widths[i].max(v.chars().count());
            }
        }
        let pad3 = |w: &[usize; 3], row: &[String; 3]| -> [String; 3] {
            [pad_cp(&row[0], w[0]), pad_cp(&row[1], w[1]), pad_cp(&row[2], w[2])]
        };
        let mut out: Vec<Entry> = vec![];
        let mut next = 0;
        let c = self.c;
        let flush = |p: &mut Printer, out: &mut Vec<Entry>, next: &mut usize, until: Option<i64>| {
            while *next < marks.len() && until.is_none_or(|u| marks[*next].ts < u) {
                let m = &marks[*next];
                p.day_line(out, Some(m.ts), blocks);
                let [wt, sess, tool] = pad3(&p.widths, &mark_cells[*next]);
                let line = [c.dim(&fmt_clock(m.ts)), c.cyan(&wt), c.magenta(&sess), c.yellow(&tool), m.text.clone()].join(" ");
                out.push(if blocks { Entry::Block(m.ts, vec![line]) } else { Entry::Line(line) });
                *next += 1;
            }
        };
        for (i, call) in calls.iter().enumerate() {
            if call.ts.is_some() {
                flush(self, &mut out, &mut next, call.ts);
            }
            self.day_line(&mut out, call.ts, blocks);
            let [wt, sess, tool] = pad3(&self.widths, &cells[i]);
            let a = acc.get(&call.id).map(Vec::as_slice).unwrap_or(&[]);
            let target = target_summary(a, call.input_json.as_deref(), call.workspace_root.as_deref());
            let dur = fmt_duration(call_duration(call).map(|d| d as f64));
            let line = [
                c.dim(&call.ts.map(fmt_clock).unwrap_or_else(|| "--:--:--.---".into())),
                c.cyan(&wt),
                c.magenta(&sess),
                c.bold(&tool),
                status_mark(&call.status, &c),
                target,
                if dur.is_empty() { String::new() } else { c.dim(&dur) },
            ]
            .join(" ")
            .trim_end()
            .to_string();
            let mut lines = vec![line];
            if call.status == "failed" {
                if let Some(e) = call.error.as_deref().filter(|e| !e.is_empty()) {
                    let first = e.split('\n').next().unwrap_or("");
                    lines.push(format!("    {}", c.red(&format!("error: {}", js_slice(first, 120)))));
                }
            }
            if self.show_accesses {
                for x in a {
                    let vers = if x.mode == "write" {
                        c.dim(&format!("  {}→{}", short_oid(x.version_before.as_deref()), short_oid(x.version_after.as_deref())))
                    } else if x.mode == "read" && x.version_before.as_deref().is_some_and(|v| !v.is_empty()) {
                        c.dim(&format!("  @{}", short_oid(x.version_before.as_deref())))
                    } else {
                        String::new()
                    };
                    lines.push(format!("    {}{vers}", access_summary(x, call.workspace_root.as_deref(), 200)));
                }
            }
            if blocks {
                out.push(Entry::Block(call.ts.unwrap_or(0), lines));
            } else {
                out.extend(lines.into_iter().map(Entry::Line));
            }
        }
        flush(self, &mut out, &mut next, None);
        out
    }

    fn day_line(&mut self, out: &mut Vec<Entry>, ts: Option<i64>, blocks: bool) {
        if blocks {
            return;
        }
        if let Some(ts) = ts {
            if fmt_day(ts) != self.day {
                self.day = fmt_day(ts);
                out.push(Entry::Line(self.c.dim(&format!("── {} ──", self.day))));
            }
        }
    }
}

/// padEnd by code points (`[...v].length` widths, padEnd in UTF-16 units: equal for the BMP).
fn pad_cp(s: &str, w: usize) -> String {
    pad_end(s, w)
}

fn lines_text(lines: impl Iterator<Item = String>) -> String {
    let v: Vec<String> = lines.collect();
    if v.is_empty() {
        String::new()
    } else {
        v.join("\n") + "\n"
    }
}

/// Set by SIGINT / SIGTERM: --follow stops (exit 0), as the TypeScript build does.
static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_signal(_: i32) {
    STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

fn stop_on_signals() {
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        signal(SIGINT, on_signal);
        signal(SIGTERM, on_signal);
    }
}

/// git-style pathspecs: each path relative to the current directory, made relative to its workspace's root.
fn pathspecs(ctx: &RepoContext, args: &[String]) -> Result<Vec<String>, UsageError> {
    let cwd = cwd();
    let root = locate(&cwd, &ctx.workspaces).map(|(r, _)| r).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    let mut specs = vec![];
    for a in args {
        let abs = mascc_stig_core::home::resolve(&cwd.join(a));
        let rel = match abs.strip_prefix(&root) {
            Ok(r) => r.to_string_lossy().into_owned(),
            Err(_) => return Err(UsageError(format!("{a}: outside the workspace"))),
        };
        specs.push(rel.trim_end_matches('/').to_string());
    }
    Ok(if specs.iter().any(|s| s.is_empty()) { vec![] } else { specs })
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [
        string("since"),
        string("until"),
        with_short(string("max-count"), 'n'),
        flag("reverse"),
        flag("oneline"),
        string("agent"),
        string("workspace"),
        string("session"),
        string("tool"),
        string("path"),
        string("limit"),
        flag("accesses"),
        with_short(flag("follow"), 'f'),
        flag("json"),
    ];
    let v = match parse_cli("log", args, &opts, USAGE, true) {
        Cli::Exit(c) => return Ok(c),
        Cli::Run(p) => p,
    };
    let mut env0 = None;
    if !v.positionals.is_empty() {
        match require_enabled()? {
            Some(e) => env0 = Some(e),
            None => return Ok(1),
        }
    }
    let parsed = (|| -> Result<(Filters, i64), UsageError> {
        if v.has("limit") && v.has("max-count") {
            return Err(UsageError("--limit and -n/--max-count are the same option: give one".into()));
        }
        let f = Filters {
            since: since_option(v.str("since"))?,
            until: since_option(v.str("until"))?,
            agent: v.str("agent").map(String::from),
            paths: match &env0 {
                Some((ctx, _)) => pathspecs(ctx, &v.positionals)?,
                None => vec![],
            },
            workspace: v.str("workspace").map(String::from),
            session: v.str("session").map(String::from),
            tool: v.str("tool").map(String::from),
            path: v.str("path").map(String::from),
        };
        let name = if v.has("limit") { "limit" } else { "max-count" };
        let limit = parse_count(name, v.str("limit").or(v.str("max-count")), 50)?;
        Ok((f, limit))
    })();
    let (filters, limit) = match parsed {
        Ok(x) => x,
        Err(e) => {
            eprintln!("mascc log: {}", e.0);
            return Ok(1);
        }
    };
    let (_, db) = match env0 {
        Some(e) => e,
        None => match require_enabled()? {
            Some(e) => e,
            None => return Ok(1),
        },
    };
    let json = v.flag("json");
    let follow = v.flag("follow");
    let newest_first = !v.flag("reverse");
    let mut printer = Printer {
        c: Colors::auto(),
        show_accesses: v.flag("accesses"),
        newest_first: newest_first && !follow,
        oneline: v.flag("oneline"),
        widths: [0; 3],
        day: fmt_day(mascc_stig_core::clock::now_ms()),
    };
    if !follow {
        let calls = query_calls(&db, &filters, limit)?;
        let acc = load_accesses(&db, &calls.iter().map(|c| c.id).collect::<Vec<_>>())?;
        if json {
            let ordered: Vec<&Call> = if newest_first { calls.iter().rev().collect() } else { calls.iter().collect() };
            out(&format!("{}\n", pretty(&Value::Array(ordered.iter().map(|c| call_json(c, acc.get(&c.id).map(Vec::as_slice).unwrap_or(&[]))).collect()))));
        } else {
            let marks = match calls.first().and_then(|c| c.ts) {
                Some(ts) => query_marks(&db, &filters, ts, 0)?,
                None => vec![],
            };
            out(&printer.render(&calls, &acc, &marks));
        }
        return Ok(0);
    }

    // --follow: print calls once complete (or stale-pending); new ids and deferred pending ones are re-checked each poll.
    let mut printed: HashSet<i64> = HashSet::new();
    let mut deferred: Vec<i64> = vec![];
    let mut max_id = 0i64;
    let emit = |db: &SqliteStore, printer: &mut Printer, calls: Vec<Call>, marks: Vec<Mark>, max_id: &mut i64, printed: &mut HashSet<i64>, deferred: &mut Vec<i64>| -> crate::Result<()> {
        let now = mascc_stig_core::clock::now_ms();
        let mut ready: Vec<Call> = vec![];
        for c in calls {
            *max_id = (*max_id).max(c.id);
            if printed.contains(&c.id) {
                continue;
            }
            if c.status != "pending" || c.ts.is_some_and(|t| now - t >= FOLLOW_PENDING_MS) {
                printed.insert(c.id);
                deferred.retain(|d| *d != c.id);
                ready.push(c);
            } else if !deferred.contains(&c.id) {
                deferred.push(c.id);
            }
        }
        ready.sort_by(|a, b| a.ts.unwrap_or(0).cmp(&b.ts.unwrap_or(0)).then(a.id.cmp(&b.id)));
        let acc = load_accesses(db, &ready.iter().map(|c| c.id).collect::<Vec<_>>())?;
        if json {
            for c in &ready {
                out(&format!("{}\n", stringify(&call_json(c, acc.get(&c.id).map(Vec::as_slice).unwrap_or(&[])))));
            }
        } else {
            out(&printer.render(&ready, &acc, &marks));
        }
        Ok(())
    };
    let first = query_calls(&db, &filters, limit)?;
    let first_marks = match first.first().and_then(|c| c.ts) {
        Some(ts) if !json => query_marks(&db, &filters, ts, 0)?,
        _ => vec![],
    };
    emit(&db, &mut printer, first, first_marks, &mut max_id, &mut printed, &mut deferred)?;
    let mut max_mark: i64 = db.one("SELECT COALESCE(MAX(id), 0) AS m FROM txn_event WHERE kind = 'boundary'", [])?.unwrap_or(0);
    max_id = max_id.max(db.one("SELECT COALESCE(MAX(id), 0) AS m FROM call", [])?.unwrap_or(0));
    stop_on_signals();
    loop {
        for _ in 0..FOLLOW_POLL_MS / 50 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if STOP.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(0);
            }
        }
        let res = (|| -> crate::Result<()> {
            let ids = deferred.clone();
            let sel = format!("(id > ?{})", if ids.is_empty() { String::new() } else { format!(" OR id IN ({})", in_list(ids.len())) });
            let (w, mut params) = where_for(&db, &filters)?;
            let sql = if w.is_empty() { format!("WHERE {sel}") } else { format!("{w} AND {sel}") };
            params.push(Sql::Integer(max_id));
            params.extend(ids.iter().map(|i| Sql::Integer(*i)));
            let mut st = db.conn().prepare(&format!("SELECT {CALL_COLS} FROM {CALL_AT} call {sql} ORDER BY id"))?;
            let rows = st.query_map(params_from_iter(params), call_of)?.collect::<Result<Vec<_>, _>>()?;
            let marks = if json { vec![] } else { query_marks(&db, &filters, 0, max_mark)? };
            for m in &marks {
                max_mark = max_mark.max(m.id);
            }
            emit(&db, &mut printer, rows, marks, &mut max_id, &mut printed, &mut deferred)
        })();
        if let Err(e) = res {
            eprintln!("mascc log: {e}");
        }
    }
}
