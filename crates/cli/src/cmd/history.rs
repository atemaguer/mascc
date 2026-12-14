//! mascc history: the offline anomaly checker over the recorded history.

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::context::{open_store, require_enabled};
use crate::format::{js_len, js_slice, js_to_number, kind_text, pad_end, plural, table, Colors, TableOpts};
use crate::git::{integration_target, rev_parse};
use mascc_stig_check::compat::judgement_text_default;
use mascc_stig_check::history::{analyze_history, boundary_doc, HistoryOptions, HistoryReport, HistoryRepo, BOUNDARY_POLICIES};
use mascc_stig_core::json::pretty;
use mascc_stig_store::{SqliteStore, Store};
use serde_json::Value;
use std::path::Path;

const USAGE: &str = include_str!("../../help/history.txt");

fn err(m: &str) -> crate::Result<i32> {
    eprintln!("mascc history: {m}");
    Ok(1)
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [
        string("txn-policy"),
        string("granularity"),
        flag("committed"),
        flag("compare"),
        string("policies"),
        string("reads"),
        string("max-cycles"),
        string("db"),
        flag("exit-code"),
        flag("json"),
    ];
    let p = match parse_cli("history", args, &opts, USAGE, false) {
        Cli::Exit(c) => return Ok(c),
        Cli::Run(p) => p,
    };
    let policy = p.str("txn-policy").unwrap_or("branch").to_string();
    if !BOUNDARY_POLICIES.contains(&policy.as_str()) {
        return err(&format!("unknown --txn-policy '{policy}' (expected {})", BOUNDARY_POLICIES.join(", ")));
    }
    let granularity = p.str("granularity").unwrap_or("file").to_string();
    if granularity != "file" && granularity != "range" {
        return err("--granularity must be file or range");
    }
    let reads = p.str("reads").unwrap_or("all").to_string();
    if reads != "all" && reads != "read-committed" && reads != "read-set" {
        return err("--reads must be all, read-committed or read-set");
    }
    let compare = p.flag("compare");
    let needs_repo = reads != "all" || policy == "checkpoint" || compare;
    let db_arg = p.str("db").map(String::from);
    let mut repo: Option<HistoryRepo> = None;
    let db: SqliteStore = match (&db_arg, needs_repo) {
        (Some(d), false) => open_store(Path::new(d))?,
        _ => {
            let Some((ctx, env_db)) = require_enabled()? else { return Ok(1) };
            let db = match &db_arg {
                Some(d) => {
                    drop(env_db);
                    open_store(Path::new(d))?
                }
                None => env_db,
            };
            let meta = db.get_meta("target")?;
            let target = integration_target(&ctx, None, meta.as_deref(), None);
            let tip = target.as_deref().and_then(|t| rev_parse(&ctx.repo.workspace_root, &format!("refs/heads/{t}")));
            if needs_repo {
                if tip.is_none() && (reads != "all" || policy == "checkpoint") {
                    return err(&format!("--reads {reads} / --txn-policy checkpoint need a target branch"));
                }
                if let Some(tip) = tip {
                    repo = Some(HistoryRepo { cwd: ctx.repo.workspace_root.to_string_lossy().into_owned(), target_tip: tip });
                }
                if let (Some(target), None) = (&target, &db_arg) {
                    mascc_stig_check::history::sync_lifecycle_in_tx(&db, &ctx, target, mascc_stig_core::clock::now_ms()).map_err(|e| crate::Error::Msg(e.to_string()))?;
                }
            }
            db
        }
    };
    let max_cycles = match p.str("max-cycles") {
        None | Some("") => 200,
        Some(s) => match js_to_number(s) {
            Some(n) if n.is_finite() && n >= 0.0 => n.ceil() as usize,
            Some(n) if n.is_infinite() && n > 0.0 => usize::MAX,
            Some(_) => 0,
            None => usize::MAX, // NaN: `cycles.length >= NaN` is never true
        },
    };
    let base = |policy: &str| HistoryOptions {
        policy: policy.into(),
        granularity: granularity.clone(),
        include_open: !p.flag("committed"),
        max_cycles,
        reads: reads.clone(),
        repo: repo.clone(),
    };
    let analyze = |o: &HistoryOptions| analyze_history(&db, o).map_err(|e| crate::Error::Msg(e.to_string()));
    let c = Colors::auto();
    if compare {
        let only: Option<Vec<String>> = p.str("policies").map(|s| s.split(',').map(|x| x.trim().to_string()).collect());
        let mut reports = vec![];
        for pol in BOUNDARY_POLICIES {
            if (*pol != "checkpoint" || repo.is_some()) && only.as_ref().is_none_or(|o| o.iter().any(|x| x == pol)) {
                reports.push(analyze(&base(pol))?);
            }
        }
        if p.flag("json") {
            out(&format!("{}\n", pretty(&Value::Array(reports.iter().map(|r| r.to_json()).collect()))));
        } else {
            out(&render_compare(&reports, &c));
        }
        return Ok(if p.flag("exit-code") && reports.iter().any(|r| r.verdict != "serializable") { 1 } else { 0 });
    }
    let report = analyze(&base(&policy))?;
    if p.flag("json") {
        out(&format!("{}\n", pretty(&report.to_json())));
    } else {
        out(&render(&report, &c));
    }
    Ok(if p.flag("exit-code") && report.verdict != "serializable" { 1 } else { 0 })
}

fn basename(p: &str) -> &str {
    p.trim_end_matches('/').rsplit('/').next().unwrap_or(p)
}

/// Friendly label for a transaction key.
fn label(r: &HistoryReport, key: &str) -> String {
    let t = r.transactions.iter().find(|x| x.key == key);
    let wt = t.and_then(|t| t.workspace.as_deref()).map(basename);
    // key.replace(/^[a-z-]+:/, '')
    let prefix = key.chars().take_while(|c| c.is_ascii_lowercase() || *c == '-').count();
    let id = if prefix > 0 && key[prefix..].starts_with(':') { &key[prefix + 1..] } else { key };
    if r.policy == "branch" {
        let branch = t.and_then(|t| t.branch.as_deref()).map(|b| format!("({b})")).unwrap_or_default();
        return format!("#{id}{}", wt.map(|w| format!(" {w}{branch}")).unwrap_or_default());
    }
    if r.policy == "head-epoch" {
        return format!("{}@{}", wt.unwrap_or("?"), js_slice(key.rsplit('|').next().unwrap_or(""), 7));
    }
    if js_len(id) > 20 {
        let u: Vec<u16> = id.encode_utf16().collect();
        format!("{}…{}", String::from_utf16_lossy(&u[..8]), String::from_utf16_lossy(&u[u.len() - 8..]))
    } else {
        id.to_string()
    }
}

fn verdict_text(v: &str) -> &'static str {
    match v {
        "serializable" => "serializable (no dependency cycles)",
        "snapshot-isolation" => "snapshot isolation, not serializable (write skew: G2 cycles only)",
        _ => "below snapshot isolation (G0 / G1c / G-single cycles present)",
    }
}

/// An interface as history prints it: never a whole definition.
fn clip_iface(s: Option<&str>) -> String {
    match s {
        None => "absent".into(),
        Some(s) if js_len(s) > 70 => format!("{}…", js_slice(s, 69)),
        Some(s) => s.into(),
    }
}

fn render(r: &HistoryReport, c: &Colors) -> String {
    let committed = r.transactions.iter().filter(|t| t.status == "committed").count() as i64;
    let n = r.transactions.len() as i64;
    let vc = |s: &str| match r.verdict {
        "serializable" => c.green(s),
        "snapshot-isolation" => c.yellow(s),
        _ => c.red(s),
    };
    let mut lines = vec![
        format!("history   policy {} ({}) · granularity {}", r.policy, boundary_doc(&r.policy), r.granularity),
        format!("          {} ({committed} committed, {} open)", plural(n, "transaction"), n - committed),
        format!("edges     write-write {} · write-read {} · read-write {}", r.edges.0, r.edges.1, r.edges.2),
        format!(
            "cycles    G0 {} · G1c {} · G-single {} · G2 {}{}",
            r.counts.g0,
            r.counts.g1c,
            r.counts.g_single,
            r.counts.g2,
            if r.truncated { c.yellow(" (truncated)") } else { String::new() }
        ),
    ];
    if let Some(rv) = &r.read_version {
        let nv = rv.violations.len();
        lines.push(format!(
            "read version   {} committed lines · {} uses of interfaces that changed concurrently · {nv} violation{} ({} dirty)",
            rv.lines_checked,
            rv.uses,
            if nv == 1 { "" } else { "s" },
            rv.violations.iter().filter(|x| x.dirty).count()
        ));
        for x in rv.violations.iter().take(10) {
            let body = match x.judgement.as_ref().filter(|j| !j.use_.is_empty()) {
                Some(j) => format!("({}) — {}", x.rests_on, judgement_text_default(j, &format!("target ({})", x.def_file))),
                None => format!(
                    "uses {} ({}) as read in {} {}; target has {}",
                    x.symbol,
                    x.def_file,
                    x.rests_on,
                    clip_iface(x.rest_iface.as_deref()),
                    clip_iface(x.target_iface.as_deref())
                ),
            };
            let text = format!("  {}: \"{}\" {body}", x.file, js_slice(&x.line, 60));
            lines.push(if x.severity == Some(mascc_stig_core::Severity::Medium) { c.yellow(&text) } else { c.red(&text) });
        }
    }
    if r.reads == "read-committed" {
        lines.push(format!(
            "reads     read-committed: {} dirty read{} through notices (G-SIa) · {} non-dependency edge{} dropped",
            r.dirty_reads,
            if r.dirty_reads == 1 { "" } else { "s" },
            r.dropped_edges,
            if r.dropped_edges == 1 { "" } else { "s" }
        ));
    }
    lines.push(format!("verdict   {}", vc(verdict_text(r.verdict))));
    for cy in r.cycles.iter().take(20) {
        let chain: String = cy.edges.iter().map(|e| format!("{} ─{}({})→ ", label(r, &e.from), kind_text(e.kind.as_str()), e.path)).collect::<String>() + &label(r, &cy.txns[0]);
        let cls = pad_end(cy.class, 8);
        let col = if cy.class == "G2" { c.yellow(&cls) } else { c.red(&cls) };
        lines.push(format!("  {col}  {chain}"));
    }
    if r.cycles.len() > 20 {
        lines.push(c.dim(&format!("  … {} more (use --json)", r.cycles.len() - 20)));
    }
    format!("{}\n", lines.join("\n"))
}

fn render_compare(reports: &[HistoryReport], c: &Colors) -> String {
    let rows: Vec<Vec<String>> = reports
        .iter()
        .map(|r| {
            vec![
                r.policy.clone(),
                r.transactions.len().to_string(),
                r.edges.0.to_string(),
                r.edges.1.to_string(),
                r.edges.2.to_string(),
                (r.counts.g0 + r.counts.g1c).to_string(),
                r.counts.g_single.to_string(),
                r.counts.g2.to_string(),
                r.verdict.to_string(),
            ]
        })
        .collect();
    let header = ["POLICY", "TXNS", "WRITE-WRITE", "WRITE-READ", "READ-WRITE", "G0/G1c", "G-SINGLE", "G2", "VERDICT"].iter().map(|s| s.to_string()).collect();
    format!(
        "{}\n{}\n",
        table(&rows, &TableOpts { header: Some(header), right_align: &[1, 2, 3, 4, 5, 6, 7], ..Default::default() }),
        c.dim("Same recorded history, re-sliced by each transaction boundary policy.")
    )
}
