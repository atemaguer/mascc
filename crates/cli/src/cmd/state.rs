//! mascc state (spec/cli.md `mascc state`): where a work stands against its target: behind, ahead,
//! whether syncing the target in would fit, its landing, who lands it, as of when. The inner level from the store and
//! the workspaces; the outer level (the git-only mode, branch summaries) from refs alone (mascc-stig-check `state`).

use crate::args::{flag, parse_cli, string, Cli};
use crate::context::{cwd, open_store, resolve_context};
use crate::format::Colors;
use mascc_stig_check::state::{query, Query};
use mascc_stig_core::json::stringify;
use serde_json::Value;

const USAGE: &str = include_str!("../../help/state.txt");

fn short(v: &Value) -> String {
    v.as_str().map(|s| s.chars().take(10).collect()).unwrap_or_else(|| "?".into())
}

fn plural(n: i64, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// A list of at most `max` texts, with how many more.
fn some(items: &[String], max: usize) -> String {
    let more = items.len().saturating_sub(max);
    let shown = items.iter().take(max).cloned().collect::<Vec<_>>().join(", ");
    if more > 0 {
        format!("{shown} (+{more} more)")
    } else {
        shown
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// One state as text: a header line, then one line per field.
fn text(c: &Colors, s: &Value) -> String {
    let st = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let w = &s["work"];
    let target = st(s, "target");
    let head = match s["level"].as_str() {
        Some("outer") => format!("{} ({}) → {target}  [outer: published refs]", st(w, "branch"), st(&w["author"], "name")),
        _ => {
            let who = match (w["agent"].as_str(), w["owner"].as_str()) {
                (Some(a), Some(o)) => format!("{a} ({o})"),
                (Some(a), None) => a.to_string(),
                (None, Some(o)) => o.to_string(),
                _ => String::new(),
            };
            let id = w["txn"].as_i64().map(|t| format!("#{t} ")).unwrap_or_default();
            let place = w["workspaceName"].as_str().map(|n| format!(" in {n}")).unwrap_or_default();
            format!("{id}{who}{place} on {} → {target}", st(w, "branch")).trim().to_string()
        }
    };
    let mut out = format!("{}\n", c.bold(&head));
    let mut line = |k: &str, v: String| out.push_str(&format!("  {:<9}{v}\n", k));
    let b = &s["behind"];
    if b.is_null() {
        line("behind", "unknown".into());
    } else {
        let n = b["count"].as_i64().unwrap_or(0);
        let mut t = if n == 0 { "no".to_string() } else { c.yellow(&plural(n, "commit")) };
        if n > 0 {
            t.push_str(&format!(" by {}", some(&strings(&b["by"]), 3)));
            if let Some(sent) = b["commits"].as_array().and_then(|cs| cs.iter().find_map(|x| x["landing"]["sentence"].as_str())) {
                t.push_str(&format!(": {sent}"));
            }
        }
        line("behind", t);
    }
    let a = &s["ahead"];
    if s["private"].as_array().is_some_and(|p| p.iter().any(|x| x == "ahead")) {
        line("ahead", "private (its owner's)".into());
    } else if a.is_null() {
        line("ahead", "unknown".into());
    } else {
        let n = a["count"].as_i64().unwrap_or(0);
        let mut t = format!("{} ({})", plural(n, "commit"), plural(a["fileCount"].as_i64().unwrap_or(0), "file"));
        match &a["uncommitted"] {
            Value::Null => t.push_str("; uncommitted: unknown"),
            u => {
                let files = strings(&u["files"]);
                if !files.is_empty() {
                    t.push_str(&format!("; uncommitted: {}", some(&files, 4)));
                }
            }
        }
        line("ahead", t);
    }
    let f = &s["fits"];
    if s["private"].as_array().is_some_and(|p| p.iter().any(|x| x == "fits")) {
        line("fits", "private (its owner's)".into());
    } else if f.is_null() {
        line("fits", "unknown".into());
    } else if f["clean"] == true {
        line("fits", c.green("clean"));
    } else {
        let units: Vec<String> = f["units"]
            .as_array()
            .map(|us| {
                us.iter()
                    .map(|u| {
                        let mut names = strings(&u["symbols"]);
                        names.extend(strings(&u["names"]));
                        let lines: Vec<String> = u["lines"].as_array().map(|ls| ls.iter().filter_map(|l| Some(format!("{}-{}", l.get(0)?.as_i64()?, l.get(1)?.as_i64()?))).collect()).unwrap_or_default();
                        let mut t = st(u, "path");
                        if !lines.is_empty() {
                            t.push_str(&format!(" lines {}", lines.join(",")));
                        }
                        if !names.is_empty() {
                            t.push_str(&format!(" ({})", names.join(", ")));
                        }
                        t
                    })
                    .collect()
            })
            .unwrap_or_default();
        line("fits", format!("{}: {}", c.red("not clean"), some(&units, 4)));
    }
    let l = &s["landing"];
    let landing = match l["status"].as_str() {
        Some("in-progress") => format!("in progress, by {}", st(l, "by")),
        Some("landed") => format!("{} as {} by {}{}", c.green("landed"), short(&l["commit"]), l["by"].as_str().map(str::to_string).unwrap_or_else(|| st(&l["by"], "name")), l["at"].as_i64().map(|t| format!(", {}", crate::format::iso(t))).unwrap_or_default()),
        Some("rejected") => format!("{}: {}", c.red("rejected"), st(l, "sentence")),
        Some("deferred") => format!("deferred: {}", st(l, "sentence")),
        Some("partial") => format!("partly landed: {}", st(l, "sentence")),
        _ => "not started".into(),
    };
    line("landing", landing);
    let r = &s["lander"];
    let lander = match r["by"].as_str() {
        Some("mascc") => format!("mascc ({}), else the {}", st(r, "when"), st(r, "else")),
        Some("owner") => format!("the branch's owner: {}", st(r, "how")),
        Some(x) => format!("the {x}"),
        None => "unknown".into(),
    };
    line("lander", lander);
    let as_of = &s["asOf"];
    let when = match as_of["revision"].as_i64() {
        Some(r) if s["level"] != "outer" => format!("revision {r}"),
        _ => format!("refs fetched {}", as_of["fetchedAt"].as_i64().map(crate::format::iso).unwrap_or_else(|| "(never)".into())),
    };
    line("as of", when);
    let unknown = strings(&s["unknown"]);
    if !unknown.is_empty() {
        line("unknown", unknown.join(", "));
    }
    out
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [string("work"), string("level"), string("as"), flag("all"), flag("json")];
    let p = match parse_cli("state", args, &opts, USAGE, false) {
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 1 }),
        Cli::Run(p) => p,
    };
    let here = cwd();
    let Some(ctx) = resolve_context(&here) else {
        eprintln!("mascc state: not inside a git repository");
        return Ok(1);
    };
    let db = if ctx.is_enabled() { Some(open_store(&ctx.db_path)?) } else { None };
    let q = Query {
        work: p.str("work").map(str::to_string),
        all: p.flag("all"),
        level: p.str("level").map(str::to_string),
        reader: p.str("as").map(str::trim).filter(|u| !u.is_empty()).map(str::to_string).unwrap_or_else(mascc_stig_core::workspace::this_user),
        dir: Some(here),
    };
    let states = match query(db.as_ref(), &ctx, &q) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mascc state: {e}");
            return Ok(1);
        }
    };
    if p.flag("json") {
        let v = if q.all { Value::Array(states) } else { states.into_iter().next().unwrap_or(Value::Null) };
        println!("{}", stringify(&v));
        return Ok(0);
    }
    if states.is_empty() {
        println!("No open work.");
        return Ok(0);
    }
    let c = Colors::auto();
    let text: Vec<String> = states.iter().map(|s| text(&c, s)).collect();
    print!("{}", text.join("\n"));
    Ok(0)
}
