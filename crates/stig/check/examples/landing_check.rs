//! The landing check's validation (gate::landing_validation) of a workspace's open work, as `mascc land --dry-run` runs
//! it before building the candidate's checks: for measuring it (`mascc-bench land-speed`).
//!
//!   cargo run --release -p mascc-stig-check --example landing_check -- <workspace> [--target <branch>]
//!
//! Prints JSON: seconds, the target and tips, and the blocking findings (kind: message), sorted.

use mascc_stig_check::check::{land_target, landing_policy, sync};
use mascc_stig_check::gate::{landing_validation, merge_candidate};
use mascc_stig_check::RepoContext;
use mascc_stig_store::{SqliteStore, Store, StoreOptions};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let wt = std::fs::canonicalize(args.first().map(String::as_str).unwrap_or(".")).expect("workspace");
    let explicit = args.iter().position(|a| a == "--target").and_then(|i| args.get(i + 1)).cloned();
    let ctx = RepoContext::resolve(&wt).expect("a git repository");
    let db = SqliteStore::open(&ctx.db_path, StoreOptions::default()).expect("the store");
    let wt = wt.to_string_lossy().into_owned();
    let t0 = std::time::Instant::now();
    let id = mascc_stig_git::kinds::local_id(wt.as_str());
    let txn = db.list_txns(Some("open"), Some(&id)).expect("txns").pop().expect("an open transaction in this workspace");
    let target = land_target(&db, &ctx, explicit.as_deref(), &wt, Some(&id), txn.branch.as_deref()).expect("target").expect("a target branch");
    let policy = landing_policy(&ctx, &wt, &target).expect("the landing policy");
    sync(&db, &ctx, &target, mascc_stig_core::clock::now_ms()).expect("sync");
    let cwd = ctx.cwd();
    let branch = txn.branch.clone().expect("a branch");
    let tip = mascc_stig_git::git::rev_parse(&cwd, &format!("refs/heads/{branch}")).expect("branch tip");
    let target_now = mascc_stig_git::git::rev_parse(&cwd, &format!("refs/heads/{target}")).expect("target tip");
    let candidate = merge_candidate(&cwd, &target_now, &tip).expect("the candidate");
    let v = landing_validation(&db, &ctx, &txn, &policy, &target, &tip, &target_now, candidate.as_deref(), false).expect("validation");
    let seconds = t0.elapsed().as_secs_f64();
    let mut blocking: Vec<String> = v.blocking.iter().map(|f| format!("{}: {}", f.kind, f.message)).collect();
    blocking.sort();
    let mut findings: Vec<String> = v.report.findings.iter().map(|f| format!("{}: {}", f.kind, f.message)).collect();
    findings.sort();
    let out = serde_json::json!({
        "seconds": (seconds * 100.0).round() / 100.0, "txn": txn.id, "target": target, "targetTip": target_now, "branchTip": tip,
        "candidate": candidate, "blocking": blocking, "findings": findings,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}
