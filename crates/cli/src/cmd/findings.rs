//! `mascc findings --task <key>` and `mascc findings --all [--attached]`: the warnings queued for a work, or for each
//! open work of the repository, as the warning objects of `MASCC_ANSWER=full` (spec/schemas/warning.json), with a
//! cursor (spec/cli.md `findings`, spec/schemas/findings.json). A host reads it between turns, from outside any hook,
//! to know when to wake an idle session. Reading it marks nothing delivered: the agent hears each warning at its next
//! hook, as without the feed.

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use mascc_stig_core::json::pretty;
use mascc_stig_core::workspace::ATTACHED;
use mascc_stig_core::TxnRow;
use mascc_stig_live::host::feed;
use mascc_stig_store::Store;
use serde_json::{json, Value};
use std::collections::HashMap;

const USAGE: &str = include_str!("../../help/findings.txt");

pub fn run(args: &[String]) -> crate::Result<i32> {
    let p = match parse_cli("findings", args, &[string("task"), flag("all"), flag("attached"), flag("hosts"), string("since"), string("repo"), flag("json")], USAGE, false) {
        Cli::Exit(c) => return Ok(c),
        Cli::Run(p) => p,
    };
    let (task, all) = (p.str("task"), p.flag("all"));
    if task.is_some() == all {
        eprint!("mascc findings: one of --task <key> or --all\n\n{USAGE}");
        return Ok(1);
    }
    if p.flag("attached") && !all {
        eprint!("mascc findings: --attached goes with --all\n\n{USAGE}");
        return Ok(1);
    }
    if p.flag("hosts") && !all {
        eprint!("mascc findings: --hosts goes with --all\n\n{USAGE}");
        return Ok(1);
    }
    let since = match p.str("since") {
        None => 0,
        Some(c) => match feed::parse_cursor(c) {
            Some(r) => r,
            None => {
                eprintln!("mascc findings: {c:?} is not a cursor of mascc findings (pass back the \"cursor\" it printed)");
                return Ok(1);
            }
        },
    };
    let Some((ctx, db)) = crate::context::require_enabled_for_host(p.str("repo"))? else { return Ok(1) };
    let upto = feed::revision(&db)?;
    // A cursor from after the store's revision is of another store (this one was made again): read from the start,
    // so that nothing is lost.
    let since = if since > upto { 0 } else { since };
    let works: Vec<TxnRow> = match task {
        Some(key) => crate::cmd::presence::txn_of_task(&db, key)?.into_iter().collect(),
        None => {
            let mut v = db.list_txns(Some("open"), None)?;
            v.retain(|t| !p.flag("attached") || t.workspace.kind == ATTACHED);
            v.sort_by_key(|t| t.id);
            v
        }
    };
    let ids: Vec<i64> = works.iter().map(|t| t.id).collect();
    let mut queued = feed::queued_rows(&db, &ids, since, upto)?;
    let gone = feed::gone_rows(&db, &ids, since, upto)?;
    let now = mascc_stig_core::clock::now_ms();
    let mut policies: HashMap<String, mascc_stig_core::Policy> = HashMap::new();
    let mut groups = vec![];
    for t in &works {
        let q = queued.remove(&t.id).unwrap_or_default();
        let g = gone.get(&t.id).map(Vec::as_slice).unwrap_or_default();
        if q.is_empty() && g.is_empty() {
            if task.is_some() {
                groups.push((t, feed::WorkFeed::default()));
            }
            continue;
        }
        let policy = match policies.get(&t.workspace.locator) {
            Some(p) => p,
            None => {
                let pol = mascc_stig_check::check::policy_for(&ctx, Some(&t.workspace.locator)).unwrap_or_else(|_| mascc_stig_core::policy::default_policy());
                policies.entry(t.workspace.locator.clone()).or_insert(pol)
            }
        };
        let f = feed::of_work(&db, &ctx, policy, t, q, g, now)?;
        if f.warnings.is_empty() && f.gone.is_empty() && task.is_none() {
            continue;
        }
        groups.push((t, f));
    }
    // `--hosts`: also the warnings other hosts' hooks delivered (their logs' `shown`), after the cursor.
    let elsewhere = if p.flag("hosts") { Some(feed::delivered_elsewhere(&db, &ctx, since, upto, now)?) } else { None };
    let cursor = feed::cursor(upto);
    if p.flag("json") {
        let v = match task {
            Some(key) => {
                let (txn, f) = match groups.pop() {
                    Some((t, f)) => (Some(t.id), f),
                    None => (None, feed::WorkFeed::default()),
                };
                json!({ "task": key, "txn_id": txn, "warnings": f.warnings, "gone": f.gone, "cursor": cursor })
            }
            None => {
                let mut v = json!({
                    "works": groups.iter().map(|(t, f)| json!({ "task": t.task_key, "txn_id": t.id, "warnings": f.warnings, "gone": f.gone })).collect::<Vec<_>>(),
                    "cursor": cursor,
                });
                if let Some(e) = &elsewhere {
                    v["deliveredElsewhere"] = json!(e);
                }
                v
            }
        };
        out(&format!("{}\n", pretty(&v)));
        return Ok(0);
    }
    let mut s = String::new();
    for (t, f) in &groups {
        let name = t.task_key.clone().unwrap_or_else(|| format!("txn #{}", t.id));
        for w in &f.warnings {
            s.push_str(&line(&name, w));
        }
    }
    if s.is_empty() {
        s.push_str("No warnings queued.\n");
    }
    if let Some(e) = &elsewhere {
        if e.is_empty() {
            s.push_str("No warnings delivered on other hosts.\n");
        } else {
            s.push_str("Delivered on other hosts:\n");
            for d in e {
                let st = |k: &str| d[k].as_str().unwrap_or("");
                let name = d["task"].as_str().or(d["work"].as_str()).unwrap_or("?");
                let what = if d["warning"].is_object() { line(name, &d["warning"]).trim_end().trim_end_matches(" ()").to_string() } else { format!("{name}: {}, {}", st("kind"), st("path")) };
                s.push_str(&format!("  {} at {}: {what} (session {})\n", st("host"), st("at"), st("session")));
            }
        }
    }
    s.push_str(&format!("cursor: {cursor}\n"));
    out(&s);
    Ok(0)
}

/// One line of text for a warning: `<work>: <severity>, <label>, <path>[:<lines>][, <other agent or task>] (<delivery>)`.
fn line(name: &str, w: &Value) -> String {
    let s = |k: &str| w[k].as_str().unwrap_or("");
    let at = match w["lines"].as_array().map(|l| (l[0].as_i64(), l[1].as_i64())) {
        Some((Some(a), Some(b))) if a == b => format!("{}:{a}", s("path")),
        Some((Some(a), Some(b))) => format!("{}:{a}-{b}", s("path")),
        _ => s("path").to_string(),
    };
    let other = w["other"]["agent"].as_str().or(w["other"]["task"].as_str()).map(|o| format!(", {o}")).unwrap_or_default();
    format!("{name}: {}, {}, {at}{other} ({})\n", s("severity"), s("label"), s("delivery"))
}
