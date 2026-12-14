//! Conformance: `check` (findings for a workspace's work) through --json and its exit code.

use std::fs;

use mascc_conformance::sandbox_env::{write_local_policy, write_local_policy_text};
use mascc_conformance::scenario::{check, commit_all, land, AREA_SIG, FILES, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

fn kinds(fs: &[Value]) -> String {
    to_json(&Value::Array(fs.iter().map(|f| json!([f["kind"], f["path"], f["level"]])).collect()))
}

// TS: 'work with nothing concurrent: no findings, exit 0, and the report names the work and the target'
#[test]
fn work_with_nothing_concurrent_has_no_findings() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "return \"area \"", "return \"area: \"");
    let r = sb.mascc(&argv![cmd::CHECK, "--json"], sb.wt("a"));
    assert_eq!(r.code, 0, "{}", r.stderr);
    let report: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(report["target"], "main");
    assert_eq!(report["transactions"].as_array().unwrap().len(), 1);
    assert_eq!(report["transactions"][0]["txn"]["workspace_root"], sb.wt("a").s());
    assert_eq!(report["transactions"][0]["findings"], json!([]));
}

// TS: '--live: another workspace\'s uncommitted write to the same lines is a ww finding'
#[test]
fn live_another_workspaces_uncommitted_write_to_the_same_lines_is_a_ww() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    ClaudeAgent::new(&sb, "cc-alice", sb.wt("a")).edit("pkg/geo.py", "    return w * h\n", "    return w * h * 1.0\n");
    ClaudeAgent::new(&sb, "cc-bob", sb.wt("b")).edit("pkg/geo.py", "    return w * h\n", "    return abs(w * h)\n");
    assert_eq!(check(&sb, sb.wt("a"), NO_ARGS), Vec::<Value>::new(), "nothing landed: without --live, nothing to report");
    let live = check(&sb, sb.wt("a"), &["--live"]);
    let ww: Vec<&Value> = live.iter().filter(|f| f["kind"] == finding::WW).collect();
    assert_eq!(ww.len(), 1, "{}", serde_json::to_string_pretty(&live).unwrap());
    assert_eq!(ww[0]["path"], "pkg/geo.py");
    assert_eq!(ww[0]["live"], true);
}

// TS: 'after a signature change lands, the reader\'s check reports it (landing.reads snapshot: stale_read), check exits 1'
#[test]
fn after_a_signature_change_lands_the_readers_check_reports_it() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).policy(policy_json(&[(policy::READS, json!(policy::READS_SNAPSHOT))])));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a")).env(env::SYNC, "off");
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    commit_all(sb.wt("a"), "alice: double");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    commit_all(sb.wt("b"), "bob: unit");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, "rejected", "bob breaks summary on main (checked in land)");
    // Bob's own landing is blocked by the existing caller; land it anyway (validation skipped) to move main.
    assert_eq!(land(&sb, sb.wt("b"), &["--force"]).result, "landed");
    let findings = check(&sb, sb.wt("a"), NO_ARGS);
    assert!(
        findings.iter().any(|f| VERSION_FINDINGS.contains(&f["kind"].as_str().unwrap_or(""))
            && f["path"].as_str().is_some_and(|p| p.starts_with("pkg/"))),
        "{}",
        serde_json::to_string_pretty(&findings).unwrap()
    );
    assert!(findings.iter().any(|f| f["kind"] == finding::STALE_READ && f["path"] == "pkg/geo.py"), "{}", kinds(&findings));
    assert_eq!(sb.mascc(&argv![cmd::CHECK, "--quiet"], sb.wt("a")).code, 1);
}

// TS: '--all reports the open work of every workspace'
#[test]
fn all_reports_the_open_work_of_every_workspace() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    ClaudeAgent::new(&sb, "cc-alice", sb.wt("a")).read("pkg/geo.py");
    ClaudeAgent::new(&sb, "cc-bob", sb.wt("b")).read("pkg/price.py");
    let report = sb.json_codes(&argv![cmd::CHECK, "--all"], &sb.main, &[0, 1]);
    let mut roots: Vec<String> =
        report["transactions"].as_array().unwrap().iter().map(|t| t["txn"]["workspace_root"].as_str().unwrap().to_string()).collect();
    roots.sort();
    let mut want = vec![sb.wt("a").s().to_string(), sb.wt("b").s().to_string()];
    want.sort();
    assert_eq!(roots, want);
}

// check, prepare and land judge with one validation and one policy (spec/gaps.md, "`check` and `land` judge with
// different policies" and "Findings"): check's exit 0 means land won't reject the work for a finding.

/// Alice calls area in its old form; Bob's change of area's signature lands (forced past his own callers).
fn stale_call(sb: &Sandbox, commit: bool) {
    let alice = ClaudeAgent::new(sb, "cc-alice", sb.wt("a")).env(env::SYNC, "off");
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    if commit {
        commit_all(sb.wt("a"), "alice: double");
    }
    ClaudeAgent::new(sb, "cc-bob", sb.wt("b")).edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    commit_all(sb.wt("b"), "bob: unit");
    assert_eq!(land(sb, sb.wt("b"), &["--force"]).result, "landed");
}

fn rvm(fs: &[Value]) -> Vec<Value> {
    fs.iter().filter(|f| f["kind"] == finding::READ_VERSION_MISMATCH && f["path"] == "pkg/report.py").cloned().collect()
}

// TS: 'read_version_mismatch: check (also on uncommitted work) and prepare report what land rejects, with the same exit'
#[test]
fn read_version_mismatch_check_and_prepare_report_what_land_rejects() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    stale_call(&sb, false);
    // Uncommitted: judged as if committed now.
    let before = check(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(rvm(&before).len(), 1, "{}", kinds(&before));
    assert_eq!(rvm(&before)[0]["level"], "error");
    assert_eq!(sb.mascc(&argv![cmd::CHECK, "--quiet"], sb.wt("a")).code, 1);
    commit_all(sb.wt("a"), "alice: double");
    let after = sb.json_codes(cmd::CHECK, sb.wt("a"), &[1]);
    assert!(after["blocking"].as_i64().unwrap() >= 1);
    let after_findings = after["transactions"][0]["findings"].as_array().unwrap().clone();
    assert_eq!(rvm(&after_findings).len(), 1);
    let prep = sb.mascc(&argv![cmd::DONE, "--json"], sb.wt("a"));
    assert_eq!(prep.code, 1, "{}", prep.stderr);
    let p: Value = serde_json::from_str(&prep.stdout).unwrap();
    assert_eq!(p["prepared"], false);
    assert_eq!(rvm(p["blocking"].as_array().unwrap()).len(), 1);
    let l = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(l.result, "rejected");
    let messages = |fs: &[Value]| rvm(fs).iter().map(|f| f["message"].clone()).collect::<Vec<_>>();
    assert_eq!(messages(&l.blocking), messages(&after_findings), "the same finding, in the same words");
}

// TS: 'the policy is the target\'s committed one (with the local one), not the workspace\'s file; an invalid one is exit 2'
#[test]
fn the_policy_is_the_targets_committed_one_with_the_local_one() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    stale_call(&sb, true);
    // A work branch can't switch validation off for itself: neither check nor land reads its file.
    fs::create_dir_all(sb.wt("a").join(".mascc")).unwrap();
    fs::write(sb.wt("a").join(".mascc").join("policy.json"), to_json(&policy_json(&[(policy::VALIDATE, json!(false))]))).unwrap();
    commit_all(sb.wt("a"), "alice: no validation");
    assert_eq!(sb.mascc(&argv![cmd::CHECK, "--quiet"], sb.wt("a")).code, 1, "check judges with main's policy");
    assert_eq!(sb.mascc(cmd::DONE, sb.wt("a")).code, 1, "and so does prepare");
    // The local policy counts, for all three.
    write_local_policy(&sb, &policy_json(&[(policy::VALIDATE, json!(false))]));
    assert_eq!(sb.mascc(&argv![cmd::CHECK, "--quiet"], sb.wt("a")).code, 0, "the local policy turns validation off");
    write_local_policy_text(&sb, r#"{"version": 1, "landing": {"reads": "sometimes"}}"#);
    for c in [cmd::CHECK, cmd::DONE, cmd::LAND] {
        let r = sb.mascc(c, sb.wt("a"));
        assert_eq!(r.code, 2, "{}: {}", c.join(" "), r.stderr);
        let named = Regex::new(&format!(r"^mascc {}: .*policy\.json", c[0])).unwrap();
        assert!(named.is_match(&r.stderr), "{}", r.stderr);
    }
    write_local_policy(&sb, &policy_json(&[]));
    // As land: it doesn't land the call (maximal scope may land the policy commit alone, holding the rest).
    let l = land(&sb, sb.wt("a"), NO_ARGS);
    assert!([land::REJECTED, land::PARTIAL].contains(&l.result.as_str()), "{}", l.result);
    assert_eq!(rvm(&l.blocking).len(), 1, "{}", to_json(&Value::Array(l.blocking.clone())));
}

/// `check --live` as an agent reads it: a verdict first, then one group per other work, `path:lines`, no store terms
/// (snapshot ids, counters, `fix:` lines); `--verbose` has the full report. The exit code is as without it.
#[test]
fn live_text_a_verdict_first_then_one_group_per_other_work() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    ClaudeAgent::new(&sb, "cc-alice", sb.wt("a")).edit("pkg/geo.py", "    return w * h\n", "    return w * h * 1.0\n");
    ClaudeAgent::new(&sb, "cc-bob", sb.wt("b")).edit("pkg/geo.py", "    return w * h\n", "    return abs(w * h)\n");
    let r = sb.mascc(&argv![cmd::CHECK, "--live"], sb.wt("a"));
    let text = r.stdout.clone();
    let first = text.lines().next().unwrap_or("");
    // Both changed the same line, uncommitted: a high overlap, which blocks nothing now (land judges what landed)
    // and which whoever lands second has to resolve. The verdict says both.
    assert_eq!(
        first, "Nothing blocks your landing yet; 1 high-severity thing from 1 other work: whoever of you lands second will have to resolve it.",
        "{text}"
    );
    assert_eq!(r.code, 0, "the exit code says the same: {text}");
    assert!(Regex::new(r"\n\nwt-b \(branch b\):\n  pkg/geo\.py:\d+(-\d+)?  high  .*\[ww\]\n").unwrap().is_match(&text), "{text}");
    assert!(text.contains("`mascc diff --from b`"), "{text}");
    for jargon in ["snapshot", "observed", "fix:", "txn #", ":1:1", "opaque"] {
        assert!(!text.contains(jargon), "{jargon}: {text}");
    }
    let full = sb.mascc(&argv![cmd::CHECK, "--live", "--verbose"], sb.wt("a")).stdout;
    assert!(full.contains("snapshot") && full.contains("[ww]"), "{full}");
}
