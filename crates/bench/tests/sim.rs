//! The simulated bench end to end. Every simulation drives this checkout's
//! target/release/mascc (build it first: `cargo build --release`) in a temporary directory.

use std::collections::HashSet;
use std::fs;

use mascc_bench::run::{aggregate, to_csv};
use mascc_bench::sim::{condition, default_bin, simulate, Lifetime, Reaction, Recovery, RunConfig, RunResult, MAX_RECOVERIES};
use mascc_bench::workload::{Profile, WorkloadParams};
use regex::Regex;

fn params(seed: f64, skew: f64, tasks: usize) -> WorkloadParams {
    WorkloadParams { tasks, ..WorkloadParams::new(seed, skew) }
}

fn cfg(workload: WorkloadParams, cond: &str, agents: usize) -> RunConfig {
    assert!(default_bin().exists(), "build the release binary first: cargo build --release ({})", default_bin().display());
    RunConfig::new(workload, condition(cond).expect("a condition"), agents, Reaction::Adapt)
}

fn sim(c: &RunConfig) -> RunResult {
    simulate(c).expect("the simulation runs")
}

fn log(r: &RunResult) -> String {
    r.log.join("\n")
}

fn any_line(r: &RunResult, pattern: &str) -> bool {
    let re = Regex::new(pattern).unwrap();
    r.log.iter().any(|l| re.is_match(l))
}

/// Profile "hot": a long sweep of the hot module (t0) among short tasks, under the per-read gate.
fn hot_cfg() -> RunConfig {
    let w = WorkloadParams { funcs_per_module: 6, profile: Profile::Hot, sweeps: Some(1), hot_share: Some(0.75), ..params(1.0, 0.8, 24) };
    RunConfig { reads: Some("read-committed".into()), ..cfg(w, "check", 3) }
}

/// The sweep's log lines, over its attempts.
fn sweep(r: &RunResult) -> Vec<String> {
    let re = Regex::new(r"^t0(r\d)? \(sweep m0").unwrap();
    r.log.iter().filter(|l| re.is_match(l)).cloned().collect()
}

/// landing.reads: a notice about a peer's uncommitted signature change, under warn+check (seed 1, skew 0.8).
fn reads_cfg() -> RunConfig {
    cfg(params(1.0, 0.8, 12), "warn+check", 3)
}

#[test]
fn small_end_to_end_run_produces_complete_aggregatable_results() {
    let r = sim(&cfg(params(2.0, 0.8, 3), "warn+check", 2));
    assert_eq!(r.tasks, 3);
    assert!(r.hook_calls > 0 && r.wall_ms > 0.0);
    assert_eq!(r.integrated, r.correct + r.broken);
    let rows = aggregate(&[r], 300.0, 0.2);
    assert_eq!(rows.len(), 1);
    assert!(to_csv(&rows).starts_with("condition,recovery,skew,runs,"));
    assert!(matches!(rows[0].get("projectedPerHour"), mascc_bench::run::Cell::N(n) if n > 0.0));
}

#[test]
fn the_runner_cli_writes_a_csv_and_a_report() {
    let out = tempfile::Builder::new().prefix("mascc-bench-out-").tempdir().unwrap();
    let args: Vec<String> = ["--tasks", "2", "--agents", "2", "--skew", "1", "--conditions", "baseline", "--out"]
        .iter()
        .map(|s| s.to_string())
        .chain([out.path().to_string_lossy().into_owned()])
        .collect();
    mascc_bench::run::main(&args).unwrap();
    assert!(fs::read_to_string(out.path().join("report.md")).unwrap().contains("# mascc benchmark"));
    assert_eq!(fs::read_to_string(out.path().join("results.csv")).unwrap().trim().split('\n').count(), 2);
}

#[test]
fn rebase_keeps_the_work_and_a_rebased_duplicate_is_subsumed_not_correct() {
    let r = sim(&RunConfig { recovery: Some(Recovery::Rebase), ..cfg(params(1.0, 1.5, 8), "baseline", 4) });
    assert!(!r.recoveries.is_empty() && r.recoveries.iter().all(|x| x.strategy == Recovery::Rebase));
    assert!(r.subsumed >= 1, "{}", log(&r));
    assert!(r.log.iter().any(|l| l.contains("subsumed")));
    assert_eq!(r.correct + r.broken + r.rejected + r.subsumed, r.tasks as u64);
}

#[test]
fn long_lived_agents_one_branch_per_agent_so_the_boundary_policies_differ() {
    let r = sim(&RunConfig {
        recovery: Some(Recovery::Repair),
        lifetime: Some(Lifetime { land_every: 2, session_every: 2, sync: true }),
        ..cfg(params(1.0, 0.8, 6), "check", 2)
    });
    assert_eq!(r.mode, "long-lived");
    assert_eq!(r.broken, 0);
    assert_eq!(r.correct + r.broken + r.rejected + r.subsumed, r.tasks as u64, "{}", log(&r));
    assert!(r.landings < r.correct, "a landing integrates several tasks");
    assert!(!any_line(&r, r"^t\d"), "branches are per agent (w0, w1), not per task");
    let b = r.boundaries.as_ref().unwrap();
    let n = |p: &str| b.attempted.iter().find(|x| x.policy == p).unwrap().transactions;
    assert!(n("prompt") > n("branch"), "prompt {} vs branch {}", n("prompt"), n("branch"));
    assert_ne!(n("session"), n("prompt"));
}

#[test]
fn per_task_mode_every_boundary_policy_forms_the_same_transactions() {
    let r = sim(&cfg(params(2.0, 0.8, 3), "baseline", 2));
    assert_eq!(r.mode, "per-task");
    let counts: HashSet<u64> = r.boundaries.as_ref().unwrap().attempted.iter().map(|b| b.transactions as u64).collect();
    assert_eq!(counts.len(), 1);
}

#[test]
fn contention_stall_the_dirty_read_caller_waits_instead_of_being_redone() {
    let c = RunConfig { reads: Some("read-committed".into()), ..cfg(params(1.0, 0.8, 12), "warn+check", 3) };
    let off = sim(&c);
    let stall = sim(&RunConfig { contention: Some("stall".into()), ..c });
    assert_eq!(stall.broken, 0);
    assert!(stall.deferrals >= 1 && stall.stall_steps > 0, "{}", log(&stall));
    assert!(any_line(&stall, r"^t4 \(caller f2_3, recoveries 0\): landed$"), "{}", log(&stall));
    assert!(stall.rejections < off.rejections, "{} vs {}", stall.rejections, off.rejections);
    assert_eq!(stall.wait_breaks, 0);
    assert_eq!(stall.committed_verdict_read_committed.as_deref(), Some("serializable"));
}

#[test]
fn ground_truth_baseline_breaks_main_on_a_write_skew_seed_and_the_si_gate_does_not() {
    let base = sim(&RunConfig { max_recoveries: Some(1), ..cfg(params(4.0, 1.5, 8), "baseline", 4) });
    let gate = sim(&RunConfig { max_recoveries: Some(1), ..cfg(params(4.0, 1.5, 8), "check", 4) });
    assert!(base.broken >= 1, "baseline broken={}", base.broken);
    assert_eq!(gate.broken, 0);
    assert!(gate.rejected + gate.retries >= 1);
    assert_eq!(gate.committed_verdict.as_deref(), Some("serializable"));
}

#[test]
fn profile_hot_a_reservation_lets_the_long_sweep_land() {
    let r = sim(&RunConfig { contention: Some("stall+reserve".into()), ..hot_cfg() });
    let s = sweep(&r);
    assert!(s.last().is_some_and(|l| l.ends_with("landed")), "{}", s.join("\n"));
    assert_eq!(r.rejected, 0);
    assert!(r.reservations >= 1 && r.deferrals >= 1);
    assert_eq!(r.wait_breaks, 0);
    assert_eq!(r.broken, 0);
}

#[test]
fn profile_hot_a_long_sweep_of_the_hot_module_starves_under_stall() {
    let r = sim(&RunConfig { contention: Some("stall".into()), ..hot_cfg() });
    let s = sweep(&r);
    assert!(s.last().is_some_and(|l| l.contains("rejected")), "{}", s.join("\n"));
    assert_eq!(r.rejected, 1, "the sweep is given up after its recoveries");
}

#[test]
fn landing_reads_the_snapshot_gate_lets_a_dirty_read_through_a_notice_land_and_break_main() {
    assert!(sim(&reads_cfg()).broken >= 1);
}

#[test]
fn landing_reads_read_committed_stops_the_dirty_read_through_a_notice() {
    let r = sim(&RunConfig { reads: Some("read-committed".into()), ..reads_cfg() });
    assert_eq!(r.broken, 0);
    assert!(any_line(&r, r"rejected — .*dirty_read f2_3 \(signature\)"), "{}", log(&r));
    assert_eq!(r.committed_verdict_read_committed.as_deref(), Some("serializable"));
    assert_eq!(r.dirty_reads, 0.0);
}

#[test]
fn repair_under_ci_the_functions_to_fix_come_from_the_failing_check_output() {
    let r = sim(&RunConfig { recovery: Some(Recovery::Repair), ..cfg(params(4.0, 1.5, 8), "ci", 4) });
    assert_eq!(r.broken, 0);
    assert!(any_line(&r, r"recover by repair \(fix f3_3\)"), "{}", log(&r));
}

#[test]
fn repair_under_the_gate_rejections_are_repaired_in_place_and_main_never_breaks() {
    let r = sim(&RunConfig { recovery: Some(Recovery::Repair), ..cfg(params(4.0, 1.5, 8), "check", 4) });
    assert_eq!(r.broken, 0);
    assert!(r.recoveries.iter().any(|x| x.strategy == Recovery::Repair && !x.degraded), "{}", log(&r));
    assert!(any_line(&r, r"recover by repair \(fix f\d+_\d+"));
    for t in r.recoveries.iter().map(|x| x.task).collect::<HashSet<_>>() {
        assert!(r.recoveries.iter().filter(|x| x.task == t && !x.degraded).count() as u32 <= MAX_RECOVERIES);
    }
}

#[test]
fn read_version_checker_flags_the_landing_that_broke_main() {
    let r = sim(&RunConfig { max_recoveries: Some(1), read_version: true, ..cfg(params(4.0, 1.5, 8), "baseline", 4) });
    assert!(r.broken >= 1);
    assert_eq!(r.broken_flagged, r.broken_checked, "{}", log(&r));
    assert_eq!(r.read_version_violations, 0, "what stays on main (after the reverts) is clean");
}

#[test]
fn landing_scope_selective_lands_the_tasks_the_findings_do_not_implicate() {
    let c = RunConfig {
        recovery: Some(Recovery::Redo),
        reads: Some("read-committed".into()),
        contention: Some("stall".into()),
        lifetime: Some(Lifetime { land_every: 4, session_every: 3, sync: true }),
        ..cfg(params(1.0, 0.0, 12), "check", 3)
    };
    let whole = sim(&c);
    let sel = sim(&RunConfig { landing: Some("selective".into()), ..c });
    assert!(sel.partials >= 1 && sel.kept_by_partial >= 1, "{}", log(&sel));
    assert_eq!(sel.broken, 0);
    assert!(sel.correct > whole.correct, "{} vs {}", sel.correct, whole.correct);
    assert!(sel.retries < whole.retries);
    assert_eq!(sel.committed_verdict_read_committed.as_deref(), Some("serializable"));
}

#[test]
fn baseline_is_fair_a_conflicted_merge_is_recovered_instead_of_lost() {
    let r = sim(&RunConfig { recovery: Some(Recovery::Redo), ..cfg(params(1.0, 1.5, 8), "baseline", 4) });
    assert!(r.conflicts >= 1);
    assert_eq!(r.retries, r.recoveries.len() as u64);
    assert!(r.recoveries.iter().all(|x| x.strategy == Recovery::Redo));
    assert!(any_line(&r, r"^t\d+r\d .*: landed$"), "{}", log(&r));
    assert_eq!(r.correct + r.broken + r.rejected, r.tasks as u64);
}

/// A result without its timings (they differ between any two runs).
fn untimed(r: &RunResult) -> serde_json::Value {
    let mut v = r.to_json();
    for k in ["hookMs", "integrationMs", "wallMs", "usefulPerSec"] {
        v[k] = serde_json::Value::from(0);
    }
    v
}

#[test]
fn sim_bin_every_mascc_call_runs_the_executable_and_a_seed_gives_the_same_result() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new().prefix("mascc-bench-bin-").tempdir().unwrap();
    let bin = dir.path().join("mascc");
    let calls = dir.path().join("calls.log");
    fs::write(&bin, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n", calls.display(), default_bin().display())).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let c = cfg(params(2.0, 0.8, 3), "warn+check", 2);
    let via_bin = sim(&RunConfig { bin: Some(bin), ..c.clone() });
    let log = fs::read_to_string(&calls).unwrap();
    let lines: Vec<&str> = log.trim().split('\n').collect();
    assert!(lines.contains(&"setup --no-hooks"), "{log}");
    assert_eq!(lines.iter().filter(|l| **l == "hook").count() as u64, via_bin.hook_calls, "{log}");
    assert!(lines.iter().any(|l| l.starts_with("land --json")), "{log}");
    let via_default = sim(&c);
    assert_eq!(untimed(&via_bin), untimed(&via_default));
}

/// `--delay`: on the simulated clock, a caller told its target's new signature adapts before integrating; with the
/// news held back longer than the run, nobody is told and nobody adapts. (warn, seed 1, skew 0.8, 8 tasks, 4 agents.)
#[test]
fn delay_holds_back_the_warning_that_lets_a_caller_adapt() {
    let run = |delay: f64| {
        let c = RunConfig { delay_s: Some(delay), call_seconds: Some(10.0), ..cfg(params(1.0, 0.8, 8), "warn", 4) };
        sim(&c)
    };
    let now = run(0.0);
    assert_eq!(now.delay_s, Some(0.0));
    assert!(now.exposed.unwrap_or(0) > 0, "{}", log(&now));
    assert!(now.adapted.unwrap_or(0) > 0 && !now.aware_s.clone().unwrap_or_default().is_empty(), "{}", log(&now));
    let late = run(100_000.0);
    assert_eq!(late.exposed, now.exposed, "the same callers are exposed");
    assert_eq!((late.adapted, late.aware_s.clone()), (Some(0), Some(vec![])), "{}", log(&late));
    let json = mascc_bench::sim::RunResult::to_json(&late);
    assert_eq!(json["delayS"], 100_000.0);
    // Without --delay, runs.json is as before.
    let plain = sim(&cfg(params(2.0, 0.8, 3), "warn", 2)).to_json();
    assert!(plain.get("delayS").is_none() && plain.get("awareS").is_none());
}

/// `--workspaces sandbox`: every agent in a simulated sandbox behind one gateway. The write-skew seed: the landing check
/// keeps main unbroken as with worktrees, the same tasks land, and every mascc call and git request of the sandboxes
/// went through the gateway (its log), none to the coordinator directly.
#[test]
fn sandboxes_behind_one_gateway_land_as_worktrees_do() {
    use mascc_bench::sim::Workspaces;
    let wt = sim(&RunConfig { max_recoveries: Some(1), keep: true, ..cfg(params(4.0, 1.5, 8), "check", 4) });
    let sb = sim(&RunConfig { max_recoveries: Some(1), keep: true, workspaces: Workspaces::Sandbox, ..cfg(params(4.0, 1.5, 8), "check", 4) });
    assert_eq!(sb.broken, 0, "{}", log(&sb));
    assert_eq!((sb.correct, sb.integrated), (wt.correct, wt.integrated), "sandboxes:\n{}\n--- worktrees:\n{}", log(&sb), log(&wt));
    assert_eq!(sb.workspaces.as_deref(), Some("sandbox"));
    let root = sb.repo.as_deref().map(std::path::PathBuf::from).expect("kept");
    let records: Vec<serde_json::Value> =
        fs::read_to_string(root.join("gateway/gateway.log")).expect("the gateway's log").lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let commits = records.iter().filter(|r| r["method"] == "/mascc.v1.Mascc/Commit").count();
    assert!(commits >= sb.integrated as usize, "every landing went through the gateway: {commits}");
    assert!(records.iter().any(|r| r["service"] == "git-receive-pack"), "the sandboxes' pushes are logged");
    assert!(records.iter().all(|r| r["user"] == "bench" && r["sandbox"].as_str().is_some_and(|s| s.starts_with("sb-"))), "{records:?}");
    for r in [&wt, &sb] {
        if let Some(d) = &r.repo {
            let _ = fs::remove_dir_all(d);
        }
    }
}

// ---------------------------------------------------------------- the text workloads (text.rs) in the sim

fn text_cfg(variant: mascc_bench::workload::Variant, cond: &str, seed: f64) -> RunConfig {
    let mut p = params(seed, 0.0, 0);
    p.tasks = 0;
    let long = variant.defaults();
    RunConfig { variant: Some((variant, long.clone())), ..cfg(p, cond, long.features + long.disruptors) }
}

/// `--workload text`: without warnings the features written against the old section or setting land broken; with
/// warnings each feature's agent is told, brings main in, re-checks its links and settings, and lands correctly.
/// The landing check stops a stale page (stale_read), and the rejection would not have passed.
#[test]
fn text_workload_warnings_let_the_features_adapt_and_the_check_stops_stale_pages() {
    use mascc_bench::workload::Variant;
    let none = sim(&text_cfg(Variant::Text, "baseline", 1.0));
    let pairs = none.pairs.clone().unwrap();
    assert_eq!(pairs.len(), 2);
    assert_eq!(none.broken, 2, "{}", log(&none));
    assert!(pairs.iter().all(|p| p.order.as_deref() == Some("disruptor-first") && p.adapted == Some(false) && !p.told));
    assert!(none.warnings_by_task.as_ref().unwrap().is_empty());
    let warn = sim(&text_cfg(Variant::Text, "warn", 1.0));
    assert_eq!((warn.broken, warn.correct), (0, 5), "{}", log(&warn));
    assert!(warn.pairs.as_ref().unwrap().iter().all(|p| p.told && p.rechecked && p.adapted == Some(true)), "{:?}", warn.pairs);
    let by_task = warn.warnings_by_task.clone().unwrap();
    assert!(pairs.iter().all(|p| by_task.get(&p.feature.to_string()).is_some_and(|n| *n > 0)), "{by_task:?}");
    assert!(warn.warning_chars_by_task.as_ref().unwrap().values().sum::<u64>() > 0);
    let check = sim(&RunConfig { reaction: Reaction::Ignore, ..text_cfg(Variant::Text, "check", 1.0) });
    assert_eq!((check.broken, check.rejections), (0, 2), "{}", log(&check));
    assert!(any_line(&check, r"\(feature \w+, recoveries 0\): rejected .*stale_read"), "{}", log(&check));
    assert_eq!((check.rejections_probed, check.rejections_would_pass), (Some(2), Some(0)));
    // The relevance table: the sim's runs, per condition.
    let md = mascc_bench::run::relevance_markdown(&[none, warn], 300.0, 0.2);
    assert!(md.contains("## Relevance") && md.contains("| warn (primary) | default | 1 |"), "{md}");
}

/// `--workload mixed`: the crossing pair (a setting a disruptor nests while a Python feature reads it) is told and
/// adapts under warn, as the Python helper pair and the docs pair do.
#[test]
fn mixed_workload_the_crossing_pair_adapts_under_warn() {
    use mascc_bench::workload::{Uses, Variant};
    let c = text_cfg(Variant::Mixed, "warn", 1.0);
    let wl = Variant::Mixed.generate(&c.workload, &c.variant.as_ref().unwrap().1).unwrap();
    let crossing = wl.pairs.iter().find(|p| wl.workload.tasks[p.feature].uses == Some(Uses::Config)).unwrap().feature;
    let r = sim(&c);
    assert_eq!(r.broken, 0, "{}", log(&r));
    let p = r.pairs.as_ref().unwrap().iter().find(|p| p.feature == crossing).unwrap();
    assert_eq!((p.order.as_deref(), p.told, p.adapted), (Some("disruptor-first"), true, Some(true)), "{:?}\n{}", r.pairs, log(&r));
    assert_eq!(r.pairs.as_ref().unwrap().len(), 3);
}

/// `--relevance`: the mode is in the run's policy and its result; a mode the mascc under test does not know fails
/// before any agent runs, with mascc's message.
#[test]
fn relevance_sets_the_policy_and_an_unknown_mode_fails_clearly() {
    use mascc_bench::workload::Variant;
    let lines = sim(&RunConfig { relevance: Some("lines".into()), keep: true, ..text_cfg(Variant::Text, "warn", 2.0) });
    assert_eq!(lines.relevance.as_deref(), Some("lines"));
    assert_eq!(lines.to_json()["relevance"], "lines");
    let root = std::path::PathBuf::from(lines.repo.clone().unwrap());
    let policy = fs::read_dir(root.join("mascc-home/repos")).unwrap().flatten().next().unwrap().path().join("policy.json");
    let policy: serde_json::Value = serde_json::from_str(&fs::read_to_string(policy).unwrap()).unwrap();
    assert_eq!(policy["warn"]["relevance"], "lines");
    let _ = fs::remove_dir_all(&root);
    let symbol = sim(&RunConfig { relevance: Some("symbol".into()), ..text_cfg(Variant::Text, "warn", 2.0) });
    assert_eq!(symbol.relevance.as_deref(), Some("symbol"));
    let err = simulate(&RunConfig { relevance: Some("no-such-mode".into()), ..text_cfg(Variant::Text, "warn", 2.0) }).unwrap_err();
    assert!(err.starts_with("--relevance no-such-mode: the mascc under test (") && err.contains("does not accept this mode: warn.relevance: expected one of"), "{err}");
    let err = mascc_bench::sim::check_relevance(&default_bin(), "no-such-mode").unwrap_err();
    assert!(err.contains("got \"no-such-mode\""), "{err}");
    assert!(mascc_bench::sim::check_relevance(&default_bin(), "lines").is_ok());
    // Without --relevance, the policy and the result are as before.
    let plain = sim(&cfg(params(2.0, 0.8, 3), "warn", 2)).to_json();
    assert!(plain.get("relevance").is_none() && plain.get("pairs").is_none());
}

/// A landing that breaks main is reverted on the clones' shared remote too: the redos in clones start from the
/// reverted main, and the outcomes match worktrees (mixed, seed 1: the crossing pair is feature-first, and the
/// setting's change breaks the feature's landed reads). Without the landing check (`baseline`) it lands broken; with
/// it (`check`), since 2026-11-26 the outgoing check of text files rejects it ("main has 3 references to
/// `retention_days` that your change breaks"), and the disruptor's redo lands correctly.
#[test]
fn a_broken_landing_is_reverted_for_clones_as_for_worktrees() {
    use mascc_bench::sim::Workspaces;
    use mascc_bench::workload::Variant;
    let wt = sim(&text_cfg(Variant::Mixed, "baseline", 1.0));
    let cl = sim(&RunConfig { workspaces: Workspaces::Clone, ..text_cfg(Variant::Mixed, "baseline", 1.0) });
    assert_eq!((cl.correct, cl.broken, cl.rejections), (wt.correct, wt.broken, wt.rejections), "clones:\n{}\n--- worktrees:\n{}", log(&cl), log(&wt));
    assert!(wt.broken >= 1, "{}", log(&wt));
    assert!(!any_line(&cl, r"r1 \(.*\): landed BROKEN"), "no redo starts from a broken main: {}", log(&cl));
    let wt = sim(&text_cfg(Variant::Mixed, "check", 1.0));
    let cl = sim(&RunConfig { workspaces: Workspaces::Clone, ..text_cfg(Variant::Mixed, "check", 1.0) });
    assert_eq!((cl.correct, cl.broken, cl.rejections), (wt.correct, wt.broken, wt.rejections), "clones:\n{}\n--- worktrees:\n{}", log(&cl), log(&wt));
    assert_eq!(wt.broken, 0, "{}", log(&wt));
    assert!(any_line(&wt, r"rejected — .*main has 3 references to `retention_days` that your change breaks"), "{}", log(&wt));
}
