//! Conformance: anomalies `check` reports for a workspace's work, and the work's lifecycle.
//! - Snapshot isolation: overlapping writes (ww, first committer wins) and stale reads, at line and symbol precision;
//!   --live against other workspaces' uncommitted work; writes no hook saw (coverage).
//! - Lifecycle: work committed when its branch reaches main, aborted when its workspace goes, prepare / abort.
//! - Uncommitted reads: `diff --uncommitted` and warnings that show a peer's code are reads of the peer's work; the
//!   dirty_read finding, and the warning when that peer aborts.

use std::fs;
use std::path::Path;

use mascc_conformance::anomaly_kit::{check_report, findings, integrate, local_policy, only, read_lines, Finding};
use mascc_conformance::scenario::commit_all;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n"),
    ("src/util.py", "from app import foo\n\nRATE = 3\n\n\ndef triple_foo(x):\n    return foo(x) * RATE\n"),
    ("README.md", "# demo\n"),
];

const NONE: &[&str] = &[];

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES))
}

/// The report of the one open piece of work in a workspace.
fn work_report(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[&str]) -> Value {
    let out = check_report(sb, cwd, args);
    assert!(!out["transactions"][0].is_null(), "{}", to_json(&out));
    out["transactions"][0].clone()
}

fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    (ClaudeAgent::new(sb, "alice", sb.wt("a")), ClaudeAgent::new(sb, "bob", sb.wt("b")))
}

fn fs_of(rep: &Value) -> Vec<Finding> {
    rep["findings"].as_array().cloned().unwrap_or_default()
}

// ---------------------------------------------------------------- snapshot isolation (check)

// TS: 'first-committer-wins: overlapping lines vs the target are a high ww conflict'
#[test]
fn first_committer_wins_overlapping_lines_vs_the_target_are_a_high_ww_conflict() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py");
    alice.edit("src/app.py", "def foo(a):", "def double(a):");
    // bob changes the same line in his workspace, commits, and integrates first
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor=2):");
    integrate(&sb, sb.wt("b"), "b");

    let out = check_report(&sb, sb.wt("a"), NONE);
    assert!(out["lifecycle"].as_array().unwrap().iter().any(|c| c["change"] == "committed"), "bob's work is detected as committed");
    let rep = &out["transactions"][0];
    assert!(!rep.is_null());
    assert_eq!(rep["txn"]["branch"], "a");
    assert_eq!(rep["snapshot"]["concurrentCommits"].as_array().unwrap().len(), 1);
    let list = fs_of(rep);
    let wws = only(&list, finding::WW, Some("src/app.py"));
    let ww = wws.first().expect("a ww finding");
    assert_eq!(ww["severity"], "high");
    assert_eq!(ww["precision"], "lines");
    assert_eq!(json!([ww["lines"], ww["otherLines"]]), json!([[1, 1], [1, 1]]));
    assert!(!ww["callIds"].as_array().unwrap().is_empty());
    assert_eq!(only(&list, finding::STALE_READ, Some("src/app.py")).len(), 0, "ww dominates the stale read of the same file");

    let fail = sb.mascc(&argv![cmd::CHECK], sb.wt("a"));
    assert_eq!(fail.code, 1);
    assert!(re(r"src/app\.py:1:1 {2}high {2}you changed L1 and main changed L1.*\[ww\]").is_match(&fail.stdout), "{}", fail.stdout);
}

// TS: 'disjoint lines in the same file are a low ww finding'
#[test]
fn disjoint_lines_in_the_same_file_are_a_low_ww_finding() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit("src/app.py", "def foo(a):", "def foo(a):  # alice");
    bob.edit("src/app.py", "    return foo(1) + foo(2)", "    return foo(1) + foo(3)");
    integrate(&sb, sb.wt("b"), "b");
    let list = fs_of(&work_report(&sb, sb.wt("a"), NONE));
    let ww = &only(&list, finding::WW, Some("src/app.py"))[0];
    assert_eq!(ww["severity"], "low");
    assert_eq!(json!([ww["lines"], ww["otherLines"]]), json!([[1, 1], [6, 6]]));
}

// TS: 'stale read: alice read lines the target changed and her change uses them (write skew shape) → high'
#[test]
fn stale_read_alice_read_lines_the_target_changed_and_her_change_uses_them_write_skew_shape_high() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/util.py"); // reads RATE = 3 (L3) among L1-7
    // A use of util's RATE: imported from util (a same-named name that isn't util's is not a use).
    alice.edit("src/app.py", "    return a * 2", "    from util import RATE\n    return a * RATE  # RATE from util");
    bob.edit("src/util.py", "RATE = 3", "RATE = 4");
    integrate(&sb, sb.wt("b"), "b");
    let list = fs_of(&work_report(&sb, sb.wt("a"), NONE));
    let s = only(&list, finding::STALE_READ, Some("src/util.py"));
    let s = s.first().expect("a stale read");
    assert_eq!(s["severity"], "high", "alice's change uses RATE, which main changed");
    assert_eq!(s["precision"], "symbol");
    assert_eq!(s["otherLines"], json!([3, 3]));
    assert_eq!(only(&list, finding::WW, None).len(), 0, "write sets are disjoint: SI alone would allow this");
}

// TS: 'stale read outside the lines read is low; reading the target version is not stale'
#[test]
fn stale_read_outside_the_lines_read_is_low_reading_the_target_version_is_not_stale() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    read_lines(&alice, "src/util.py", 6, 2); // L6-7 only
    bob.edit("src/util.py", "RATE = 3", "RATE = 4"); // L3
    integrate(&sb, sb.wt("b"), "b");
    let rep = work_report(&sb, sb.wt("a"), NONE);
    assert_eq!(only(&fs_of(&rep), finding::STALE_READ, Some("src/util.py"))[0]["severity"], "low");

    // a rebase onto main makes her snapshot current
    git(sb.wt("a"), &["rebase", "-q", "main"]);
    read_lines(&alice, "src/util.py", 6, 2);
    let rep = work_report(&sb, sb.wt("a"), NONE);
    assert_eq!(rep["refreshes"], 1, "the rebase is recorded as a snapshot refresh");
    assert_eq!(rep["snapshot"]["concurrentCommits"].as_array().unwrap().len(), 0);
    assert_eq!(only(&fs_of(&rep), finding::STALE_READ, None).len(), 0, "nothing concurrent since the refreshed snapshot");
}

// TS: 'reads with no writes are medium by lines, and low by symbol for a whole-file read'
#[test]
fn reads_with_no_writes_are_medium_by_lines_and_low_by_symbol_for_a_whole_file_read() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/util.py");
    bob.edit("src/util.py", "RATE = 3", "RATE = 5");
    integrate(&sb, sb.wt("b"), "b");
    assert_eq!(
        only(&fs_of(&work_report(&sb, sb.wt("a"), NONE)), finding::STALE_READ, Some("src/util.py"))[0]["severity"],
        "low",
        "no changes of hers use RATE"
    );
    local_policy(&sb, &policy_json(&[(policy::STALE_READS, json!("lines"))]));
    assert_eq!(only(&fs_of(&work_report(&sb, sb.wt("a"), NONE)), finding::STALE_READ, Some("src/util.py"))[0]["severity"], "medium");
}

// TS: "--live compares with other workspaces' uncommitted work"
#[test]
fn live_compares_with_other_workspaces_uncommitted_work() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/util.py");
    alice.edit("src/app.py", "def foo(a):", "def double(a):");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, k=1):"); // uncommitted
    bob.edit("src/util.py", "RATE = 3", "RATE = 9"); // uncommitted
    let plain = work_report(&sb, sb.wt("a"), NONE);
    assert_eq!(fs_of(&plain).iter().filter(|f| f["live"] == true).count(), 0, "without --live nothing in flight is reported");
    let live = fs_of(&work_report(&sb, sb.wt("a"), &["--live"]));
    let ww = live
        .iter()
        .find(|f| f["live"] == true && f["kind"] == finding::WW && f["path"] == "src/app.py")
        .expect("a live ww");
    assert_eq!(ww["severity"], "high");
    assert_eq!(Path::new(ww["other"]["workspace"].as_str().unwrap()).file_name().unwrap().s(), "wt-b");
    let sr = live
        .iter()
        .find(|f| f["live"] == true && f["kind"] == finding::STALE_READ && f["path"] == "src/util.py")
        .expect("a live stale read");
    assert_eq!(sr["otherLines"], json!([3, 3]));
}

// TS: 'unobserved writes: files changed without a recorded write are reported in coverage'
#[test]
fn unobserved_writes_files_changed_without_a_recorded_write_are_reported_in_coverage() {
    let sb = sandbox();
    agents(&sb).0.edit("src/app.py", "def foo(a):", "def double(a):");
    sb.write_file(sb.wt("a"), "generated.txt", "made by a script\n"); // no hook saw this
    assert_eq!(work_report(&sb, sb.wt("a"), NONE)["coverage"]["unobservedWrites"], json!(["generated.txt"]));
}

// ---------------------------------------------------------------- work lifecycle (check)

fn committed(out: &Value) -> bool {
    out["lifecycle"].as_array().unwrap().iter().any(|c| c["change"] == "committed")
}

// TS: 'untracked local hook settings allow completion, but other untracked files keep the work open'
#[test]
fn untracked_local_hook_settings_allow_completion_but_other_untracked_files_keep_the_work_open() {
    let sb = sandbox();
    agents(&sb).1.edit("README.md", "# demo", "# Demo");
    integrate(&sb, sb.wt("b"), "b");
    for rel in [".claude/settings.local.json", ".codex/hooks.json"] {
        sb.write_file(sb.wt("b"), rel, "{}\n");
    }
    sb.write_file(sb.wt("b"), ".codex/notes.txt", "draft\n");
    assert!(!committed(&check_report(&sb, sb.wt("b"), NONE)));
    fs::remove_file(sb.wt("b").join(".codex/notes.txt")).unwrap();
    assert!(committed(&check_report(&sb, sb.wt("b"), NONE)));
}

// TS: 'integration commits the work, new work opens after it; a removed workspace aborts its work'
#[test]
fn integration_commits_the_work_new_work_opens_after_it_a_removed_workspace_aborts_its_work() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    bob.edit("README.md", "# demo", "# Demo");
    integrate(&sb, sb.wt("b"), "b");
    let first = check_report(&sb, sb.wt("b"), NONE);
    let c = first["lifecycle"].as_array().unwrap().iter().find(|c| c["change"] == "committed").cloned();
    assert!(c.is_some_and(|c| !c["txnId"].is_null()));
    assert_eq!(first["transactions"].as_array().unwrap().len(), 0, "no open work in wt-b after integration");
    bob.edit("README.md", "# Demo", "# Demo 2");
    assert_eq!(check_report(&sb, sb.wt("b"), NONE)["transactions"].as_array().unwrap().len(), 1, "the next call opened new work");

    alice.edit("README.md", "# demo", "# alice");
    sb.remove_workspace("a");
    assert!(check_report(&sb, &sb.main, &["--all"])["lifecycle"].as_array().unwrap().iter().any(|c| c["change"] == "aborted"));
}

// TS: 'a branch rebased cleanly and then merged is committed (its rebased commits are its own)'
#[test]
fn a_branch_rebased_cleanly_and_then_merged_is_committed() {
    // A clean rebase leaves only "rebase (finish)" in the branch's reflog.
    let sb = sandbox();
    agents(&sb).1.edit("README.md", "# demo", "# Demo");
    commit_all(sb.wt("b"), "bob readme");
    sb.write_file(&sb.main, "MAIN.md", "main\n");
    commit_all(&sb.main, "main moves");
    git(sb.wt("b"), &["rebase", "-q", "main"]);
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    assert!(committed(&check_report(&sb, &sb.main, &["--all"])));
}

// TS: 'a branch with no commits of its own is not "committed" just because main contains its base'
#[test]
fn a_branch_with_no_commits_of_its_own_is_not_committed_just_because_main_contains_its_base() {
    let sb = sandbox();
    agents(&sb).0.read("README.md");
    let out = check_report(&sb, sb.wt("a"), NONE);
    assert_eq!(out["lifecycle"].as_array().unwrap().len(), 0);
    assert_eq!(out["transactions"][0]["txn"]["status"], "open");
}

// TS: 'explicit prepare / abort'
#[test]
fn explicit_prepare_abort() {
    let sb = sandbox();
    let (alice, _) = agents(&sb);
    alice.read("README.md");
    let c = sb.mascc(cmd::DONE, sb.wt("a"));
    assert_eq!(c.code, 0, "{}", c.stderr);
    assert!(re("prepared").is_match(&c.stdout), "{}", c.stdout);
    let a = sb.mascc(&argv![cmd::DROP, "--reason", "experiment"], sb.wt("a"));
    assert!(re("aborted").is_match(&a.stdout), "prepared work is still open: abort ends it");
    assert_eq!(sb.mascc(cmd::DROP, sb.wt("a")).code, 2, "nothing open any more (exit 2, as prepare: spec/gaps.md \"CLI exit codes\")");
    alice.read("README.md");
    assert!(re("aborted").is_match(&sb.mascc(cmd::DROP, sb.wt("a")).stdout), "the next call started new work");
}

// ---------------------------------------------------------------- uncommitted reads

const PEEK_FILES: &[(&str, &str)] = &[
    ("README.md", "# demo\n"),
    ("src/app.py", "def foo(a):\n    return a * 2\n"),
    ("src/util.py", "from app import foo\n\n\ndef triple(x):\n    return foo(x) * 3\n"),
];

fn open_work(sb: &Sandbox, wt: &Path) -> i64 {
    sb.sql("SELECT id FROM txn_workspace WHERE locator = ? AND status = 'open'", &[json!(wt.s())])[0]["id"].as_i64().unwrap()
}

fn parse(s: &Value) -> Value {
    serde_json::from_str(s.as_str().unwrap()).unwrap()
}

#[test]
fn a_read_of_the_peers_file_is_a_read_of_uncommitted_data_naming_the_peer_work_check_reports_the_dirty_read_once_the_code_uses_it() {
    let sb = Sandbox::with(RepoOptions::new().files(PEEK_FILES));
    let (alice, bob) = agents(&sb);
    alice.start();
    bob.start();
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor=1):");
    // A look with diff --uncommitted is no read (looking is not depending).
    assert_eq!(sb.mascc(&argv![cmd::PEEK, "foo"], sb.wt("a")).code, 0);
    assert!(sb.sql("SELECT 1 FROM access WHERE mode = 'peek'", &[]).is_empty());
    // A Read of bob's file inside his workspace is one.
    alice.read(sb.wt("b").join("src/app.py").s());
    let bob_txn = open_work(&sb, &sb.wt("b"));
    let alice_txn = open_work(&sb, &sb.wt("a"));
    let reads = sb.sql("SELECT a.detail_json, c.txn_id FROM access a JOIN call c ON c.id = a.call_id WHERE a.mode = 'peek'", &[]);
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0]["txn_id"], alice_txn);
    assert_eq!(parse(&reads[0]["detail_json"])["peer_txn"], bob_txn, "the read names the peer work");

    // Reading alone is no dirty read: check stays clean.
    assert_eq!(only(&findings(&sb, sb.wt("a"), NONE), finding::DIRTY_READ, None).len(), 0);
    // alice's code now uses bob's new parameter: a dirty read of bob's work, and it blocks.
    alice.edit("src/util.py", "return foo(x) * 4", "return foo(x, factor=2) * 4");
    let out = sb.mascc(&argv![cmd::CHECK, "--json"], sb.wt("a"));
    assert_eq!(out.code, 1, "{}", out.stdout);
    let report: Value = serde_json::from_str(&out.stdout).unwrap();
    let dirty = only(report["transactions"][0]["findings"].as_array().unwrap(), finding::DIRTY_READ, None);
    assert_eq!(dirty.len(), 1, "{}", to_json(&Value::Array(dirty.clone())));
    assert_eq!(dirty[0]["other"]["txnId"], bob_txn);
    assert!(
        re(r"your code uses foo as agent bob .* in work that hasn't landed \(you read their version\)")
            .is_match(dirty[0]["message"].as_str().unwrap()),
        "{}",
        dirty[0]["message"]
    );
}

// TS: "a warning that shows a peer's code is an uncommitted read: an abort of that peer warns the reader"
#[test]
fn a_warning_that_shows_a_peers_code_is_an_uncommitted_read_an_abort_of_that_peer_warns_the_reader() {
    let sb = Sandbox::with(RepoOptions::new().files(PEEK_FILES));
    let (alice, bob) = agents(&sb);
    alice.start();
    bob.start();
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4"); // alice calls foo
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    let next = alice.read("README.md");
    assert!(re(r"Now: `def foo\(a, factor\)`").is_match(&next.context), "the warning shows bob's code: {}", next.context);
    let bob_txn = open_work(&sb, &sb.wt("b"));
    let peeks = sb.sql("SELECT peer_txn, source, symbol FROM peek", &[]);
    let got: Vec<Value> = peeks.iter().map(|p| json!([p["peer_txn"], p["source"], p["symbol"]])).collect();
    assert_eq!(Value::Array(got), json!([[bob_txn, "warning", "foo"]]));
    let access = sb.sql("SELECT detail_json FROM access WHERE mode = 'peek'", &[]);
    assert_eq!(parse(&access[0]["detail_json"])["via"], "warning");

    let dropped = sb.mascc(cmd::DROP, sb.wt("b"));
    assert!(re("warned the agents of 1 work").is_match(&dropped.stdout), "{}", dropped.stdout);
    let after = alice.read("README.md");
    assert!(
        re(&format!(r"txn #{bob_txn}, agent bob .* was aborted.*You read its uncommitted changes: foo \(src/app\.py\)")).is_match(&after.context),
        "{}",
        after.context
    );
}
