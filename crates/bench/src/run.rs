//! The simulated sweep's runner: conditions × skew × seed → results.csv, runs.json and report.md, and
//! re-aggregation of saved runs (`--from`).
//!
//! ```text
//! mascc-bench sim [--seed 1] [--repeat 1] [--tasks 8] [--agents 4] [--skew 0,0.8,1.5] [--p-signature 0.3] [--reaction adapt]
//!                 [--conditions baseline,warn,check,ci,warn+check,leases] [--recovery redo,rebase,repair] [--recovery-cost 0.2]
//!                 [--max-recoveries 2] [--task-seconds 300] [--out bench/results/<ts>] [--keep] [--long-lived [--land-every 2]
//!                 [--session-every 3] [--no-rebase]] [--reads snapshot|read-committed|read-set] [--contention off|stall|stall+reserve]
//!                 [--landing whole|selective|maximal] [--read-version] [--profile mixed|hot [--sweeps 1] [--hot-share 0.75]]
//!                 [--funcs 4] [--test-seconds 0] [--coverage 1] [--trace <dir>] [--bin <mascc executable>]
//!                 [--delay 0,1,5 [--call-seconds 10]] [--workspaces worktree|clone|mixed|sandbox]
//!                 [--workload default|long|text|mixed [--features F] [--feature-modules K] [--disruptors D] [--revise P]]
//!                 [--relevance lines,symbol,…] [--refused]
//! mascc-bench sim --from <runs.json> [--recovery-cost 0.5] [--task-seconds 300] [--out <dir>]
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::Value;

use crate::sim::{
    conditions, simulate, Lifetime, Reaction, Recovery, RunConfig, RunResult, CONTENTIONS,
    DEFAULT_LIFETIME, MAX_RECOVERIES, RECOVERIES,
};
use crate::workload::{Profile, WorkloadParams, DEFAULT_FUNCS, DEFAULT_MODULES, DEFAULT_P_CALLER, DEFAULT_P_SIGNATURE, DEFAULT_TASKS};

/// A table cell: a number, a string, or null (`—`).
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    N(f64),
    S(String),
    Null,
}

impl From<f64> for Cell {
    fn from(n: f64) -> Cell {
        Cell::N(n)
    }
}

impl From<Option<f64>> for Cell {
    fn from(n: Option<f64>) -> Cell {
        n.map_or(Cell::Null, Cell::N)
    }
}

impl From<&str> for Cell {
    fn from(s: &str) -> Cell {
        Cell::S(s.into())
    }
}

/// `x.toFixed(digits)`: halves (exact binary ties) round away from zero, as JavaScript does.
pub fn to_fixed(x: f64, digits: usize) -> String {
    if !x.is_finite() {
        return mascc_stig_core::json::js_number(x).replace("null", if x.is_nan() { "NaN" } else if x > 0.0 { "Infinity" } else { "-Infinity" });
    }
    let scale = 10f64.powi(digits as i32);
    let y = x.abs() * scale;
    if y.fract() == 0.5 && (y / scale) == x.abs() {
        let r = (y.floor() + 1.0) / scale;
        return format!("{}{:.*}", if x < 0.0 { "-" } else { "" }, digits, r);
    }
    let s = format!("{x:.digits$}");
    // JavaScript writes -0.00 as 0.00 only for -0 itself; a small negative keeps its sign ("-0.00"), as Rust does.
    if x == 0.0 {
        return format!("{:.*}", digits, 0.0);
    }
    s
}

/// `fmt` of bench/run.ts: integers as they are, other numbers with 2 decimals, null as `—`.
pub fn fmt(c: &Cell) -> String {
    match c {
        Cell::N(n) if n.is_finite() && n.fract() == 0.0 => mascc_stig_core::json::js_number(*n),
        Cell::N(n) => to_fixed(*n, 2),
        Cell::S(s) => s.clone(),
        Cell::Null => "—".into(),
    }
}

/// One row: the columns by name.
#[derive(Debug, Clone, Default)]
pub struct Row(pub Vec<(&'static str, Cell)>);

impl Row {
    pub fn get(&self, key: &str) -> Cell {
        self.0.iter().find(|(k, _)| *k == key).map_or(Cell::S("undefined".into()), |(_, v)| v.clone())
    }
    fn put(&mut self, key: &'static str, v: impl Into<Cell>) {
        self.0.push((key, v.into()));
    }
}

const COLUMNS: &[&str] = &[
    "condition", "recovery", "skew", "runs", "tasks", "integrated", "correct", "broken", "conflicts", "rejections", "rejected", "subsumed", "retries",
    "redos", "inPlace", "degraded", "work", "noticesDelivered", "denies", "hookMsPerCall", "integrationMs", "wallMs", "usefulPerSec", "finalGreenRate",
    "committedSerializableRate", "projectedPerHour", "batchPerHour", "landings", "syncs", "syncConflicts", "committedSerializablePerReadRate", "dirtyReads",
    "deferrals", "stallWork", "waitBreaks", "slotBorrows", "reservations", "partials", "keptByPartial",
    "readVersionViolations", "readVersionViolationsCheckpoint", "brokenChecked", "brokenFlagged", "brokenPassedVisible",
];

/// Agent work per task, in task units.
pub fn task_work(r: &RunResult, recovery_cost: f64) -> Vec<f64> {
    let mut work = vec![1.0; r.tasks];
    for rec in &r.recoveries {
        let w = if rec.strategy == Recovery::Redo { 1.0 } else { recovery_cost * rec.share.unwrap_or(1.0) + if rec.degraded { 1.0 } else { 0.0 } };
        if let Some(x) = work.get_mut(rec.task) {
            *x += w;
        }
    }
    work
}

/// Agent time spent waiting for deferred landings, in task units.
pub fn stall_work(r: &RunResult, recovery_cost: f64) -> f64 {
    if r.stall_steps == 0 || r.steps == 0 {
        return 0.0;
    }
    let total: f64 = task_work(r, recovery_cost).iter().fold(0.0, |s, w| s + w);
    (r.stall_steps as f64 / r.agents as f64) * (total / r.steps as f64)
}

/// Projected correct integrations per hour: steady state and this batch.
pub fn projected(r: &RunResult, task_seconds: f64, recovery_cost: f64) -> (f64, f64) {
    let work = task_work(r, recovery_cost);
    let stall = stall_work(r, recovery_cost);
    let agents = r.agents as f64;
    let overhead = r.integration_ms / 1000.0 + r.hook_ms / 1000.0 / agents;
    let mut free = vec![0.0; r.agents];
    for w in &work {
        let min = free.iter().cloned().fold(f64::INFINITY, f64::min);
        let i = free.iter().position(|x| *x == min).unwrap_or(0);
        free[i] += w;
    }
    let total = work.iter().fold(0.0, |s, w| s + w) + stall;
    let max_free = free.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let correct = r.correct as f64;
    (
        correct / (((total / agents) * task_seconds + overhead) / 3600.0),
        correct / (((max_free + stall / agents) * task_seconds + overhead) / 3600.0),
    )
}

fn group_key(r: &RunResult) -> String {
    let delay = r.delay_s.map(|d| format!("|{}", mascc_stig_core::json::js_number(d))).unwrap_or_default();
    let kind = r.workspaces.as_deref().filter(|w| *w != "worktree").map(|w| format!("|{w}")).unwrap_or_default();
    let relevance = r.relevance.as_deref().map(|m| format!("|relevance {m}")).unwrap_or_default();
    let workload = r.workload.as_deref().map(|w| format!("|{w}")).unwrap_or_default();
    format!("{}|{}|{}{delay}{kind}{relevance}{workload}", r.condition, r.recovery.as_str(), mascc_stig_core::json::js_number(r.skew))
}

fn groups(results: &[RunResult], only: impl Fn(&RunResult) -> bool) -> Vec<Vec<&RunResult>> {
    let mut order: Vec<String> = Vec::new();
    let mut by: BTreeMap<String, Vec<&RunResult>> = BTreeMap::new();
    for r in results.iter().filter(|r| only(r)) {
        let k = group_key(r);
        if !by.contains_key(&k) {
            order.push(k.clone());
        }
        by.entry(k).or_default().push(r);
    }
    order.into_iter().map(|k| by.remove(&k).unwrap_or_default()).collect()
}

fn mean(rs: &[&RunResult], f: impl Fn(&RunResult) -> f64) -> f64 {
    rs.iter().fold(0.0, |s, r| s + f(r)) / rs.len() as f64
}

pub fn aggregate(results: &[RunResult], task_seconds: f64, recovery_cost: f64) -> Vec<Row> {
    groups(results, |_| true)
        .into_iter()
        .map(|rs| {
            let gated: Vec<&&RunResult> = rs.iter().filter(|r| r.committed_verdict.is_some()).collect();
            let g = gated.len() as f64;
            let r0 = rs[0];
            let mut row = Row::default();
            let m = |f: &dyn Fn(&RunResult) -> f64| mean(&rs, f);
            row.put("condition", r0.condition.as_str());
            row.put("recovery", r0.recovery.as_str());
            row.put("skew", r0.skew);
            row.put("delayS", r0.delay_s);
            row.put("workspaces", r0.workspaces.as_deref().unwrap_or("worktree"));
            row.put("relevance", r0.relevance.as_deref().map_or(Cell::Null, Cell::from));
            row.put("workload", r0.workload.as_deref().unwrap_or("default"));
            row.put("runs", rs.len() as f64);
            row.put("tasks", m(&|r| r.tasks as f64));
            row.put("integrated", m(&|r| r.integrated as f64));
            row.put("correct", m(&|r| r.correct as f64));
            row.put("broken", m(&|r| r.broken as f64));
            row.put("conflicts", m(&|r| r.conflicts as f64));
            row.put("rejections", m(&|r| r.rejections as f64));
            row.put("rejected", m(&|r| r.rejected as f64));
            row.put("subsumed", m(&|r| r.subsumed as f64));
            row.put("retries", m(&|r| r.retries as f64));
            row.put("redos", m(&|r| r.recoveries.iter().filter(|x| x.strategy == Recovery::Redo || x.degraded).count() as f64));
            row.put("inPlace", m(&|r| r.recoveries.iter().filter(|x| x.strategy != Recovery::Redo).count() as f64));
            row.put("degraded", m(&|r| r.recoveries.iter().filter(|x| x.degraded).count() as f64));
            row.put("work", m(&|r| task_work(r, recovery_cost).iter().fold(0.0, |s, w| s + w)));
            row.put("noticesDelivered", m(&|r| r.notices_delivered as f64));
            row.put("denies", m(&|r| r.denies as f64));
            row.put("hookMsPerCall", m(&|r| r.hook_ms / (r.hook_calls.max(1) as f64)));
            row.put("integrationMs", m(&|r| r.integration_ms));
            row.put("wallMs", m(&|r| r.wall_ms));
            row.put("usefulPerSec", m(&|r| r.useful_per_sec));
            row.put("finalGreenRate", m(&|r| if r.final_green { 1.0 } else { 0.0 }));
            row.put(
                "committedSerializableRate",
                (g > 0.0).then(|| gated.iter().filter(|r| r.committed_verdict.as_deref() == Some("serializable")).count() as f64 / g),
            );
            row.put("projectedPerHour", m(&|r| projected(r, task_seconds, recovery_cost).0));
            row.put("batchPerHour", m(&|r| projected(r, task_seconds, recovery_cost).1));
            row.put("landings", m(&|r| r.landings as f64));
            row.put("syncs", m(&|r| r.syncs as f64));
            row.put("syncConflicts", m(&|r| r.sync_conflicts as f64));
            row.put(
                "committedSerializablePerReadRate",
                gated.iter().any(|r| r.committed_verdict_read_committed.as_deref().is_some_and(|v| !v.is_empty())).then(|| {
                    gated.iter().filter(|r| r.committed_verdict_read_committed.as_deref() == Some("serializable")).count() as f64 / g
                }),
            );
            row.put("dirtyReads", m(&|r| r.dirty_reads));
            row.put("deferrals", m(&|r| r.deferrals as f64));
            row.put("stallWork", m(&|r| stall_work(r, recovery_cost)));
            row.put("waitBreaks", m(&|r| r.wait_breaks as f64));
            row.put("slotBorrows", m(&|r| r.slot_borrows as f64));
            row.put("partials", m(&|r| r.partials as f64));
            row.put("keptByPartial", m(&|r| r.kept_by_partial as f64));
            row.put("readVersionViolations", m(&|r| r.read_version_violations as f64));
            row.put("readVersionViolationsCheckpoint", m(&|r| r.read_version_violations_checkpoint as f64));
            row.put("brokenChecked", m(&|r| r.broken_checked as f64));
            row.put("brokenFlagged", m(&|r| r.broken_flagged as f64));
            row.put("brokenPassedVisible", m(&|r| r.broken_passed_visible as f64));
            row.put("reservations", m(&|r| r.reservations as f64));
            row
        })
        .collect()
}

/// One boundary policy's view of the same runs, averaged.
pub fn aggregate_boundaries(results: &[RunResult]) -> Vec<Row> {
    let mut out = Vec::new();
    for rs in groups(results, |r| r.boundaries.is_some()) {
        let mut policies: Vec<String> = Vec::new();
        for r in &rs {
            for b in &r.boundaries.as_ref().expect("boundaries").attempted {
                if !policies.contains(&b.policy) {
                    policies.push(b.policy.clone());
                }
            }
        }
        for policy in policies {
            let pick = |f: &dyn Fn(&crate::sim::Boundaries) -> Option<&Vec<crate::sim::BoundaryStats>>| {
                rs.iter().filter_map(|r| f(r.boundaries.as_ref().expect("boundaries"))?.iter().find(|b| b.policy == policy).cloned()).collect::<Vec<_>>()
            };
            let at = pick(&|b| Some(&b.attempted));
            let co = pick(&|b| Some(&b.committed));
            let pr = pick(&|b| b.committed_per_read.as_ref());
            let m = |xs: &[crate::sim::BoundaryStats], f: &dyn Fn(&crate::sim::BoundaryStats) -> f64| {
                if xs.is_empty() {
                    0.0
                } else {
                    xs.iter().fold(0.0, |s, x| s + f(x)) / xs.len() as f64
                }
            };
            let r0 = rs[0];
            let mut row = Row::default();
            row.put("condition", r0.condition.as_str());
            row.put("recovery", r0.recovery.as_str());
            row.put("skew", r0.skew);
            row.put("policy", policy.as_str());
            row.put("runs", rs.len() as f64);
            row.put("transactions", m(&at, &|b| b.transactions));
            row.put("callsPerTxn", m(&at, &|b| b.calls_per_txn));
            row.put("belowSI", m(&at, &|b| b.g0 + b.g1c + b.g_single));
            row.put("G2", m(&at, &|b| b.g2));
            row.put("committedBelowSI", m(&co, &|b| b.g0 + b.g1c + b.g_single));
            row.put("committedG2", m(&co, &|b| b.g2));
            row.put("committedSerializableRate", m(&co, &|b| if b.verdict == "serializable" { 1.0 } else { 0.0 }));
            row.put("committedBelowSIPerRead", m(&pr, &|b| b.g0 + b.g1c + b.g_single + b.dirty_reads.unwrap_or(0.0)));
            row.put("committedSerializablePerReadRate", m(&pr, &|b| if b.verdict == "serializable" { 1.0 } else { 0.0 }));
            out.push(row);
        }
    }
    out
}

fn table(show: &[&str], rows: &[Row]) -> Vec<String> {
    let mut lines = vec![format!("| {} |", show.join(" | ")), format!("| {} |", show.iter().map(|_| "---").collect::<Vec<_>>().join(" | "))];
    lines.extend(rows.iter().map(|r| format!("| {} |", show.iter().map(|c| fmt(&r.get(c))).collect::<Vec<_>>().join(" | "))));
    lines
}

pub fn boundary_markdown(rows: &[Row]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let show = [
        "condition", "recovery", "skew", "policy", "transactions", "callsPerTxn", "belowSI", "G2", "committedBelowSI", "committedG2",
        "committedSerializableRate", "committedBelowSIPerRead", "committedSerializablePerReadRate",
    ];
    let mut lines = vec![
        String::new(),
        "## Boundary policies".into(),
        String::new(),
        "The same recorded history of each run, grouped into transactions by each boundary policy (`mascc history --compare --granularity range`). *belowSI* = G0 + G1c + G-single cycles; *committed…* = over committed work only; *…PerRead* = with `--reads per-read` (dependency reads only, plus dirty reads through notices).".into(),
        String::new(),
    ];
    lines.extend(table(&show, rows));
    lines.push(String::new());
    lines.join("\n")
}

/// Whether a row's agents worked in clones (`--workspaces clone|mixed`).
fn has_clones(r: &Row) -> bool {
    matches!(r.get("workspaces"), Cell::S(w) if w != "worktree")
}

pub fn to_csv(rows: &[Row]) -> String {
    let mut cols: Vec<&str> = COLUMNS.to_vec();
    // --delay: a column only when the runs have one.
    if rows.iter().any(|r| r.get("delayS") != Cell::Null && r.get("delayS") != Cell::S("undefined".into())) {
        cols.push("delayS");
    }
    // --workspaces: a column only when some run's agents were not in worktrees.
    if rows.iter().any(has_clones) {
        cols.push("workspaces");
    }
    // --relevance and --workload: columns only when some run set them.
    if rows.iter().any(|r| matches!(r.get("relevance"), Cell::S(m) if m != "undefined")) {
        cols.push("relevance");
    }
    if rows.iter().any(|r| matches!(r.get("workload"), Cell::S(w) if w != "default" && w != "undefined")) {
        cols.push("workload");
    }
    let mut lines = vec![cols.join(",")];
    lines.extend(rows.iter().map(|r| cols.iter().map(|c| fmt(&r.get(c))).collect::<Vec<_>>().join(",")));
    format!("{}\n", lines.join("\n"))
}

/// The simulated "value against delay" table (`--delay`): per condition (and recovery, skew) and delay.
pub fn delay_markdown(results: &[RunResult], task_seconds: f64, recovery_cost: f64) -> String {
    use crate::live_report::{delay_row, DelayRun};
    if !results.iter().any(|r| r.delay_s.is_some()) {
        return String::new();
    }
    let rows: Vec<crate::live_report::Row> = groups(results, |r| r.delay_s.is_some())
        .into_iter()
        .map(|rs| {
            let r0 = rs[0];
            let runs: Vec<DelayRun> = rs
                .iter()
                .map(|r| {
                    let exposed = r.exposed.unwrap_or(0) as f64;
                    let aware = r.aware_s.as_ref().map_or(0, Vec::len) as f64;
                    let work: f64 = task_work(r, recovery_cost).iter().sum();
                    DelayRun {
                        awareness_s: r.aware_s.clone().unwrap_or_default(),
                        aware: Some((aware, exposed)),
                        adapted: Some((r.adapted.unwrap_or(0) as f64, exposed)),
                        wasted_runs: Some(r.recoveries.iter().filter(|x| x.strategy == Recovery::Redo || x.degraded).count() as f64),
                        wasted_s: Some((work - r.tasks as f64) * task_seconds),
                        rejections: r.rejections as f64,
                        would_pass: None,
                        broken: r.broken as f64,
                        until_all_correct_s: r.until_all_correct_s,
                    }
                })
                .collect();
            let mut name = r0.condition.clone();
            if results.iter().any(|x| x.recovery != r0.recovery) {
                name = format!("{name} ({})", r0.recovery.as_str());
            }
            if results.iter().any(|x| x.skew != r0.skew) {
                name = format!("{name}, skew {}", mascc_stig_core::json::js_number(r0.skew));
            }
            delay_row(&name, r0.delay_s.unwrap_or(0.0), &runs)
        })
        .collect();
    let mut rows = rows;
    // Condition by condition, delays ascending (the sweep runs the delays inside each skew and seed).
    let order: Vec<String> = {
        let mut o: Vec<String> = Vec::new();
        for r in &rows {
            let c = r.get("condition").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !o.contains(&c) {
                o.push(c);
            }
        }
        o
    };
    rows.sort_by(|a, b| {
        let ka = order.iter().position(|c| Some(c.as_str()) == a.get("condition").and_then(|v| v.as_str()));
        let kb = order.iter().position(|c| Some(c.as_str()) == b.get("condition").and_then(|v| v.as_str()));
        ka.cmp(&kb).then(a["delayS"].as_f64().partial_cmp(&b["delayS"].as_f64()).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut lines = vec![String::new(), "## Value against delay".to_string(), String::new()];
    lines.extend(crate::live_report::delay_markdown(&rows, true).into_iter().skip(2));
    lines.join("\n")
}

/// The simulated "relevance" table (`--relevance`, or a workload of features and disruptors): per condition (and
/// recovery, skew, delay, workload) and mode.
pub fn relevance_markdown(results: &[RunResult], task_seconds: f64, recovery_cost: f64) -> String {
    use crate::live_report::{relevance_row, RelevanceRun};
    if !results
        .iter()
        .any(|r| r.relevance.is_some() || r.pairs.is_some())
    {
        return String::new();
    }
    let rows: Vec<crate::live_report::Row> = groups(results, |_| true)
        .into_iter()
        .map(|rs| {
            let r0 = rs[0];
            let runs: Vec<RelevanceRun> = rs
                .iter()
                .map(|r| {
                    let features: Vec<String> = r
                        .pairs
                        .iter()
                        .flatten()
                        .map(|p| p.feature.to_string())
                        .collect();
                    let counts = r.warnings_by_task.as_ref();
                    let work: f64 = task_work(r, recovery_cost).iter().sum();
                    let disruptor_first: Vec<&crate::sim::PairRec> = r
                        .pairs
                        .iter()
                        .flatten()
                        .filter(|p| p.order.as_deref() == Some("disruptor-first"))
                        .collect();
                    RelevanceRun {
                        tasks: r.tasks as f64,
                        warnings: Some(r.notices_delivered as f64),
                        noise: counts.filter(|_| r.pairs.is_some()).map(|c| {
                            c.iter()
                                .filter(|(t, _)| !features.contains(t))
                                .map(|(_, n)| *n as f64)
                                .sum()
                        }),
                        chars: r
                            .warning_chars_by_task
                            .as_ref()
                            .map(|c| c.values().map(|n| *n as f64).sum()),
                        adapted: r.pairs.as_ref().map(|_| {
                            (
                                disruptor_first
                                    .iter()
                                    .filter(|p| p.adapted == Some(true))
                                    .count() as f64,
                                disruptor_first.len() as f64,
                            )
                        }),
                        wasted_runs: Some(
                            r.recoveries
                                .iter()
                                .filter(|x| x.strategy == Recovery::Redo || x.degraded)
                                .count() as f64,
                        ),
                        wasted_s: Some((work - r.tasks as f64) * task_seconds),
                        rejections: r.rejections as f64,
                        would_pass: r
                            .rejections_probed
                            .map(|p| (r.rejections_would_pass.unwrap_or(0) as f64, p as f64)),
                        broken: r.broken as f64,
                        all_correct: Some(r.final_green && r.correct as usize >= r.tasks),
                        cost: Some(work),
                    }
                })
                .collect();
            let mut name = r0.condition.clone();
            if results.iter().any(|x| x.recovery != r0.recovery) {
                name = format!("{name} ({})", r0.recovery.as_str());
            }
            if results.iter().any(|x| x.skew != r0.skew) {
                name = format!("{name}, skew {}", mascc_stig_core::json::js_number(r0.skew));
            }
            if results.iter().any(|x| x.delay_s != r0.delay_s) {
                name = format!(
                    "{name}, delay {} s",
                    mascc_stig_core::json::js_number(r0.delay_s.unwrap_or(0.0))
                );
            }
            if results.iter().any(|x| x.workload != r0.workload) {
                name = format!("{name}, {}", r0.workload.as_deref().unwrap_or("default"));
            }
            relevance_row(&name, r0.relevance.as_deref().unwrap_or("default"), &runs)
        })
        .collect();
    let mut lines = vec![String::new(), "## Relevance".to_string(), String::new()];
    lines.extend(
        crate::live_report::relevance_markdown(&rows, true)
            .into_iter()
            .skip(2),
    );
    lines.join("\n")
}

pub fn to_markdown(rows: &[Row], meta: &[(String, String)]) -> String {
    let show = [
        "condition", "recovery", "skew", "integrated", "correct", "broken", "brokenPassedVisible", "conflicts", "rejections", "rejected", "subsumed", "redos",
        "inPlace", "degraded", "work", "deferrals", "stallWork", "reservations", "noticesDelivered", "denies", "hookMsPerCall", "wallMs", "usefulPerSec",
        "projectedPerHour", "batchPerHour", "committedSerializableRate", "committedSerializablePerReadRate", "dirtyReads",
    ];
    let mut show: Vec<&str> = show.to_vec();
    if rows.iter().any(|r| r.get("delayS") != Cell::Null && r.get("delayS") != Cell::S("undefined".into())) {
        show.insert(3, "delayS");
    }
    if rows.iter().any(has_clones) {
        show.insert(3, "workspaces");
    }
    if rows.iter().any(|r| matches!(r.get("relevance"), Cell::S(m) if m != "undefined")) {
        show.insert(3, "relevance");
    }
    let mut lines = vec![
        "# mascc benchmark (deterministic replay)".to_string(),
        String::new(),
        meta.iter().map(|(k, v)| format!("- **{k}**: {v}")).collect::<Vec<_>>().join("\n"),
        String::new(),
    ];
    lines.extend(table(&show, rows));
    lines.extend([
        String::new(),
        "*correct* = integrations after which the hidden oracle (every function's test, outside the repository) passes on main; *broken* = integrated but the oracle fails (write skew".into(),
        "or a bad merge), reverted so later integrations are measured independently; *brokenPassedVisible* = broken ones the visible suite (tests/, --coverage) still passed; *usefulPerSec* = correct / wall-clock seconds".into(),
        "(harness ground-truth runs excluded); *conflicts* / *rejections* = textual-conflict / landing-check rejection events, including recovered ones; *rejected* = tasks given up after all recoveries; *subsumed* = tasks whose rebased change was already on main (not counted correct);".into(),
        "*redos* / *inPlace* / *degraded* = recoveries by redo / by rebase or repair / rebases or repairs that fell back to a redo; *work* = agent work in task units (a redo costs 1, a rebase or repair recovery-cost);".into(),
        "*projectedPerHour* = correct per hour if each task took task-seconds of agent time, with the work shared evenly across agents (steady state) and integration serialized; *batchPerHour* = the same for this batch, list-scheduling each task's chain of attempts onto one agent.".into(),
        "*committedSerializableRate*: share of runs whose committed history `mascc history --committed` finds serializable.".into(),
        "*deferrals* = deferred landings (contention management); *stallWork* = agent time spent waiting for them, in task units, charged in both projections; *reservations* = rejections that granted or extended a starvation reservation.".into(),
    ]);
    format!("{}\n", lines.join("\n"))
}

pub fn print_table(rows: &[Row]) -> String {
    let show = [
        "condition", "recovery", "skew", "correct", "broken", "conflicts", "rejections", "rejected", "subsumed", "redos", "inPlace", "degraded",
        "hookMsPerCall", "projectedPerHour", "batchPerHour",
    ];
    let mut cells: Vec<Vec<String>> = vec![show.iter().map(|s| s.to_string()).collect()];
    cells.extend(rows.iter().map(|r| show.iter().map(|c| fmt(&r.get(c))).collect()));
    let w: Vec<usize> = (0..show.len()).map(|i| cells.iter().map(|row| row[i].chars().count()).max().unwrap_or(0)).collect();
    let lines: Vec<String> = cells
        .iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(i, c)| if i < 2 { format!("{c:<width$}", width = w[i]) } else { format!("{c:>width$}", width = w[i]) })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect();
    format!("{}\n", lines.join("\n"))
}

/// Saved runs (a runs.json of the sim).
pub fn read_runs(file: &Path) -> Result<Vec<RunResult>, String> {
    let text = fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let runs: Vec<Value> = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", file.display()))?;
    runs.into_iter().map(|r| serde_json::from_value(r).map_err(|e| format!("{}: {e}", file.display()))).collect()
}

const STRING_OPTS: &[(&str, &str)] = &[
    ("seed", "1"),
    ("repeat", "1"),
    ("tasks", "8"),
    ("agents", "4"),
    ("modules", "4"),
    ("skew", "0,0.8,1.5"),
    ("p-signature", "0.3"),
    ("p-caller", "0.4"),
    ("reaction", "adapt"),
    ("conditions", "baseline,warn,check,ci,warn+check,leases"),
    ("out", ""),
    ("trace", ""),
    ("bin", ""),
    ("task-seconds", "300"),
    ("recovery", "redo"),
    ("recovery-cost", "0.2"),
    ("max-recoveries", "2"),
    ("from", ""),
    ("land-every", "2"),
    ("session-every", "3"),
    ("reads", "snapshot"),
    ("contention", "off"),
    ("landing", "whole"),
    ("profile", "mixed"),
    ("sweeps", "1"),
    ("hot-share", "0.75"),
    ("funcs", "4"),
    ("test-seconds", "0"),
    ("coverage", "1"),
    ("delay", ""),
    ("call-seconds", "10"),
    ("workspaces", "worktree"),
    ("workload", "default"),
    ("features", ""),
    ("feature-modules", ""),
    ("disruptors", ""),
    ("revise", "0"),
    ("relevance", ""),
    ("people", "2"),
    ("inner", "warn+check"),
    ("fetch-every", "10"),
    ("push-every", "0"),
    ("max-outer", "3"),
];
const BOOL_OPTS: &[&str] = &["keep", "long-lived", "no-rebase", "read-version", "refused"];

/// node:util parseArgs (strict) over the options above: values given, and booleans set.
struct Args {
    values: BTreeMap<String, String>,
    flags: Vec<String>,
}

impl Args {
    fn parse(args: &[String]) -> Result<Args, String> {
        let mut values = BTreeMap::new();
        let mut flags = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            let Some(body) = a.strip_prefix("--") else { return Err(format!("Unexpected argument '{a}'. This command does not take positional arguments")) };
            let (name, inline) = match body.split_once('=') {
                Some((n, v)) => (n.to_string(), Some(v.to_string())),
                None => (body.to_string(), None),
            };
            if BOOL_OPTS.contains(&name.as_str()) {
                if inline.is_some() {
                    return Err(format!("Option '--{name}' does not take an argument"));
                }
                flags.push(name);
            } else if STRING_OPTS.iter().any(|(k, _)| *k == name) {
                let v = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        args.get(i).cloned().ok_or_else(|| format!("Option '--{name} <value>' argument missing"))?
                    }
                };
                values.insert(name, v);
            } else {
                return Err(format!("Unknown option '--{name}'"));
            }
            i += 1;
        }
        Ok(Args { values, flags })
    }

    fn get(&self, name: &str) -> String {
        self.values.get(name).cloned().unwrap_or_else(|| STRING_OPTS.iter().find(|(k, _)| *k == name).map(|(_, d)| d.to_string()).unwrap_or_default())
    }

    fn given(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }

    fn num(&self, name: &str) -> f64 {
        js_number_of(&self.get(name))
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }
}

/// JavaScript's `Number(s)` for the values a command line gives.
pub fn js_number_of(s: &str) -> f64 {
    let t = s.trim();
    if t.is_empty() {
        return 0.0;
    }
    t.parse::<f64>().ok().filter(|_| !t.contains(['i', 'n', 'N', 'I']) || t == "Infinity" || t == "-Infinity").unwrap_or(f64::NAN)
}

fn write_file(p: &Path, content: &str) -> Result<(), String> {
    fs::write(p, content).map_err(|e| format!("{}: {e}", p.display()))
}

/// The values `--reads` takes (spec/policy.md `landing.reads`).
pub const READS: &[&str] = &["snapshot", "read-committed", "read-set"];

/// Fails if `--reads` is given a value not in [`READS`].
pub fn check_reads(args: &[String]) -> Result<(), String> {
    for (i, a) in args.iter().enumerate() {
        let (flag, inline) = a.split_once('=').map_or((a.as_str(), None), |(f, v)| (f, Some(v)));
        if flag == "--reads" {
            if let Some(v) = inline.or(args.get(i + 1).map(String::as_str)) {
                if !READS.contains(&v) {
                    return Err(format!("--reads must be {}, got '{v}'", READS.join(", ")));
                }
            }
        }
    }
    Ok(())
}

/// `mascc-bench sim …`.
pub fn main(argv: &[String]) -> Result<(), String> {
    check_reads(argv)?;
    let args = Args::parse(argv)?;
    if args.get("workload") == "branches" {
        return crate::branches::sim_main(&|k| args.given(k), args.flag("keep"));
    }
    debug_assert_eq!(DEFAULT_TASKS, 8);
    debug_assert_eq!((DEFAULT_MODULES, DEFAULT_FUNCS), (4, 4));
    debug_assert_eq!((DEFAULT_P_SIGNATURE, DEFAULT_P_CALLER, MAX_RECOVERIES), (0.3, 0.4, 2));
    let lifetime: Option<Lifetime> = args.flag("long-lived").then(|| Lifetime {
        land_every: args.num("land-every") as usize,
        session_every: args.num("session-every") as usize,
        sync: !args.flag("no-rebase"),
    });
    let _ = DEFAULT_LIFETIME;
    if let Some(from) = args.given("from") {
        let saved = read_runs(Path::new(&from))?;
        let rows = aggregate(&saved, args.num("task-seconds"), args.num("recovery-cost"));
        print!("{}", print_table(&rows));
        if let Some(out) = args.given("out") {
            fs::create_dir_all(&out).map_err(|e| format!("{out}: {e}"))?;
            let meta = vec![
                ("from".to_string(), from.clone()),
                ("task-seconds (projection)".into(), args.get("task-seconds")),
                ("recovery-cost (projection)".into(), args.get("recovery-cost")),
            ];
            write_file(&Path::new(&out).join("results.csv"), &to_csv(&rows))?;
            let delay_md = delay_markdown(&saved, args.num("task-seconds"), args.num("recovery-cost"));
            let relevance_md = relevance_markdown(&saved, args.num("task-seconds"), args.num("recovery-cost"));
            write_file(&Path::new(&out).join("report.md"), &(to_markdown(&rows, &meta) + &delay_md + &relevance_md + &boundary_markdown(&aggregate_boundaries(&saved))))?;
        }
        return Ok(());
    }
    let mut all = conditions();
    all.push(crate::sim::warn_sync());
    let conds = args
        .get("conditions")
        .split(',')
        .map(|c| {
            let c = c.trim();
            all.iter()
                .find(|x| x.name == c)
                .cloned()
                .ok_or_else(|| format!("unknown condition '{c}' (known: {})", all.iter().map(|x| x.name.as_str()).collect::<Vec<_>>().join(", ")))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let recoveries = args
        .get("recovery")
        .split(',')
        .map(|x| Recovery::parse(x.trim()).ok_or_else(|| format!("unknown recovery '{x}' (known: {})", RECOVERIES.join(", "))))
        .collect::<Result<Vec<_>, String>>()?;
    let contention = args.get("contention");
    if !CONTENTIONS.contains(&contention.as_str()) {
        return Err(format!("unknown --contention '{contention}' (known: {})", CONTENTIONS.join(", ")));
    }
    let reaction = Reaction::parse(&args.get("reaction")).ok_or_else(|| format!("unknown reaction '{}' (known: ignore, reread, adapt)", args.get("reaction")))?;
    let profile = if args.get("profile") == "hot" { Profile::Hot } else { Profile::Mixed };
    let skews: Vec<f64> = args.get("skew").split(',').map(js_number_of).collect();
    let seed0 = args.num("seed");
    let seeds: Vec<f64> = (0..args.num("repeat").max(0.0) as usize).map(|i| seed0 + i as f64).collect();
    let bin = args.given("bin").map(|b| mascc_stig_core::home::resolve(Path::new(&b)));
    let trace = args.given("trace").map(PathBuf::from);
    // --delay: the news delay in seconds (a list, crossed with the skews); the run's clock is then simulated.
    let delays: Vec<Option<f64>> = match args.given("delay") {
        None => vec![None],
        Some(text) => {
            let xs: Vec<f64> = text.split(',').map(js_number_of).collect();
            if xs.iter().any(|x| !x.is_finite() || *x < 0.0) {
                return Err(format!("--delay must be numbers of seconds, 0 or more: {text}"));
            }
            if trace.is_some() {
                return Err("--delay sets each mascc call's clock (MASCC_NOW), which --trace records itself: use one of them".into());
            }
            xs.into_iter().map(Some).collect()
        }
    };
    let workspaces = crate::sim::Workspaces::parse(&args.get("workspaces")).ok_or_else(|| format!("--workspaces must be worktree, clone, mixed or sandbox, not {}", args.get("workspaces")))?;
    if workspaces == crate::sim::Workspaces::Sandbox && (trace.is_some() || args.given("delay").is_some()) {
        return Err("--workspaces sandbox runs a coordinator and a gateway of its own: not with --trace or --delay (their mascc calls would not go through the recorder or the simulated clock)".into());
    }
    // --workload: a workload of features and disruptors (long, text, mixed), its sizes and --revise.
    let variant = match args.get("workload").as_str() {
        "default" => None,
        w => Some(crate::workload::Variant::parse(w).ok_or_else(|| format!("unknown workload '{w}': use default, long, text or mixed"))?),
    };
    let revise = args.num("revise");
    if !(0.0..=1.0).contains(&revise) {
        return Err(format!("--revise must be a probability from 0 to 1, got {}", args.get("revise")));
    }
    let sizes = variant.map(|v| {
        let d = v.defaults();
        let or = |k: &str, x: usize| args.given(k).map(|s| js_number_of(&s) as usize).unwrap_or(x);
        crate::workload::LongParams {
            features: or("features", d.features),
            feature_modules: or("feature-modules", d.feature_modules),
            disruptors: or("disruptors", d.disruptors),
            revise: (revise > 0.0).then_some(revise),
        }
    });
    if variant.is_none() && (revise > 0.0 || ["features", "feature-modules", "disruptors"].iter().any(|k| args.given(k).is_some())) {
        return Err("--features, --feature-modules, --disruptors and --revise are for --workload long, text or mixed".into());
    }
    if variant.is_some() && lifetime.is_some() {
        return Err("--workload long, text and mixed run one workspace per task: not with --long-lived".into());
    }
    // --relevance: the policy's warn.relevance modes, crossed with the other settings; each checked before any run.
    let relevances: Vec<Option<String>> = match args.given("relevance") {
        None => vec![None],
        Some(text) => {
            let ms: Vec<String> = text.split(',').map(|m| m.trim().to_string()).collect();
            if ms.iter().any(|m| m.is_empty()) {
                return Err(format!("--relevance must be mode names (lines, names, symbol, …): {text}"));
            }
            let b = bin.clone().unwrap_or_else(crate::sim::default_bin);
            for m in &ms {
                crate::sim::check_relevance(&b, m)?;
            }
            ms.into_iter().map(Some).collect()
        }
    };
    let call_seconds = args.num("call-seconds");
    if args.given("delay").is_some() && !(call_seconds.is_finite() && call_seconds > 0.0) {
        return Err(format!("--call-seconds must be a positive number of seconds: {}", args.get("call-seconds")));
    }
    let t0 = Instant::now();
    let mut results: Vec<RunResult> = Vec::new();
    let mut settings: Vec<(f64, Option<f64>, Option<String>)> = Vec::new();
    for &skew in &skews {
        for &delay in &delays {
            for relevance in &relevances {
                settings.push((skew, delay, relevance.clone()));
            }
        }
    }
    for (skew, delay, relevance) in settings {
        {
            for &seed in &seeds {
                for &recovery in &recoveries {
                    for condition in &conds {
                        let workload = WorkloadParams {
                            seed,
                            skew,
                            tasks: args.num("tasks") as usize,
                            modules: args.num("modules") as usize,
                            funcs_per_module: args.num("funcs") as usize,
                            p_signature: args.num("p-signature"),
                            p_caller: args.num("p-caller"),
                            profile,
                            sweeps: Some(args.num("sweeps") as usize),
                            hot_share: Some(args.num("hot-share")),
                            test_seconds: Some(args.num("test-seconds")),
                            coverage: Some(args.num("coverage")),
                        };
                        // A workload of features and disruptors starts every task at once (as `live` does), unless --agents.
                        let agents = match (&sizes, args.given("agents")) {
                            (Some(l), None) => l.features + l.disruptors,
                            _ => args.num("agents") as usize,
                        };
                        let mut cfg = RunConfig::new(workload, condition.clone(), agents, reaction);
                        cfg.recovery = Some(recovery);
                        cfg.max_recoveries = Some(args.num("max-recoveries") as u32);
                        cfg.keep = args.flag("keep");
                        cfg.lifetime = lifetime.clone();
                        cfg.trace = trace.clone();
                        cfg.bin = bin.clone();
                        cfg.reads = Some(args.get("reads"));
                        cfg.contention = Some(contention.clone());
                        cfg.landing = Some(args.get("landing"));
                        cfg.read_version = args.flag("read-version");
                        cfg.delay_s = delay;
                        cfg.call_seconds = delay.map(|_| call_seconds);
                        cfg.workspaces = workspaces;
                        cfg.relevance = relevance.clone();
                        cfg.variant = variant.zip(sizes.clone());
                        cfg.refused = args.flag("refused");
                        let r = simulate(&cfg)?;
                        eprintln!(
                            "  {:<12} {:<6} skew={}{}{} seed={}: {}/{} correct, {} broken, {} given up, {} recoveries ({}s){}",
                            condition.name,
                            recovery.as_str(),
                            mascc_stig_core::json::js_number(skew),
                            delay.map(|d| format!(" delay={}", mascc_stig_core::json::js_number(d))).unwrap_or_default(),
                            relevance.as_ref().map(|m| format!(" relevance={m}")).unwrap_or_default(),
                            mascc_stig_core::json::js_number(seed),
                            r.correct,
                            r.tasks,
                            r.broken,
                            r.rejected,
                            r.retries,
                            to_fixed(r.wall_ms / 1000.0, 1),
                            r.repo.as_ref().map(|p| format!(" {p}")).unwrap_or_default()
                        );
                        results.push(r);
                    }
                }
            }
        }
    }
    let rows = aggregate(&results, args.num("task-seconds"), args.num("recovery-cost"));
    let out = args.given("out").map(PathBuf::from).unwrap_or_else(|| {
        let ts = mascc_stig_core::clock::iso(mascc_stig_core::clock::wall_ms()).replace([':', '.'], "-");
        Path::new("bench").join("results").join(ts)
    });
    fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    let mut meta: Vec<(String, String)> = vec![(
        "profile".into(),
        if profile == Profile::Hot { format!("hot (sweeps {}, hot share {})", args.get("sweeps"), args.get("hot-share")) } else { "mixed".into() },
    )];
    meta.push(("funcs".into(), args.get("funcs")));
    if let Some(b) = &bin {
        meta.push(("bin".into(), b.to_string_lossy().into_owned()));
    }
    for (k, v) in [
        ("test-seconds", args.get("test-seconds")),
        ("coverage", args.get("coverage")),
        ("landing.reads", args.get("reads")),
        ("contention", contention.clone()),
        ("landing", args.get("landing")),
    ] {
        meta.push((k.into(), v));
    }
    meta.push((
        "mode".into(),
        match &lifetime {
            Some(l) => format!("long-lived (land every {}, session every {}, sync {})", l.land_every, l.session_every, if l.sync { "on" } else { "off" }),
            None => "per-task".into(),
        },
    ));
    meta.push(("seeds".into(), seeds.iter().map(|s| mascc_stig_core::json::js_number(*s)).collect::<Vec<_>>().join(",")));
    for k in ["tasks", "agents", "modules", "p-signature", "p-caller", "reaction"] {
        meta.push((k.into(), args.get(k)));
    }
    meta.push(("task-seconds (projection)".into(), args.get("task-seconds")));
    meta.push(("recovery-cost (projection)".into(), args.get("recovery-cost")));
    meta.push(("recoveries".into(), recoveries.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(",")));
    meta.push(("max-recoveries".into(), args.get("max-recoveries")));
    if let Some(d) = args.given("delay") {
        meta.push(("delay (s)".into(), d));
        meta.push(("call-seconds (simulated clock)".into(), args.get("call-seconds")));
    }
    meta.push(("workspaces".into(), workspaces.as_str().to_string()));
    if let (Some(v), Some(l)) = (variant, &sizes) {
        meta.push((
            "workload".into(),
            format!("{} ({} features × {}, {} disruptors{})", v.as_str(), l.features, l.feature_modules, l.disruptors, l.revise.map(|r| format!(", revise {}", mascc_stig_core::json::js_number(r))).unwrap_or_default()),
        ));
    }
    if let Some(m) = args.given("relevance") {
        meta.push(("relevance".into(), m));
    }
    meta.push(("total time".into(), format!("{}s", to_fixed(t0.elapsed().as_secs_f64(), 0))));
    write_file(&out.join("results.csv"), &to_csv(&rows))?;
    let runs = Value::from(results.iter().map(RunResult::to_json).collect::<Vec<_>>());
    write_file(&out.join("runs.json"), &mascc_stig_core::json::pretty(&runs))?;
    let delay_md = delay_markdown(&results, args.num("task-seconds"), args.num("recovery-cost"));
    let relevance_md = relevance_markdown(&results, args.num("task-seconds"), args.num("recovery-cost"));
    let sync_md = crate::live_report::sync_markdown(&results.iter().map(RunResult::to_json).collect::<Vec<_>>());
    write_file(&out.join("report.md"), &(to_markdown(&rows, &meta) + &delay_md + &relevance_md + &boundary_markdown(&aggregate_boundaries(&results)) + &sync_md))?;
    print!("{}", print_table(&rows));
    print!("{sync_md}");
    println!("\nwrote {}/{{results.csv,runs.json,report.md}}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_fixed_rounds_like_javascript() {
        assert_eq!(to_fixed(0.125, 2), "0.13");
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(1.005, 2), "1.00"); // 1.005 is below the tie in binary
        assert_eq!(to_fixed(43.1499, 2), "43.15");
        assert_eq!(to_fixed(-0.375, 2), "-0.38");
        assert_eq!(fmt(&Cell::N(8.0)), "8");
        assert_eq!(fmt(&Cell::N(0.8)), "0.80");
        assert_eq!(fmt(&Cell::Null), "—");
    }

    #[test]
    fn number_of_a_command_line_value() {
        assert_eq!(js_number_of("0.8"), 0.8);
        assert_eq!(js_number_of(""), 0.0);
        assert!(js_number_of("abc").is_nan());
        assert!(js_number_of("nan").is_nan());
    }

    #[test]
    fn unknown_options_conditions_and_reads_fail() {
        let a = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(main(&a(&["--nope"])).unwrap_err(), "Unknown option '--nope'");
        assert_eq!(
            main(&a(&["--conditions", "nope"])).unwrap_err(),
            "unknown condition 'nope' (known: baseline, warn, check, ci, warn+check, leases, warn+sync)"
        );
        assert_eq!(main(&a(&["--reads", "all"])).unwrap_err(), "--reads must be snapshot, read-committed, read-set, got 'all'");
        assert_eq!(check_reads(&a(&["--reads=x"])).unwrap_err(), "--reads must be snapshot, read-committed, read-set, got 'x'");
        check_reads(&a(&["--reads", "read-set", "--read-version", "--no-rebase"])).unwrap();
    }

    #[test]
    fn delay_values_are_checked_before_any_run() {
        let a = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(main(&a(&["--delay", "1,-2"])).unwrap_err(), "--delay must be numbers of seconds, 0 or more: 1,-2");
        assert_eq!(main(&a(&["--delay", "1,x"])).unwrap_err(), "--delay must be numbers of seconds, 0 or more: 1,x");
        assert_eq!(
            main(&a(&["--delay", "1", "--trace", "/nonexistent"])).unwrap_err(),
            "--delay sets each mascc call's clock (MASCC_NOW), which --trace records itself: use one of them"
        );
        assert_eq!(main(&a(&["--delay", "1", "--call-seconds", "0"])).unwrap_err(), "--call-seconds must be a positive number of seconds: 0");
    }

    /// The 2026-10-20 reference results (a fixture) re-aggregate to their results.csv (bench/run.ts --from).
    #[test]
    fn recorded_results_reaggregate_to_their_csv() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/reference-2026-10-20");
        let runs = read_runs(&dir.join("runs.json")).unwrap();
        let csv = to_csv(&aggregate(&runs, 300.0, 0.2));
        let want = fs::read_to_string(dir.join("results.csv")).unwrap();
        // The recorded file predates the later columns: compare the columns it has.
        let head: Vec<&str> = want.lines().next().unwrap().split(',').collect();
        let got_head: Vec<&str> = csv.lines().next().unwrap().split(',').collect();
        for (w, g) in want.lines().zip(csv.lines()).skip(1) {
            let g: Vec<&str> = g.split(',').collect();
            let w: Vec<&str> = w.split(',').collect();
            for (i, col) in head.iter().enumerate() {
                let j = got_head.iter().position(|c| c == col).unwrap();
                assert_eq!(g[j], w[i], "{col} in {w:?}");
            }
        }
    }
}
