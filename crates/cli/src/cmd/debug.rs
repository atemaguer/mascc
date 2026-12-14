//! mascc debug capture on | off | show | shapes: opt-in capture of full hook payloads
//! (the raw_payload table), and tools to inspect them.

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::format::{fmt_clock, fmt_day, parse_count, session_matches, short_session, table, Colors, TableOpts};
use mascc_stig_hooks::context::require_enabled;
use mascc_stig_core::types::META_RAW_CAPTURE;
use mascc_stig_store::rusqlite::types::Value as Sql;
use mascc_stig_store::{SqliteStore, Store};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;

const USAGE: &str = include_str!("../../help/debug.txt");

fn parse_payload(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_string()))
}

fn type_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
    }
}

fn is_ident(k: &str) -> bool {
    let mut cs = k.chars();
    cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$') && cs.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Every `path → type` in v (arrays as `path[]`), in first-seen order.
pub fn collect_paths(v: &Value, at: &str, into: &mut Vec<(String, &'static str)>) {
    let t = type_of(v);
    if !into.iter().any(|(p, x)| p == at && *x == t) {
        into.push((at.to_string(), t));
    }
    match v {
        Value::Array(a) => {
            for el in a {
                collect_paths(el, &format!("{at}[]"), into);
            }
        }
        Value::Object(o) => {
            for (k, child) in o {
                let p = if is_ident(k) { format!("{at}.{k}") } else { format!("{at}[{}]", mascc_stig_core::json::quote(k)) };
                collect_paths(child, &p, into);
            }
        }
        _ => {}
    }
}

/// `localeCompare` for the names shapes are sorted by: case-insensitive first, punctuation before digits before
/// letters, then lower case before upper case.
fn locale_cmp(a: &str, b: &str) -> Ordering {
    let key = |s: &str| -> Vec<(u8, char)> {
        s.chars()
            .map(|c| {
                if c.is_alphabetic() {
                    (2, c.to_lowercase().next().unwrap_or(c))
                } else if c.is_numeric() {
                    (1, c)
                } else {
                    (0, c)
                }
            })
            .collect()
    };
    key(a).cmp(&key(b)).then_with(|| {
        let tie = |s: &str| s.chars().map(|c| c.is_uppercase()).collect::<Vec<_>>();
        tie(a).cmp(&tie(b))
    })
}

pub struct Shape {
    pub tool_name: Option<String>,
    pub event: String,
    pub payloads: i64,
    pub missing: i64,
    /// path → (type → count), paths sorted.
    pub paths: Vec<(String, Vec<(&'static str, i64)>)>,
}

impl Shape {
    fn to_json(&self) -> Value {
        json!({
            "tool_name": self.tool_name, "event": self.event, "payloads": self.payloads, "missing": self.missing,
            "paths": self.paths.iter().map(|(p, ts)| json!({ "path": p, "types": Value::Object(ts.iter().map(|(t, n)| (t.to_string(), json!(n))).collect::<Map<_, _>>()) })).collect::<Vec<_>>(),
        })
    }
}

/// Per tool and event, the key paths (with value types and counts) seen in `field` across the payloads.
pub fn shapes_of(rows: &[(Option<String>, String, String)], field: &str) -> Vec<Shape> {
    struct G {
        tool_name: Option<String>,
        event: String,
        payloads: i64,
        missing: i64,
        counts: Vec<(String, Vec<(&'static str, i64)>)>,
    }
    let mut groups: Vec<G> = Vec::new();
    for (tool, event, json) in rows {
        let i = match groups.iter().position(|g| g.tool_name.as_deref().unwrap_or("") == tool.as_deref().unwrap_or("") && &g.event == event) {
            Some(i) => i,
            None => {
                groups.push(G { tool_name: tool.clone(), event: event.clone(), payloads: 0, missing: 0, counts: vec![] });
                groups.len() - 1
            }
        };
        let g = &mut groups[i];
        g.payloads += 1;
        let payload = parse_payload(json);
        let Some(v) = payload.as_object().and_then(|o| o.get(field)) else {
            g.missing += 1;
            continue;
        };
        // Count each path/type once per payload, so counts read as "seen in N payloads".
        let mut seen = Vec::new();
        collect_paths(v, field, &mut seen);
        for (p, t) in seen {
            let idx = match g.counts.iter().position(|(q, _)| *q == p) {
                Some(k) => k,
                None => {
                    g.counts.push((p, vec![]));
                    g.counts.len() - 1
                }
            };
            let m = &mut g.counts[idx].1;
            match m.iter_mut().find(|(x, _)| *x == t) {
                Some(e) => e.1 += 1,
                None => m.push((t, 1)),
            }
        }
    }
    let mut out: Vec<Shape> = groups
        .into_iter()
        .map(|g| {
            let mut paths = g.counts;
            paths.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            Shape { tool_name: g.tool_name, event: g.event, payloads: g.payloads, missing: g.missing, paths }
        })
        .collect();
    out.sort_by(|a, b| locale_cmp(a.tool_name.as_deref().unwrap_or(""), b.tool_name.as_deref().unwrap_or("")).then_with(|| locale_cmp(&a.event, &b.event)));
    out
}

fn filter_sql(db: &SqliteStore, tool: Option<&str>, event: Option<&str>, session: Option<&str>) -> crate::Result<(String, Vec<Sql>)> {
    let mut conds: Vec<String> = vec![];
    let mut params: Vec<Sql> = vec![];
    if let Some(t) = tool {
        conds.push("tool_name = ?".into());
        params.push(Sql::Text(t.into()));
    }
    if let Some(e) = event {
        conds.push("event = ?".into());
        params.push(Sql::Text(e.into()));
    }
    if let Some(s) = session {
        let mut st = db.conn().prepare("SELECT DISTINCT session_id FROM raw_payload WHERE session_id IS NOT NULL")?;
        let ids: Vec<String> = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?.into_iter().filter(|id| session_matches(Some(id), s)).collect();
        let marks = if ids.is_empty() { "NULL".to_string() } else { ids.iter().map(|_| "?").collect::<Vec<_>>().join(",") };
        conds.push(format!("session_id IN ({marks})"));
        params.extend(ids.into_iter().map(Sql::Text));
    }
    Ok((if conds.is_empty() { String::new() } else { format!("WHERE {}", conds.join(" AND ")) }, params))
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [string("tool"), string("event"), string("session"), string("limit"), string("field"), flag("json")];
    let p = match parse_cli("debug", args, &opts, USAGE, true) {
        Cli::Run(p) => p,
        Cli::Exit(c) => return Ok(c),
    };
    let pos = &p.positionals;
    let tool_word = pos.first().map(String::as_str);
    if tool_word != Some("capture") {
        match tool_word {
            Some(t) => eprint!("mascc debug: unknown subcommand '{t}' (expected capture)\n\n{USAGE}"),
            None => eprint!("{USAGE}"),
        }
        return Ok(1);
    }
    let sub = pos.get(1).map(String::as_str);
    let extra = pos.get(2..).unwrap_or(&[]);
    if !sub.is_some_and(|s| ["on", "off", "show", "shapes"].contains(&s)) || !extra.is_empty() {
        match sub {
            Some(_) => eprint!("mascc debug capture: unknown subcommand '{}'\n\n{USAGE}", pos[1..].join(" ")),
            None => eprint!("{USAGE}"),
        }
        return Ok(1);
    }
    let sub = sub.unwrap();
    let limit = match parse_count("limit", p.str("limit"), 20) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("mascc debug capture: {}", e.0);
            return Ok(1);
        }
    };
    let Some((_ctx, db)) = require_enabled()? else { return Ok(1) };
    let c = Colors::auto();
    let env_on = mascc_stig_core::env::env_var("MASCC_DEBUG_CAPTURE").as_deref() == Some("1");
    if sub == "on" || sub == "off" {
        db.set_meta(META_RAW_CAPTURE, if sub == "on" { Some("1") } else { None })?;
        let on = db.get_meta(META_RAW_CAPTURE)?.as_deref() == Some("1");
        if p.flag("json") {
            out(&format!("{}\n", mascc_stig_core::json::stringify(&json!({ "raw_capture": on, "env": env_on }))));
        } else {
            out(&format!("raw capture {}\n", if on { "on" } else { "off" }));
            if !on && env_on {
                out("note: MASCC_DEBUG_CAPTURE=1 is set in this environment; hooks that inherit it still capture\n");
            }
        }
        return Ok(0);
    }
    let (where_, params) = filter_sql(&db, p.str("tool"), p.str("event"), p.str("session"))?;
    if sub == "show" {
        let mut all = params.clone();
        all.push(Sql::Integer(limit));
        let mut st = db.conn().prepare(&format!("SELECT id, call_id, session_id, event, tool_name, ts, json FROM raw_payload {where_} ORDER BY ts DESC, id DESC LIMIT ?"))?;
        let mut rows = st
            .query_map(mascc_stig_store::rusqlite::params_from_iter(all), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.reverse();
        if p.flag("json") {
            let v: Vec<Value> = rows
                .iter()
                .map(|(id, call, sess, ev, tool, ts, j)| json!({ "id": id, "call_id": call, "session_id": sess, "event": ev, "tool_name": tool, "ts": ts, "payload": parse_payload(j) }))
                .collect();
            out(&format!("{}\n", mascc_stig_core::json::pretty(&Value::Array(v))));
            return Ok(0);
        }
        if rows.is_empty() {
            out(if db.get_meta(META_RAW_CAPTURE)?.as_deref() == Some("1") { "no raw payloads stored yet\n" } else { "no raw payloads (enable capture with `mascc debug capture on`)\n" });
            return Ok(0);
        }
        for (id, call, sess, ev, tool, ts, j) in rows {
            let head: Vec<String> = [
                c.bold(&format!("#{id}")),
                c.dim(&format!("{} {}", fmt_day(ts), fmt_clock(ts))),
                c.yellow(&ev),
                tool.unwrap_or_default(),
                c.magenta(&short_session(sess.as_deref())),
                call.map(|n| c.dim(&format!("call {n}"))).unwrap_or_default(),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
            let payload = parse_payload(&j);
            let body = match &payload {
                Value::String(s) => s.clone(),
                v => mascc_stig_core::json::pretty(v),
            };
            out(&format!("{}\n{body}\n\n", head.join(" ")));
        }
        return Ok(0);
    }
    // shapes
    let field = p.str("field").unwrap_or("tool_response");
    let mut st = db.conn().prepare(&format!("SELECT tool_name, event, json FROM raw_payload {where_}"))?;
    let rows = st
        .query_map(mascc_stig_store::rusqlite::params_from_iter(params), |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let shapes = shapes_of(&rows, field);
    if p.flag("json") {
        out(&format!("{}\n", mascc_stig_core::json::pretty(&Value::Array(shapes.iter().map(Shape::to_json).collect()))));
        return Ok(0);
    }
    if shapes.is_empty() {
        out("no raw payloads\n");
        return Ok(0);
    }
    let mut lines: Vec<String> = vec![];
    for s in &shapes {
        let missing = if s.missing > 0 { c.dim(&format!(", {} without {field}", s.missing)) } else { String::new() };
        lines.push(format!(
            "{} {} {}{missing}{}",
            c.bold(s.tool_name.as_deref().unwrap_or("(no tool)")),
            c.yellow(&s.event),
            c.dim(&format!("({} payload{}", s.payloads, if s.payloads == 1 { "" } else { "s" })),
            c.dim(")")
        ));
        if !s.paths.is_empty() {
            let rows: Vec<Vec<String>> =
                s.paths.iter().map(|(p, ts)| vec![p.clone(), ts.iter().map(|(t, n)| format!("{} {n}", c.cyan(t))).collect::<Vec<_>>().join(", ")]).collect();
            lines.push(table(&rows, &TableOpts { indent: "  ", ..Default::default() }));
        }
        lines.push(String::new());
    }
    out(&lines.join("\n"));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes() {
        let rows = vec![
            (Some("Read".to_string()), "PostToolUse".to_string(), r#"{"tool_response":{"file":{"filePath":"a","numLines":3},"a-b":[1,"x"]}}"#.to_string()),
            (Some("Read".to_string()), "PostToolUse".to_string(), r#"{"tool_response":{"file":{"filePath":"b"}}}"#.to_string()),
            (Some("apply_patch".to_string()), "PostToolUse".to_string(), r#"{"x":1}"#.to_string()),
        ];
        let s = shapes_of(&rows, "tool_response");
        assert_eq!(s[0].tool_name.as_deref(), Some("apply_patch"));
        assert_eq!(s[0].missing, 1);
        let read = &s[1];
        assert_eq!(read.payloads, 2);
        let paths: Vec<&str> = read.paths.iter().map(|p| p.0.as_str()).collect();
        assert_eq!(paths, vec!["tool_response", "tool_response.file", "tool_response.file.filePath", "tool_response.file.numLines", "tool_response[\"a-b\"]", "tool_response[\"a-b\"][]"]);
        assert_eq!(read.paths[5].1, vec![("number", 1), ("string", 1)]);
        assert_eq!(read.paths[2].1, vec![("string", 2)]);
    }
}
