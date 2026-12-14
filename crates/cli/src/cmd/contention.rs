//! mascc contention: the files and symbols of active work (open transactions) with more
//! than one writer, or a reader and a writer: who, and since when, hottest first. For files, the pairwise analysis
//! (write-write, read-write, and how precisely the lines overlap) is kept as detail.

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::context::require_enabled;
use crate::format::{fmt_clock, fmt_range, kind_text, mode_letter, pad_end, short_session, since_option, workspace_label, Colors};
use indexmap::{IndexMap, IndexSet};
use mascc_stig_check::js::locale_compare;
use mascc_stig_lang::livesymbols::{contracts, ChangeKind};
use mascc_stig_lang::parse::lang_for;
use mascc_stig_store::rusqlite::OptionalExtension;
use mascc_stig_store::{expired_sql, SqliteStore};
use serde_json::{json, Value};
use std::collections::HashMap;

const USAGE: &str = include_str!("../../help/contention.txt");

/// One access of an overlap.
#[derive(Debug, Clone)]
struct Row {
    access_id: i64,
    call_id: i64,
    session_id: String,
    tool_name: Option<String>,
    mode: String,
    ts: Option<i64>,
    workspace_root: Option<String>,
    /// The workspace whose copy it touched.
    workspace: Option<mascc_stig_core::Workspace>,
    branch: Option<String>,
    line_start: Option<i64>,
    line_end: Option<i64>,
    old_start: Option<i64>,
    old_end: Option<i64>,
    version_before: Option<String>,
    version_after: Option<String>,
    resource_id: i64,
    scope: String,
    path: String,
}

impl Row {
    fn access_json(&self) -> Value {
        json!({
            "access_id": self.access_id, "call_id": self.call_id, "session_id": self.session_id, "tool_name": self.tool_name, "mode": self.mode,
            "ts": self.ts, "workspace_root": self.workspace_root, "branch": self.branch, "line_start": self.line_start, "line_end": self.line_end,
            "old_start": self.old_start, "old_end": self.old_end, "version_before": self.version_before, "version_after": self.version_after,
        })
    }
}

#[derive(Debug, Clone)]
struct Finding {
    kind: &'static str,
    sessions: [String; 2],
    reader: Option<String>,
    writer: Option<String>,
    first: String,
    order: Option<&'static str>,
    precision: &'static str,
    lines: Option<(i64, i64)>,
    access_ids: [i64; 2],
    relation: Option<&'static str>,
    severity: i64,
}

impl Finding {
    fn to_json(&self) -> Value {
        json!({
            "kind": self.kind, "sessions": self.sessions, "reader": self.reader, "writer": self.writer, "first": self.first, "order": self.order,
            "precision": self.precision, "lines": self.lines.map(|(s, e)| json!({ "start": s, "end": e })).unwrap_or(Value::Null),
            "access_ids": self.access_ids, "relation": self.relation, "severity": self.severity,
        })
    }
}

struct FileOverlap {
    resource_id: i64,
    scope: String,
    path: String,
    severity: i64,
    sessions: Vec<Value>,
    /// Per session: its accesses (for the text output).
    accesses: IndexMap<String, Vec<Row>>,
    findings: Vec<Finding>,
}

/// The line range an access covers in version_before coordinates, or None.
fn coords(a: &Row) -> Option<(i64, i64)> {
    let (s, e) = if a.mode == "write" { (a.old_start, a.old_end) } else { (a.line_start, a.line_end) };
    let s = s?;
    Some((s, e.unwrap_or(s)))
}

fn classify(x: &Row, y: &Row) -> (&'static str, Option<(i64, i64)>) {
    let (Some(rx), Some(ry)) = (coords(x), coords(y)) else { return ("file-level", None) };
    if x.version_before.is_none() || x.version_before != y.version_before {
        return ("file-level", None);
    }
    // Pure insertions have end < start; treat them as touching the line at `start`.
    let (xs, xe) = (rx.0, rx.1.max(rx.0));
    let (ys, ye) = (ry.0, ry.1.max(ry.0));
    let s = xs.max(ys);
    let e = xe.min(ye);
    if s <= e {
        ("overlapping", Some((s, e)))
    } else {
        ("disjoint", None)
    }
}

fn severity(kind: &str, precision: &str) -> i64 {
    match (kind, precision) {
        ("ww", "overlapping") => 6,
        ("ww", "file-level") => 5,
        ("rw", "overlapping") => 4,
        ("rw", "file-level") => 3,
        ("ww", "disjoint") => 2,
        _ => 1,
    }
}

fn by_ts(a: &Row, b: &Row) -> std::cmp::Ordering {
    a.ts.unwrap_or(0).cmp(&b.ts.unwrap_or(0)).then(a.access_id.cmp(&b.access_id))
}

/// Most severe (then earliest) classification among all access pairs xs × ys.
fn worst_pair<'a>(kind: &str, xs: &[&'a Row], ys: &[&'a Row]) -> (&'a Row, &'a Row, &'static str, Option<(i64, i64)>, i64) {
    let mut best: Option<(&Row, &Row, &'static str, Option<(i64, i64)>, i64)> = None;
    for x in xs {
        for y in ys {
            let (p, l) = classify(x, y);
            let sev = severity(kind, p);
            if best.as_ref().is_none_or(|b| sev > b.4) {
                best = Some((x, y, p, l, sev));
            }
        }
    }
    best.expect("non-empty pairs")
}

/// src/format.ts relation: one session is the other's subagent, or both are subagents of one session.
fn relation(a: &str, b: &str, parents: &HashMap<String, Option<String>>) -> Option<&'static str> {
    let parent_of = |id: &str| -> Option<String> {
        parents.get(id).cloned().flatten().or_else(|| id.find('/').map(|i| id[..i].to_string()))
    };
    let (pa, pb) = (parent_of(a), parent_of(b));
    if pa.as_deref() == Some(b) || pb.as_deref() == Some(a) {
        return Some("subagent");
    }
    if pa.is_some() && pa == pb {
        return Some("sibling");
    }
    None
}

fn overlaps_and_rows(db: &SqliteStore, since: Option<i64>, active: bool) -> crate::Result<(Vec<FileOverlap>, Vec<Row>)> {
    let mut cond = if since.is_none() { String::new() } else { "AND COALESCE(c.ts_pre, c.ts_post) >= ?".to_string() };
    if active {
        cond.push_str(&format!(" AND c.txn_id IN (SELECT t.id FROM txn t WHERE t.status = 'open' AND NOT {})", expired_sql("t")));
    }
    let cond2 = cond.replace("c.", "c2.");
    let sql = format!(
        "SELECT a.id, a.call_id, c.session_id, c.tool_name, a.mode, COALESCE(c.ts_pre, c.ts_post),
                w.locator, c.branch,
                a.line_start, a.line_end, a.old_start, a.old_end, a.version_before, a.version_after,
                r.id, r.scope, r.path, w.id, w.repository, w.kind, w.machine
           FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
           LEFT JOIN workspace w ON w.id = COALESCE(a.workspace_id, c.workspace_id)
          WHERE r.kind = 'file' AND a.mode IN ('read', 'write') AND c.session_id IS NOT NULL {cond}
            AND a.resource_id IN (SELECT a2.resource_id FROM access a2 JOIN call c2 ON c2.id = a2.call_id
                                   WHERE a2.mode = 'write' {cond2})
          ORDER BY COALESCE(c.ts_pre, c.ts_post), a.id"
    );
    let params: Vec<i64> = match since {
        Some(s) => vec![s, s],
        None => vec![],
    };
    let mut st = db.conn().prepare(&sql)?;
    let rows: Vec<Row> = st
        .query_map(mascc_stig_store::rusqlite::params_from_iter(params), |r| {
            Ok(Row {
                access_id: r.get(0)?,
                call_id: r.get(1)?,
                session_id: r.get(2)?,
                tool_name: r.get(3)?,
                mode: r.get(4)?,
                ts: r.get(5)?,
                workspace_root: r.get(6)?,
                workspace: match r.get::<_, Option<String>>(17)? {
                    Some(id) => Some(mascc_stig_core::Workspace { id, repository: r.get(18)?, kind: r.get(19)?, machine: r.get(20)?, locator: r.get(6)? }),
                    None => None,
                },
                branch: r.get(7)?,
                line_start: r.get(8)?,
                line_end: r.get(9)?,
                old_start: r.get(10)?,
                old_end: r.get(11)?,
                version_before: r.get(12)?,
                version_after: r.get(13)?,
                resource_id: r.get(14)?,
                scope: r.get(15)?,
                path: r.get(16)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let parents: HashMap<String, Option<String>> = {
        let mut st = db.conn().prepare("SELECT id, parent_id FROM session")?;
        let v = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
        v.into_iter().collect()
    };
    let mut by_file: IndexMap<i64, Vec<&Row>> = IndexMap::new();
    for r in &rows {
        by_file.entry(r.resource_id).or_default().push(r);
    }
    let mut files = Vec::new();
    for (resource_id, list) in &by_file {
        let mut by_session: IndexMap<&str, Vec<&Row>> = IndexMap::new();
        for r in list {
            by_session.entry(&r.session_id).or_default().push(r);
        }
        if by_session.len() < 2 {
            continue;
        }
        let ids: Vec<&str> = by_session.keys().copied().collect();
        let mut findings = Vec::new();
        for i in 0..ids.len() {
            for j in i + 1..ids.len() {
                let (a, b) = (ids[i], ids[j]);
                let of = |id: &str, mode: &str| -> Vec<&Row> { by_session[id].iter().copied().filter(|r| r.mode == mode).collect() };
                let (wa, wb, ra, rb) = (of(a, "write"), of(b, "write"), of(a, "read"), of(b, "read"));
                let rel = relation(a, b, &parents);
                if !wa.is_empty() && !wb.is_empty() {
                    let (px, py, prec, lines, sev) = worst_pair("ww", &wa, &wb);
                    let (x, y) = if by_ts(px, py) != std::cmp::Ordering::Greater { (px, py) } else { (py, px) };
                    findings.push(Finding {
                        kind: "ww",
                        sessions: [x.session_id.clone(), y.session_id.clone()],
                        reader: None,
                        writer: None,
                        first: x.session_id.clone(),
                        order: None,
                        precision: prec,
                        lines,
                        access_ids: [x.access_id, y.access_id],
                        relation: rel,
                        severity: sev,
                    });
                    continue;
                }
                for (reader, reads, writer, writes) in [(a, &ra, b, &wb), (b, &rb, a, &wa)] {
                    if reads.is_empty() || writes.is_empty() {
                        continue;
                    }
                    let (px, py, prec, lines, sev) = worst_pair("rw", reads, writes);
                    let read_first = by_ts(px, py) != std::cmp::Ordering::Greater;
                    findings.push(Finding {
                        kind: "rw",
                        sessions: [reader.to_string(), writer.to_string()],
                        reader: Some(reader.to_string()),
                        writer: Some(writer.to_string()),
                        first: if read_first { reader.to_string() } else { writer.to_string() },
                        order: Some(if read_first { "read-before-write" } else { "write-before-read" }),
                        precision: prec,
                        lines,
                        access_ids: [px.access_id, py.access_id],
                        relation: rel,
                        severity: sev,
                    });
                }
            }
        }
        if findings.is_empty() {
            continue;
        }
        findings.sort_by(|x, y| y.severity.cmp(&x.severity));
        let first = list[0];
        let sessions: Vec<Value> = ids
            .iter()
            .map(|id| {
                let acc = &by_session[id];
                let mut wts: IndexMap<String, Value> = IndexMap::new();
                for r in acc {
                    let k = format!("{}\0{}", r.workspace_root.as_deref().unwrap_or("null"), r.branch.as_deref().unwrap_or("null"));
                    wts.insert(k, json!({ "workspace_root": r.workspace_root, "branch": r.branch }));
                }
                let mut modes: Vec<&str> = acc.iter().map(|r| r.mode.as_str()).collect::<IndexSet<_>>().into_iter().collect();
                modes.sort();
                json!({
                    "session_id": id, "workspaces": wts.into_values().collect::<Vec<_>>(), "modes": modes,
                    "accesses": acc.iter().map(|r| r.access_json()).collect::<Vec<_>>(),
                })
            })
            .collect();
        let accesses: IndexMap<String, Vec<Row>> = ids.iter().map(|id| (id.to_string(), by_session[id].iter().map(|r| (*r).clone()).collect())).collect();
        files.push(FileOverlap { resource_id: *resource_id, scope: first.scope.clone(), path: first.path.clone(), severity: findings[0].severity, sessions, accesses, findings });
    }
    files.sort_by(|x, y| y.severity.cmp(&x.severity).then_with(|| locale_compare(&x.path, &y.path)));
    Ok((files, rows))
}

/// One party to contention: a session, in its workspace and transaction.
struct Party {
    session_id: String,
    label: Option<String>,
    txn_id: Option<i64>,
    workspace_root: Option<String>,
    branch: Option<String>,
    since: Option<i64>,
    last: Option<i64>,
}

impl Party {
    fn to_json(&self) -> Value {
        json!({
            "session_id": self.session_id, "label": self.label, "txn_id": self.txn_id, "workspace_root": self.workspace_root, "branch": self.branch,
            "since": self.since, "last": self.last,
        })
    }
}

struct Contention {
    kind: &'static str,
    scope: String,
    path: String,
    symbol: Option<String>,
    writers: Vec<Party>,
    readers: Vec<Party>,
    since: Option<i64>,
    heat: i64,
    severity: i64,
    findings: Vec<Finding>,
    sessions: Vec<Value>,
    accesses: IndexMap<String, Vec<Row>>,
}

impl Contention {
    fn to_json(&self) -> Value {
        json!({
            "kind": self.kind, "scope": self.scope, "path": self.path, "symbol": self.symbol,
            "writers": self.writers.iter().map(Party::to_json).collect::<Vec<_>>(), "readers": self.readers.iter().map(Party::to_json).collect::<Vec<_>>(),
            "since": self.since, "heat": self.heat, "severity": self.severity, "findings": self.findings.iter().map(Finding::to_json).collect::<Vec<_>>(),
            "sessions": self.sessions,
        })
    }
}

type Parties = (Vec<Party>, Vec<Party>, Option<i64>);

fn parties_of(db: &SqliteStore, accs: &[&Row]) -> crate::Result<Option<Parties>> {
    let mut by: IndexMap<&str, Vec<&Row>> = IndexMap::new();
    for a in accs {
        by.entry(&a.session_id).or_default().push(a);
    }
    if by.len() < 2 {
        return Ok(None);
    }
    let writer_ids: Vec<&str> = by.iter().filter(|(_, l)| l.iter().any(|a| a.mode == "write")).map(|(id, _)| *id).collect();
    if writer_ids.is_empty() {
        return Ok(None);
    }
    // Since: walk the accesses in time order until two parties, one a writer.
    let mut sorted: Vec<&Row> = accs.to_vec();
    sorted.sort_by_key(|a| a.ts.unwrap_or(0));
    let (mut seen, mut wrote) = (IndexSet::new(), IndexSet::new());
    let mut since = None;
    for a in sorted {
        seen.insert(a.session_id.as_str());
        if a.mode == "write" {
            wrote.insert(a.session_id.as_str());
        }
        if seen.len() >= 2 && !wrote.is_empty() {
            since = a.ts;
            break;
        }
    }
    let party = |id: &str| -> crate::Result<Party> {
        let l = &by[id];
        let label: Option<String> = db
            .conn()
            .prepare_cached("SELECT COALESCE(s.label, p.label) FROM session s LEFT JOIN session p ON p.id = s.parent_id WHERE s.id = ?")?
            .query_row([id], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten();
        let last = l[l.len() - 1];
        let txn_id: Option<i64> = db.conn().prepare_cached("SELECT txn_id FROM call WHERE id = ?")?.query_row([last.call_id], |r| r.get::<_, Option<i64>>(0)).optional()?.flatten();
        let ts: Vec<i64> = l.iter().filter_map(|a| a.ts).collect();
        Ok(Party {
            session_id: id.to_string(),
            label,
            txn_id,
            workspace_root: last.workspace_root.clone(),
            branch: last.branch.clone(),
            since: ts.iter().min().copied(),
            last: ts.iter().max().copied(),
        })
    };
    let mut writers = Vec::new();
    for id in &writer_ids {
        writers.push(party(id)?);
    }
    let mut readers = Vec::new();
    for id in by.keys().filter(|id| !writer_ids.contains(id)) {
        readers.push(party(id)?);
    }
    Ok(Some((writers, readers, since)))
}

type SymCache = HashMap<String, Option<Vec<(String, [usize; 2])>>>;

/// The symbols an access touches, from its workspace's copy of the file (None: no parser, or no file).
fn symbols_of(path: &str, a: &Row, cache: &mut SymCache) -> Option<Vec<String>> {
    let lang = lang_for(path)?;
    let ws = a.workspace.as_ref()?;
    let key = format!("{}\0{path}", ws.id);
    let syms = cache
        .entry(key)
        .or_insert_with(|| {
            let text = mascc_stig_check::symbolic::read_workspace(ws, path)?;
            let c = contracts(&text, lang)?;
            Some(c.values().filter(|x| x.kind != ChangeKind::Import && x.kind != ChangeKind::Export).map(|x| (x.qualname.clone(), x.range)).collect())
        })
        .as_ref()?;
    let Some(s) = a.line_start else {
        return Some(if a.mode == "read" { syms.iter().map(|x| x.0.clone()).collect() } else { vec![] });
    };
    let e = a.line_end.unwrap_or(s).max(s);
    Some(syms.iter().filter(|x| x.1[0] as i64 <= e && x.1[1] as i64 >= s).map(|x| x.0.clone()).collect())
}

/// Contended files and symbols, hottest first. `all`: also ended work (landed, aborted).
fn find_contention(db: &SqliteStore, since: Option<i64>, all: bool) -> crate::Result<Vec<Contention>> {
    let (files, rows) = overlaps_and_rows(db, since, !all)?;
    let mut out = Vec::new();
    for f in &files {
        let accs: Vec<&Row> = rows.iter().filter(|r| r.resource_id == f.resource_id).collect();
        let Some((writers, readers, since)) = parties_of(db, &accs)? else { continue };
        let heat = 2 * writers.len() as i64 + readers.len() as i64;
        out.push(Contention {
            kind: "file",
            scope: f.scope.clone(),
            path: f.path.clone(),
            symbol: None,
            writers,
            readers,
            since,
            heat,
            severity: f.severity,
            findings: f.findings.clone(),
            sessions: f.sessions.clone(),
            accesses: f.accesses.clone(),
        });
    }
    // Symbols: the accesses of each contended file, by the symbols their lines touch.
    let mut cache: SymCache = HashMap::new();
    for f in &files {
        if f.scope != "repo" {
            continue;
        }
        let mut by_sym: IndexMap<String, Vec<&Row>> = IndexMap::new();
        for r in rows.iter().filter(|x| x.resource_id == f.resource_id) {
            for sym in symbols_of(&f.path, r, &mut cache).unwrap_or_default() {
                by_sym.entry(sym).or_default().push(r);
            }
        }
        for (sym, accs) in by_sym {
            let Some((writers, readers, since)) = parties_of(db, &accs)? else { continue };
            let heat = 2 * writers.len() as i64 + readers.len() as i64;
            out.push(Contention {
                kind: "symbol",
                scope: f.scope.clone(),
                path: f.path.clone(),
                symbol: Some(sym),
                writers,
                readers,
                since,
                heat,
                severity: 0,
                findings: vec![],
                sessions: vec![],
                accesses: IndexMap::new(),
            });
        }
    }
    let recent = |c: &Contention| c.writers.iter().chain(c.readers.iter()).map(|x| x.last.unwrap_or(0)).max().unwrap_or(0).max(0);
    out.sort_by(|x, y| {
        y.heat
            .cmp(&x.heat)
            .then(y.severity.cmp(&x.severity))
            .then(recent(y).cmp(&recent(x)))
            .then_with(|| locale_compare(&x.path, &y.path))
            .then_with(|| locale_compare(x.symbol.as_deref().unwrap_or(""), y.symbol.as_deref().unwrap_or("")))
    });
    Ok(out)
}

fn access_range(a: &Row) -> String {
    let now = fmt_range(a.line_start, a.line_end);
    if a.mode == "write" && a.old_start.is_some() {
        return format!("{}→{}", fmt_range(a.old_start, a.old_end), if now.is_empty() { "∅".to_string() } else { now });
    }
    if now.is_empty() {
        "whole".into()
    } else {
        now
    }
}

fn precision_text(f: &Finding) -> String {
    match (f.precision, f.lines) {
        ("overlapping", Some((s, e))) => format!("overlapping lines {}", fmt_range(Some(s), Some(e))),
        ("disjoint", _) => "disjoint lines".into(),
        _ => "file-level (different versions)".into(),
    }
}

fn ago(ms: i64) -> String {
    let s = ((ms as f64 / 1000.0) + 0.5).floor().max(0.0) as i64;
    let r = |x: f64| (x + 0.5).floor() as i64;
    if s < 2 {
        "just now".into()
    } else if s < 120 {
        format!("{s} s ago")
    } else if s < 7200 {
        format!("{} min ago", r(s as f64 / 60.0))
    } else if s < 172_800 {
        format!("{} h ago", r(s as f64 / 3600.0))
    } else {
        format!("{} d ago", r(s as f64 / 86_400.0))
    }
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let p = match parse_cli("contention", args, &[string("since"), flag("all"), flag("json"), flag("exit-code")], USAGE, false) {
        Cli::Run(p) => p,
        Cli::Exit(c) => return Ok(c),
    };
    let since = match since_option(p.str("since")) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mascc contention: {}", e.0);
            return Ok(1);
        }
    };
    let Some((_ctx, db)) = require_enabled()? else { return Ok(1) };
    let entries = find_contention(&db, since, p.flag("all"))?;
    drop(db);
    let failing = entries.iter().any(|e| e.findings.iter().any(|x| x.kind == "ww" && x.precision != "disjoint"));
    if p.flag("json") {
        out(&format!("{}\n", mascc_stig_core::json::pretty(&Value::Array(entries.iter().map(Contention::to_json).collect()))));
    } else if entries.is_empty() {
        out(if p.flag("all") { "no contention\n" } else { "no contention among active work (--all also shows work that has ended)\n" });
    } else {
        let c = Colors::auto();
        let now = mascc_stig_core::clock::now_ms();
        let when = |ts: Option<i64>| match ts {
            None => "?".to_string(),
            Some(t) => format!("{} ({})", crate::format::js_slice(&fmt_clock(t), 8), ago(now - t)),
        };
        let mut lines: Vec<String> = Vec::new();
        for e in &entries {
            let what = match &e.symbol {
                Some(s) if e.kind == "symbol" => format!("{}: {s}", e.path),
                _ => e.path.clone(),
            };
            let mut counts = vec![format!("{} writer{}", e.writers.len(), if e.writers.len() == 1 { "" } else { "s" })];
            if !e.readers.is_empty() {
                counts.push(format!("{} reader{}", e.readers.len(), if e.readers.len() == 1 { "" } else { "s" }));
            }
            lines.push(format!("{}{}  {}, since {}", c.bold(&what), if e.scope == "external" { c.dim(" (external)") } else { String::new() }, counts.join(", "), when(e.since)));
            let parties: Vec<(&str, &Party)> = e.writers.iter().map(|p| ("W", p)).chain(e.readers.iter().map(|p| ("R", p))).collect();
            let w = parties.iter().map(|(_, p)| crate::format::js_len(&short_session(Some(&p.session_id)))).max().unwrap_or(0);
            let ww = parties.iter().map(|(_, p)| crate::format::js_len(&workspace_label(p.workspace_root.as_deref(), p.branch.as_deref()))).max().unwrap_or(0);
            for (role, p) in &parties {
                let detail: Option<Vec<String>> = if e.kind == "file" {
                    e.accesses.get(&p.session_id).map(|acc| acc.iter().map(|a| format!("{} {}", mode_letter(&a.mode), access_range(a))).collect())
                } else {
                    None
                };
                let detail = detail.map(|d| d.into_iter().collect::<IndexSet<_>>().into_iter().collect::<Vec<_>>().join(", "));
                lines.push(format!(
                    "  {}  {}  {}{}{}  since {}{}",
                    if *role == "W" { c.red("writer") } else { c.yellow("reader") },
                    c.magenta(&pad_end(&short_session(Some(&p.session_id)), w)),
                    c.cyan(&pad_end(&workspace_label(p.workspace_root.as_deref(), p.branch.as_deref()), ww)),
                    p.label.as_ref().map(|l| format!("  {l}")).unwrap_or_default(),
                    p.txn_id.map(|t| c.dim(&format!("  txn #{t}"))).unwrap_or_default(),
                    when(p.since),
                    detail.map(|d| format!("  {d}")).unwrap_or_default()
                ));
            }
            for f in &e.findings {
                let (a, b) = (short_session(Some(&f.sessions[0])), short_session(Some(&f.sessions[1])));
                let who = if f.kind == "ww" {
                    format!("{a} and {b} both wrote ({a} first)")
                } else if f.order == Some("read-before-write") {
                    format!("{a} read, then {b} wrote")
                } else {
                    format!("{b} wrote, then {a} read")
                };
                let rel = match f.relation {
                    Some("subagent") => c.dim(" [subagent]"),
                    Some("sibling") => c.dim(" [sibling subagents]"),
                    _ => String::new(),
                };
                let acc = f.access_ids.iter().map(|id| format!("#{id}")).collect::<Vec<_>>().join("/");
                let kt = kind_text(f.kind);
                let colored = if f.severity >= 5 {
                    c.red(&kt)
                } else if f.severity >= 3 {
                    c.yellow(&kt)
                } else {
                    c.dim(&kt)
                };
                lines.push(format!("  {colored}  {who}: {}{rel} {}", precision_text(f), c.dim(&acc)));
            }
            lines.push(String::new());
        }
        out(&lines.join("\n"));
    }
    Ok(if p.flag("exit-code") && failing { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(mode: &str, s: Option<i64>, e: Option<i64>, v: Option<&str>) -> Row {
        Row {
            access_id: 1,
            call_id: 1,
            session_id: "s".into(),
            tool_name: None,
            mode: mode.into(),
            ts: None,
            workspace_root: None,
            workspace: None,
            branch: None,
            line_start: s,
            line_end: e,
            old_start: s,
            old_end: e,
            version_before: v.map(str::to_string),
            version_after: None,
            resource_id: 1,
            scope: "repo".into(),
            path: "a.py".into(),
        }
    }

    #[test]
    fn classifies() {
        assert_eq!(classify(&row("read", Some(1), Some(5), Some("v")), &row("write", Some(4), Some(9), Some("v"))), ("overlapping", Some((4, 5))));
        assert_eq!(classify(&row("read", Some(1), Some(2), Some("v")), &row("write", Some(4), Some(9), Some("v"))), ("disjoint", None));
        assert_eq!(classify(&row("read", Some(1), Some(2), Some("v")), &row("write", Some(1), Some(9), Some("w"))), ("file-level", None));
        assert_eq!(classify(&row("read", None, None, Some("v")), &row("write", Some(1), Some(9), Some("v"))), ("file-level", None));
        // A pure insertion touches the line at its start.
        assert_eq!(classify(&row("write", Some(3), Some(2), Some("v")), &row("read", Some(3), Some(3), Some("v"))), ("overlapping", Some((3, 3))));
    }

    #[test]
    fn relations() {
        let mut parents = HashMap::new();
        parents.insert("a".to_string(), None);
        parents.insert("a/x".to_string(), Some("a".to_string()));
        assert_eq!(relation("a", "a/x", &parents), Some("subagent"));
        assert_eq!(relation("a/x", "a/y", &parents), Some("sibling"));
        assert_eq!(relation("a", "b", &parents), None);
        assert_eq!(ago(0), "just now");
        assert_eq!(ago(200_000_000), "2 d ago");
    }
}
