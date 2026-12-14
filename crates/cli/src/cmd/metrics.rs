//! mascc metrics: per-transaction counters and a run summary.

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::context::{open_store, require_enabled};
use crate::format::{fmt_duration, iso, kind_text, since_option, table, to_fixed, workspace_label, Colors, TableOpts};
use mascc_stig_core::json::pretty;
use mascc_stig_store::metrics::{summarize, to_csv, txn_metrics, MetricsOptions, MetricsSummary, TxnMetrics};
use serde_json::json;
use std::path::Path;

const USAGE: &str = include_str!("../../help/metrics.txt");

fn fmt_num(n: Option<f64>) -> String {
    match n {
        None => "-".into(),
        Some(n) if n.fract() == 0.0 => mascc_stig_core::json::js_number(n),
        Some(n) => to_fixed(n, 2),
    }
}

fn summary_block(s: &MetricsSummary) -> String {
    let mut kinds = s.notices_by_kind.clone();
    kinds.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| crate::cmd::sessions::locale_compare(&a.0, &b.0)));
    let lines: Vec<(&str, String)> = vec![
        ("window", format!("{} .. {}", s.from.map(iso).unwrap_or_else(|| "all".into()), iso(s.to))),
        ("transactions", format!("{} (committed {}, aborted {}, open {})", s.transactions, s.committed, s.aborted, s.open)),
        (
            "landings",
            format!(
                "{} landed, {} rejected{}",
                s.landed,
                s.rejected_landings,
                s.reject_rate.map(|r| format!(" (reject rate {}%)", to_fixed(r * 100.0, 1))).unwrap_or_default()
            ),
        ),
        ("committed/hour", fmt_num(s.committed_per_hour)),
        ("median duration", s.median_txn_duration_ms.map(|d| fmt_duration(Some(d as f64))).unwrap_or_else(|| "-".into())),
        (
            "notices",
            format!(
                "{} queued, {} delivered{}",
                s.notices_queued,
                s.notices_delivered,
                if kinds.is_empty() { String::new() } else { format!(" ({})", kinds.iter().map(|(k, n)| format!("{} {n}", kind_text(k))).collect::<Vec<_>>().join(", ")) }
            ),
        ),
        ("median notice latency", s.median_notice_latency_ms.map(|d| fmt_duration(Some(d as f64))).unwrap_or_else(|| "-".into())),
        ("denied writes", s.denied_writes.to_string()),
        ("syncs", s.refreshes.to_string()),
    ];
    let w = lines.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    lines.iter().map(|(k, v)| format!("{:<width$} {v}", format!("{k}:"), width = w + 1)).collect::<Vec<_>>().join("\n")
}

fn txn_table(rows: &[TxnMetrics]) -> String {
    let c = Colors::auto();
    let header = ["TXN", "WORKSPACE", "STATUS", "DURATION", "CALLS", "R/W", "NOTICES D/R", "REFRESH", "LAND"].iter().map(|h| c.bold(h)).collect();
    let body: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let status = match r.status.as_str() {
                "open" => c.yellow(&r.status),
                "validating" => c.blue(&r.status),
                "committed" => c.green(&r.status),
                "aborted" => c.dim(&r.status),
                s => s.to_string(),
            };
            let land = match r.land_result.as_deref() {
                Some("landed") => c.green("landed"),
                Some("rejected") => c.red("rejected"),
                _ => "-".into(),
            };
            let dur = fmt_duration(r.duration_ms.map(|d| d as f64));
            vec![
                r.txn_id.to_string(),
                c.cyan(&workspace_label(Some(&r.workspace), r.branch.as_deref())),
                status,
                if dur.is_empty() { "-".into() } else { dur },
                r.calls.to_string(),
                format!("{}/{}", r.reads, r.writes),
                format!("{}/{}", r.notices_delivered, r.notices_received),
                r.refreshes.to_string(),
                land + &if r.land_attempts > 1 { c.dim(&format!(" ({} attempts)", r.land_attempts)) } else { String::new() },
            ]
        })
        .collect();
    table(&body, &TableOpts { header: Some(header), right_align: &[0, 3, 4, 5, 6, 7], ..Default::default() })
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let p = match parse_cli("metrics", args, &[string("since"), flag("json"), flag("csv"), string("db")], USAGE, false) {
        Cli::Exit(c) => return Ok(c),
        Cli::Run(p) => p,
    };
    let (json, csv) = (p.flag("json"), p.flag("csv"));
    let db_path = p.str("db");
    let usage = |m: &str| {
        eprintln!("mascc metrics: {m}");
        Ok(1)
    };
    if json && csv {
        return usage("--json and --csv are mutually exclusive");
    }
    if db_path == Some("") {
        return usage("--db needs a path");
    }
    let since = match since_option(p.str("since")) {
        Ok(s) => s,
        Err(e) => return usage(&e.0),
    };
    let db = match db_path {
        Some(path) => {
            // opening would silently create an empty database; a typo should fail instead
            if !Path::new(path).exists() {
                eprintln!("mascc metrics: no such database: {path}");
                return Ok(1);
            }
            open_store(Path::new(path))?
        }
        None => match require_enabled()? {
            Some((_, db)) => db,
            None => return Ok(1),
        },
    };
    let o = MetricsOptions { since, now: mascc_stig_core::clock::now_ms() };
    let rows = txn_metrics(&db, &o)?;
    let summary = summarize(&rows, &db, &o)?;
    if json {
        let v = json!({"summary": summary.to_json(), "transactions": rows.iter().map(|r| r.to_json()).collect::<Vec<_>>()});
        out(&format!("{}\n", pretty(&v)));
    } else if csv {
        out(&to_csv(&rows));
    } else {
        out(&format!("{}\n\n{}\n", summary_block(&summary), if rows.is_empty() { "no transactions".into() } else { txn_table(&rows) }));
    }
    Ok(0)
}
