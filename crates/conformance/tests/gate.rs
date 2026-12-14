//! Conformance: the landing check (`mascc land`) in detail: which policy governs a landing (the
//! target's, the local one), the landing checks (setup, checks, --accept and accumulated checks, landing.timeout),
//! large and deeply nested files, uncommitted changes, a clean landing as recorded, write skew and --force, textual
//! conflicts, the compare-and-swap on the target ref (main moving while the checks run: validated again,
//! --max-attempts), the --all queue, the rebase strategy, an invalid policy; and checkpoint attribution
//! (`check --checkpoints`).

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::scenario::{commit_all, is_ancestor};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Map, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n"),
    ("src/util.py", "from app import foo\n"),
    ("README.md", "# demo\n"),
];

fn files_with(extra: &[(&str, &str)]) -> Vec<(String, String)> {
    FILES.iter().chain(extra.iter()).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

fn assert_match(text: &str, pattern: &str) {
    assert!(re(pattern).is_match(text), "/{pattern}/ does not match: {text}");
}

/// `land --json` (exit 0 or 1): the whole report.
fn land_json(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[&str]) -> (i32, Value) {
    let r = sb.mascc(&argv![cmd::LAND, "--json", args], cwd);
    assert!(r.code == land::exit::LANDED || r.code == land::exit::REJECTED, "exit {}: {}{}", r.code, r.stderr, r.stdout);
    (r.code, serde_json::from_str(&r.stdout).expect("land JSON"))
}

fn first(out: &Value) -> &Value {
    &out["results"][0]
}

fn reason(out: &Value) -> String {
    first(out)["reason"].as_str().unwrap_or_else(|| panic!("no reason: {}", to_json(out))).to_string()
}

/// The local policy with a `landing` section (and other top-level keys).
fn landing_policy(sb: &Sandbox, landing: Value, extra: Value) {
    let mut o = Map::new();
    o.insert("landing".into(), landing);
    if let Value::Object(x) = extra {
        o.extend(x);
    }
    local_policy(sb, &Value::Object(o));
}

fn local_policy_file(sb: &Sandbox) -> PathBuf {
    sb.store_path().parent().unwrap().join("policy.json")
}

fn main_tip(sb: &Sandbox) -> String {
    git(&sb.main, &["rev-parse", "main"])
}

fn agent<'a>(sb: &'a Sandbox, who: &str) -> ClaudeAgent<'a> {
    ClaudeAgent::new(sb, who, if who == "alice" { sb.wt("a") } else { sb.wt("b") })
}

fn txn_status(sb: &Sandbox, branch: &str) -> Value {
    sb.sql("SELECT status FROM txn WHERE branch = ?", &[json!(branch)]).first().map(|r| r["status"].clone()).unwrap_or(Value::Null)
}

fn commit_results(sb: &Sandbox) -> Vec<Value> {
    sb.sql("SELECT result FROM commit_rec", &[]).into_iter().map(|r| r["result"].clone()).collect()
}

fn check_commands(res: &Value) -> Vec<String> {
    res["checks"].as_array().unwrap().iter().map(|c| c["command"].as_str().unwrap().to_string()).collect()
}

// ---------------------------------------------------------------- describe: 'land, the policy that governs it'

// TS: 'a policy deleted on the target is not revived by an older branch; local overrides still apply'
#[test]
fn policy_a_policy_deleted_on_the_target_is_not_revived_by_an_older_branch_local_overrides_still_apply() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).policy(json!({"version": 1, "landing": {"setup": ["exit 97"], "checks": ["exit 98"]}})));
    git(&sb.main, &["rm", "-q", ".mascc/policy.json"]);
    commit_all(&sb.main, "remove gate commands");
    landing_policy(&sb, json!({"checks": ["true # local check"]}), json!({}));
    agent(&sb, "alice").edit("README.md", "# demo", "# landed");
    commit_all(sb.wt("a"), "older branch");
    let (code, out) = land_json(&sb, sb.wt("a"), &[]);
    assert_eq!(code, 0, "{}", to_json(&out));
    assert_eq!(first(&out)["result"], land::LANDED);
    assert_eq!(check_commands(first(&out)), ["true # local check"]);
    assert_eq!(out["policySource"], local_policy_file(&sb).s());
    assert!(!sb.main.join(".mascc/policy.json").exists());
}

// TS: 'target policy checks govern an older branch, and output names the committed source'
#[test]
fn policy_target_policy_checks_govern_an_older_branch_and_output_names_the_committed_source() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let policy = json!({"version": 1, "landing": {"setup": ["true # target setup"], "checks": ["exit 31"], "scope": "whole"}});
    sb.write_file(&sb.main, ".mascc/policy.json", &to_json(&policy));
    commit_all(&sb.main, "require target check");
    agent(&sb, "alice").edit("README.md", "# demo", "# cannot bypass");
    commit_all(sb.wt("a"), "older branch without policy");
    let before = main_tip(&sb);
    let out = sb.mascc(cmd::LAND, sb.wt("a"));
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_match(&out.stdout, r"policy: main:\.mascc/policy.json \(target main\)");
    assert_match(&out.stdout, r"true # target setup");
    assert_match(&out.stdout, r"check failed: exit 31");
    assert_eq!(main_tip(&sb), before);
}

// TS: 'invalid target policy stops landing before the target moves'
#[test]
fn policy_invalid_target_policy_stops_landing_before_the_target_moves() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    sb.write_file(&sb.main, ".mascc/policy.json", "{ invalid");
    commit_all(&sb.main, "invalid target policy");
    agent(&sb, "alice").edit("README.md", "# demo", "# x");
    commit_all(sb.wt("a"), "x");
    let before = main_tip(&sb);
    let out = sb.mascc(cmd::LAND, sb.wt("a"));
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert_match(&out.stderr, r"main:\.mascc/policy.json: invalid JSON");
    assert_eq!(main_tip(&sb), before);
}

// TS: 'an invalid branch policy does not govern landing into a target with no policy'
#[test]
fn policy_an_invalid_branch_policy_does_not_govern_landing_into_a_target_with_no_policy() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    agent(&sb, "alice").edit("README.md", "# demo", "# branch policy");
    sb.write_file(sb.wt("a"), ".mascc/policy.json", "{ invalid branch gate");
    commit_all(sb.wt("a"), "invalid branch policy");
    let (code, out) = land_json(&sb, sb.wt("a"), &[]);
    assert_eq!(code, 0, "{}", to_json(&out));
    assert_eq!(out["policySource"], Value::Null);
    assert_eq!(first(&out)["result"], land::LANDED);
}

// TS: 'an invalid policy refuses to land rather than guessing'
#[test]
fn policy_an_invalid_policy_refuses_to_land_rather_than_guessing() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    fs::write(local_policy_file(&sb), r#"{"version": 1, "landing": {"reads": "sometimes"}}"#).unwrap();
    agent(&sb, "alice").edit("README.md", "# demo", "# z");
    commit_all(sb.wt("a"), "z");
    let res = sb.mascc(cmd::LAND, sb.wt("a"));
    assert_eq!(res.code, 2);
    assert_match(&res.stderr, r"landing\.reads");
}

// ---------------------------------------------------------------- describe: 'land, what it lands'

// TS: 'oversized source retains stale-read findings when resting analysis has to fall back to lines'
#[test]
fn lands_oversized_source_retains_stale_read_findings_when_resting_analysis_has_to_fall_back_to_lines() {
    let big = format!("export const rate = 1;\n//{}\n", "x".repeat(1024 * 1024));
    let sb = Sandbox::with(RepoOptions::new().files(&files_with(&[("large.ts", &big)])));
    landing_policy(&sb, json!({"scope": "whole"}), json!({}));
    let alice = agent(&sb, "alice");
    alice.read("large.ts");
    alice.edit("README.md", "# demo", "# uses old rate");
    commit_all(sb.wt("a"), "old read");
    sb.write_file(&sb.main, "large.ts", &format!("export const rate = 2;\n//{}\n", "x".repeat(1024 * 1024)));
    commit_all(&sb.main, "change rate");
    let (code, out) = land_json(&sb, sb.wt("a"), &[]);
    assert_eq!(code, 1);
    assert_eq!(first(&out)["result"], land::REJECTED);
    assert!(first(&out)["blocking"].as_array().unwrap().iter().any(|f| f["kind"] == finding::STALE_READ), "{}", to_json(&out));
}

// TS: 'large JSON, Markdown and TypeScript land with another transaction open and no parser errors'
#[test]
fn lands_large_json_markdown_and_typescript_land_with_another_transaction_open_and_no_parser_errors() {
    let sb = Sandbox::with(RepoOptions::new().files(&files_with(&[("large.ts", "export const initial = 1;\n")])));
    agent(&sb, "bob").read("large.ts");
    agent(&sb, "alice").edit("README.md", "# demo", "# large landing");
    let runs: Vec<Value> = (0..1004).map(|i| json!({"i": i, "result": "x".repeat(1100)})).collect();
    sb.write_file(sb.wt("a"), "runs.json", &serde_json::to_string_pretty(&Value::Array(runs)).unwrap());
    sb.write_file(sb.wt("a"), "report.md", &format!("# report\n{}", "benchmark result\n".repeat(70000)));
    let ts: String = (0..20000).map(|i| format!("export function f{i}(x: number): number {{ return x + {i}; }}\n")).collect();
    sb.write_file(sb.wt("a"), "large.ts", &ts);
    commit_all(sb.wt("a"), "large files");
    let out = sb.mascc(&argv![cmd::LAND, "--json"], sb.wt("a"));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let j: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(first(&j)["result"], land::LANDED);
    assert_eq!(out.stderr, "");
    assert_eq!(sb.read_file(&sb.main, "large.ts"), sb.read_file(sb.wt("a"), "large.ts"));
    assert_eq!(txn_status(&sb, "a"), "committed");
    assert_eq!(commit_results(&sb), vec![json!("landed")]);
}

// TS: 'deep TypeScript syntax cannot abort a landing during tree traversal'
#[test]
fn lands_deep_typescript_syntax_cannot_abort_a_landing_during_tree_traversal() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    agent(&sb, "alice").edit("README.md", "# demo", "# deep landing");
    sb.write_file(sb.wt("a"), "deep.ts", &format!("export const deep = {}0{};\n", "f(".repeat(10000), ")".repeat(10000)));
    commit_all(sb.wt("a"), "deep expression");
    let out = sb.mascc(&argv![cmd::LAND, "--json"], sb.wt("a"));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let j: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(first(&j)["result"], land::LANDED);
    assert_eq!(out.stderr, "");
}

fn untracked_local_hooks(all: bool) {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    agent(&sb, "alice").edit("README.md", "# demo", "# local hooks");
    commit_all(sb.wt("a"), "alice readme");
    for rel in [".claude/settings.local.json", ".codex/hooks.json"] {
        sb.write_file(sb.wt("a"), rel, "{}\n");
    }
    // A sibling file must not disappear with the untracked .codex directory.
    sb.write_file(sb.wt("a"), ".codex/notes.txt", "work\n");
    assert_match(&reason(&land_json(&sb, sb.wt("a"), &[]).1), r"uncommitted changes");
    if all {
        assert_eq!(land_json(&sb, &sb.main, &["--all"]).1["results"].as_array().unwrap().len(), 0);
    }
    fs::remove_file(sb.wt("a").join(".codex/notes.txt")).unwrap();
    sb.publish("a"); // a clone's change reaches `land --all` in the main checkout through what it publishes
    let status = git(sb.wt("a"), &["status", "--porcelain"]);
    assert!(re(r"\?\? .codex/").is_match(&status), "no exclude rule: the gate itself must filter: {status}");
    let (code, out) = if all { land_json(&sb, &sb.main, &["--all"]) } else { land_json(&sb, sb.wt("a"), &[]) };
    assert_eq!(code, 0);
    assert_eq!(first(&out)["result"], land::LANDED);
    assert_eq!(sb.read_file(&sb.main, "README.md"), "# local hooks\n");
}

// TS: 'untracked local hooks do not block landing; other files do'
#[test]
fn lands_untracked_local_hooks_do_not_block_landing_other_files_do() {
    untracked_local_hooks(false);
}

// TS: 'untracked local hooks do not block landing with --all; other files do'
#[test]
fn lands_untracked_local_hooks_do_not_block_landing_with_all_other_files_do() {
    untracked_local_hooks(true);
}

// TS: 'tracked hook file changes still block landing, even when excluded'
#[test]
fn lands_tracked_hook_file_changes_still_block_landing_even_when_excluded() {
    let sb = Sandbox::with(RepoOptions::new().files(&files_with(&[(".codex/hooks.json", "{}\n")])));
    agent(&sb, "alice").edit("README.md", "# demo", "# tracked hooks");
    commit_all(sb.wt("a"), "alice readme");
    fs::write(sb.main.join(".git").join("info").join("exclude"), "/.codex/hooks.json\n").unwrap();
    sb.write_file(sb.wt("a"), ".codex/hooks.json", "{\"user\": true}\n");
    assert_match(&reason(&land_json(&sb, sb.wt("a"), &[]).1), r"uncommitted changes");
    git(sb.wt("a"), &["add", ".codex/hooks.json"]);
    assert_match(&reason(&land_json(&sb, sb.wt("a"), &[]).1), r"uncommitted changes");
}

// --dry-run (would-land, main unchanged) is land.rs's first test.
// TS: 'a clean transaction lands: main advances (checked-out workspace updated), txn committed, recorded'
#[test]
fn lands_a_clean_transaction_lands_main_advances_checked_out_workspace_updated_txn_committed_recorded() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    agent(&sb, "alice").edit("README.md", "# demo", "# demo by alice");
    let tip = commit_all(sb.wt("a"), "alice readme");
    let before = main_tip(&sb);
    let res = sb.mascc(cmd::LAND, sb.wt("a"));
    assert_eq!(res.code, 0, "{}{}", res.stdout, res.stderr);
    assert_match(&res.stdout, r"validation {2}✓ no blocking findings");
    assert_match(&res.stdout, r"result {6}LANDED main →");
    assert!(is_ancestor(&sb.main, &tip, "main") && main_tip(&sb) != before);
    assert_eq!(sb.read_file(&sb.main, "README.md"), "# demo by alice\n", "main workspace fast-forwarded");
    assert_eq!(git(&sb.main, &["status", "--porcelain"]), "");
    assert_eq!(txn_status(&sb, "a"), "committed");
    assert_eq!(commit_results(&sb), vec![json!("landed")]);
    assert!(!git(&sb.main, &["worktree", "list"]).contains("candidates"), "candidate workspace cleaned up");
}

// TS: 'SI validation blocks write skew git would merge cleanly; the agent is notified; --force overrides'
#[test]
fn lands_si_validation_blocks_write_skew_git_would_merge_cleanly_the_agent_is_notified_force_overrides() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    landing_policy(&sb, json!({"reads": "snapshot"}), json!({})); // v2's write_skew finding (the default, read-set, is stale_reads.rs)
    agent(&sb, "bob").edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    commit_all(sb.wt("b"), "bob: foo signature");
    assert_eq!(sb.mascc(cmd::LAND, sb.wt("b")).code, 0);

    agent(&sb, "alice").edit("src/util.py", "from app import foo\n", "from app import foo\n\n\ndef twice(x):\n    return foo(foo(x))\n");
    commit_all(sb.wt("a"), "alice: twice");
    let before = main_tip(&sb);
    let (code, out) = land_json(&sb, sb.wt("a"), &[]);
    assert_eq!(code, 1);
    let res = first(&out);
    assert_eq!(res["result"], land::REJECTED);
    let kinds: Vec<&Value> = res["blocking"].as_array().unwrap().iter().map(|f| &f["kind"]).collect();
    assert_eq!(kinds, vec![&json!(finding::WRITE_SKEW)]);
    assert!(res["notified"].as_i64().unwrap() >= 1, "alice gets a notice explaining the rejection");
    assert_eq!(main_tip(&sb), before, "nothing landed");

    assert_eq!(first(&land_json(&sb, sb.wt("a"), &["--force"]).1)["result"], land::LANDED);
}

// TS: 'textual conflicts are rejected (with validation off, to reach the merge)'
#[test]
fn lands_textual_conflicts_are_rejected_with_validation_off_to_reach_the_merge() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    landing_policy(&sb, json!({"validate": false}), json!({}));
    agent(&sb, "bob").edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(sb.wt("b"), "bob");
    assert_eq!(sb.mascc(cmd::LAND, sb.wt("b")).code, 0);
    agent(&sb, "alice").edit("src/app.py", "RATE = 3", "RATE = 5");
    commit_all(sb.wt("a"), "alice");
    assert_eq!(first(&land_json(&sb, sb.wt("a"), &[]).1)["reason"], "textual conflict with main in src/app.py");
}

// TS: 'rebase strategy gives linear history; dirty workspaces are refused'
#[test]
fn lands_rebase_strategy_gives_linear_history_dirty_workspaces_are_refused() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    landing_policy(&sb, json!({"strategy": "rebase"}), json!({}));
    agent(&sb, "alice").edit("README.md", "# demo", "# linear");
    commit_all(sb.wt("a"), "alice linear");
    sb.write_file(sb.wt("a"), "scratch.txt", "wip\n");
    assert_match(&reason(&land_json(&sb, sb.wt("a"), &[]).1), r"uncommitted changes in the workspace");
    fs::remove_file(sb.wt("a").join("scratch.txt")).unwrap();
    assert_eq!(first(&land_json(&sb, sb.wt("a"), &[]).1)["result"], land::LANDED);
    assert_eq!(git(&sb.main, &["log", "--format=%P", "-1", "main"]).split(' ').count(), 1, "no merge commit");
    assert_eq!(git(&sb.main, &["log", "--format=%s", "-1", "main"]), "alice linear");
}

// TS: '--all is a merge queue: ready transactions land in order, each validated against the new main'
#[test]
fn lands_all_is_a_merge_queue_ready_transactions_land_in_order_each_validated_against_the_new_main() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    agent(&sb, "alice").edit("README.md", "# demo", "# demo\nalice\n");
    commit_all(sb.wt("a"), "alice");
    agent(&sb, "bob").edit("src/app.py", "RATE = 3", "RATE = 3  # bob");
    commit_all(sb.wt("b"), "bob");
    let res = sb.mascc(&argv![cmd::LAND, "--all"], &sb.main);
    assert_eq!(res.code, 0, "{}{}", res.stdout, res.stderr);
    assert_match(&res.stdout, r"2/2 landed");
    let log_text = git(&sb.main, &["log", "--first-parent", "--format=%s", "main"]);
    let log: Vec<&str> = log_text.split('\n').collect();
    let ia = log.iter().position(|s| re(r"^mascc: land a \(txn #\d+\)$").is_match(s));
    let ib = log.iter().position(|s| re(r"^mascc: land b \(txn #\d+\)$").is_match(s));
    let (Some(ia), Some(ib)) = (ia, ib) else { panic!("{}", log.join("\n")) };
    assert!(ib < ia, "alice committed first, so she landed first (bob's merge is newer)");
    assert_match(&sb.mascc(&argv![cmd::LAND, "--all"], &sb.main).stdout, r"nothing ready to land");
}

// ---------------------------------------------------------------- describe: 'land, the landing checks'

// TS: 'failing checks reject; setup runs first; accumulated --accept checks gate later landings'
#[test]
fn checks_failing_checks_reject_setup_runs_first_accumulated_accept_checks_gate_later_landings() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    landing_policy(&sb, json!({"setup": ["echo ready > .setup-done"], "checks": ["test -f .setup-done"]}), json!({}));
    // alice lands with an acceptance check that pins RATE
    agent(&sb, "alice").edit("README.md", "# demo", "# rate is 3");
    commit_all(sb.wt("a"), "alice");
    let (_, a) = land_json(&sb, sb.wt("a"), &["--accept", "grep -q 'RATE = 3' src/app.py"]);
    assert_eq!(first(&a)["result"], land::LANDED, "{}", to_json(&a));
    let sources: Vec<String> = first(&a)["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| format!("{}:{}", c["source"].as_str().unwrap(), c["ok"]))
        .collect();
    assert_eq!(sources, ["setup:true", "policy:true", "accept:true"]);
    let acc: Vec<&Value> = a["accumulated"].as_array().unwrap().iter().map(|c| &c["command"]).collect();
    assert_eq!(acc, vec![&json!("grep -q 'RATE = 3' src/app.py")]);

    // bob's unrelated-looking change breaks alice's acceptance check → rejected by the accumulated check
    agent(&sb, "bob").edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(sb.wt("b"), "bob");
    let (code, b) = land_json(&sb, sb.wt("b"), &[]);
    assert_eq!(code, 1);
    assert_match(&reason(&b), r"check failed: grep -q 'RATE = 3' src/app\.py");
    assert_eq!(first(&b)["checks"].as_array().unwrap().last().unwrap()["source"], "accumulated");

    // a plain failing check
    landing_policy(&sb, json!({"checks": ["exit 3"]}), json!({}));
    assert_match(&reason(&land_json(&sb, sb.wt("b"), &[]).1), r"check failed: exit 3 \(exit 3\)");
    assert!(!git(&sb.main, &["worktree", "list"]).contains("candidates"));
}

// TS: 'a check that hits landing.timeout is reported as timed out, not as failed'
#[test]
fn checks_a_check_that_hits_landing_timeout_is_reported_as_timed_out_not_as_failed() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    landing_policy(&sb, json!({"checks": ["sleep 5"], "timeout": "1s"}), json!({}));
    agent(&sb, "alice").edit("README.md", "# demo", "# slow");
    commit_all(sb.wt("a"), "alice");
    let (code, a) = land_json(&sb, sb.wt("a"), &[]);
    assert_eq!(code, 1);
    assert_eq!(first(&a)["reason"], "check timed out after 1s: sleep 5");
    let text = sb.mascc(cmd::LAND, sb.wt("a"));
    assert_match(&text.stdout, r"policy +✗ sleep 5 timed out after 1s \(");
    assert_match(&text.stdout, r"REJECTED: check timed out after 1s: sleep 5");
}

// ---------------------------------------------------------------- describe: 'land, compare-and-swap on the target ref'
// `mascc land` moves the target with a compare-and-swap from the tip it validated. When the target moves between the
// validation and the ref update, the landing validates again against the new tip; it never lands a stale validation.
// The tests move main from inside a landing check: after the validation, before the ref update.

const CAS_FILES: &[(&str, &str)] = &[
    ("src/app.py", "def foo(a):\n    return a * 2\n"),
    ("src/util.py", "from app import foo\n\nRATE = 3\n\n\ndef triple_foo(x):\n    return foo(x) * RATE\n"),
    ("README.md", "# demo\n"),
];

/// A landing check that, the first `times` times it runs, commits a change to main (in the main checkout) with `sed`.
fn moving_check(sb: &Sandbox, file: &str, sed: &str, times: u32) -> String {
    let dir = tempfile::Builder::new().prefix("cas-").tempdir_in(&sb.base).unwrap().keep();
    let d = dir.s();
    let script = dir.join("move.sh");
    let text = [
        "#!/bin/sh".to_string(),
        "set -e".to_string(),
        format!("n=$(cat \"{d}/count\" 2>/dev/null || echo 0)"),
        format!("[ \"$n\" -ge {times} ] && exit 0"),
        format!("echo $((n + 1)) > \"{d}/count\""),
        "unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE".to_string(),
        format!("cd \"{}\"", sb.main.s()),
        format!("sed -i.bak '{sed}' \"{file}\" && rm -f \"{file}.bak\""),
        "git -c user.name=t -c user.email=t@t commit -q -am \"move main $((n + 1))\"".to_string(),
    ]
    .join("\n");
    fs::write(&script, text).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script.s().to_string()
}

// TS: 'main moves during the checks: validated again against the new main, then landed on it'
#[test]
fn cas_main_moves_during_the_checks_validated_again_against_the_new_main_then_landed_on_it() {
    let sb = Sandbox::with(RepoOptions::new().files(CAS_FILES));
    landing_policy(&sb, json!({"checks": [moving_check(&sb, "README.md", "s/# demo/# demo, moved/", 1)]}), json!({}));
    agent(&sb, "alice").edit("src/app.py", "return a * 2", "return a * 3");
    commit_all(sb.wt("a"), "alice");
    let before = main_tip(&sb);
    let (code, out) = land_json(&sb, sb.wt("a"), &[]);
    assert_eq!(code, 0, "{}", to_json(&out));
    let res = first(&out);
    assert_eq!(res["result"], land::LANDED);
    assert_eq!(res["attempts"], 2);
    let validated = res["validatedAt"].as_array().unwrap();
    assert_eq!(validated.len(), 2, "one validation per attempt");
    assert_eq!(validated[0], before.as_str());
    let moved = validated[1].as_str().unwrap();
    assert_ne!(moved, before);
    assert_eq!(git(&sb.main, &["log", "-1", "--format=%s", moved]), "move main 1");
    assert_eq!(res["targetTip"], moved, "the candidate was built on the main it validated");
    assert_eq!(res["candidate"], main_tip(&sb).as_str());
    let candidate = res["candidate"].as_str().unwrap();
    assert_eq!(git(&sb.main, &["rev-parse", &format!("{candidate}^1")]), moved, "the ref moved from the validated tip");
    assert!(sb.read_file(&sb.main, "README.md").contains("moved"));
}

// TS: 'a concurrent commit landed by a check is preserved (gate.test.ts form)'
#[test]
fn cas_a_concurrent_commit_landed_by_a_check_is_preserved_gate_test_ts_form() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    // The check itself lands an unrelated commit on main the first time it runs: a concurrent landing.
    let mark = sb.base.join("moved");
    let check = format!(
        "[ -f '{m}' ] || (touch '{m}' && git -C '{main}' -c user.name=x -c user.email=x@x commit -q --allow-empty -m race)",
        m = mark.s(),
        main = sb.main.s()
    );
    landing_policy(&sb, json!({"checks": [check]}), json!({}));
    agent(&sb, "alice").edit("README.md", "# demo", "# a");
    commit_all(sb.wt("a"), "alice");
    let (_, out) = land_json(&sb, sb.wt("a"), &[]);
    let res = first(&out);
    assert_eq!(res["result"], land::LANDED);
    assert_eq!(res["attempts"], 2);
    assert!(git(&sb.main, &["log", "--format=%s", "-3", "main"]).contains("race"));
    let race = git(&sb.main, &["log", "--format=%H", "--grep=race", "-1", "main"]);
    assert!(is_ancestor(&sb.main, &race, "main"), "the concurrent commit is preserved");
}

// TS: 'the move brings a conflict only validation sees: rejected, main is not updated'
#[test]
fn cas_the_move_brings_a_conflict_only_validation_sees_rejected_main_is_not_updated() {
    let sb = Sandbox::with(RepoOptions::new().files(CAS_FILES));
    // landing.reads: snapshot: the stale read is a validation finding (not the resting rule on the candidate).
    landing_policy(
        &sb,
        json!({"checks": [moving_check(&sb, "src/util.py", "s/RATE = 3/RATE = 4/", 1)], "reads": "snapshot"}),
        json!({"rules": {"write_skew": ["error", {"direction": "incoming"}]}}),
    );
    let alice = agent(&sb, "alice");
    alice.read("src/util.py");
    alice.edit("src/app.py", "    return a * 2", "    from util import RATE\n    return a * RATE  # RATE from util"); // a use of util's RATE (imported)
    commit_all(sb.wt("a"), "alice");
    let (code, out) = land_json(&sb, sb.wt("a"), &[]);
    assert_eq!(code, 1, "{}", to_json(&out));
    let res = first(&out);
    assert_eq!(res["result"], land::REJECTED);
    assert!(res["blocking"].as_array().unwrap().iter().any(|f| f["kind"] == finding::STALE_READ), "{}", to_json(&res["blocking"]));
    assert_eq!(res["validatedAt"].as_array().unwrap().len(), 2);
    assert_eq!(git(&sb.main, &["log", "-1", "--format=%s", "main"]), "move main 1", "main stays at the concurrent commit");
}

// TS: 'a target that keeps moving: rejected after --max-attempts, main never updated from a stale validation'
#[test]
fn cas_a_target_that_keeps_moving_rejected_after_max_attempts_main_never_updated_from_a_stale_validation() {
    let sb = Sandbox::with(RepoOptions::new().files(CAS_FILES));
    landing_policy(&sb, json!({"checks": [moving_check(&sb, "README.md", "s/demo/demo+/", 99)]}), json!({}));
    agent(&sb, "alice").edit("src/app.py", "return a * 2", "return a * 3");
    commit_all(sb.wt("a"), "alice");
    let (code, out) = land_json(&sb, sb.wt("a"), &["--max-attempts", "3"]);
    assert_eq!(code, 1, "{}", to_json(&out));
    let res = first(&out);
    assert_eq!(res["result"], land::REJECTED);
    assert_match(&reason(&out), r"main kept moving: gave up after 3 attempts");
    assert_eq!(res["validatedAt"].as_array().unwrap().len(), 3);
    assert_eq!(git(&sb.main, &["log", "-1", "--format=%s", "main"]), "move main 3");
    assert!(!is_ancestor(&sb.main, "a", "main"), "alice's branch is not on main");
}

// ---------------------------------------------------------------- describe: 'checkpoint attribution (check --checkpoints)'
// Checkpoint attribution: each call is assigned to the branch commit whose work it is, across plain commits,
// uncommitted work, rebases and amends (`check --checkpoints`).

const CP_FILES: &[(&str, &str)] =
    &[("src/app.py", "def foo(a):\n    return a * 2\n"), ("src/util.py", "from app import foo\n"), ("README.md", "# demo\n")];

fn checkpoints(sb: &Sandbox) -> Value {
    sb.json(&argv![cmd::CHECK, "--checkpoints"], sb.wt("a"))["transactions"][0]["checkpoints"].clone()
}

fn shape(k: &Value) -> Value {
    Value::Array(k["checkpoints"].as_array().unwrap().iter().map(|c| json!([c["subject"], c["reads"], c["writes"]])).collect())
}

fn commit(wt: &Path, msg: &str, extra: &[&str]) {
    git(wt, &["add", "-A"]);
    git(wt, &argv!["commit", "-q", extra, "-m", msg]);
}

// TS: 'calls belong to the commit made after them; work after the last commit is uncommitted'
#[test]
fn checkpoints_calls_belong_to_the_commit_made_after_them_work_after_the_last_commit_is_uncommitted() {
    let sb = Sandbox::with(RepoOptions::new().files(CP_FILES));
    let alice = agent(&sb, "alice");
    alice.read("src/app.py");
    alice.edit("src/app.py", "a * 2", "a * 3");
    commit(&sb.wt("a"), "c1: foo triples", &[]);
    alice.read("src/util.py");
    alice.edit("src/util.py", "from app import foo\n", "from app import foo\n\nX = foo(1)\n");
    commit(&sb.wt("a"), "c2: X", &[]);
    alice.edit("README.md", "# demo", "# Demo");
    let k = checkpoints(&sb);
    assert_eq!(shape(&k), json!([["c1: foo triples", 1, 1], ["c2: X", 1, 1], ["(uncommitted)", 0, 1]]));
    let files: Vec<&Value> = k["checkpoints"].as_array().unwrap().iter().map(|c| &c["files"]).collect();
    assert_eq!(files, vec![&json!(["src/app.py"]), &json!(["src/util.py"]), &json!([])]);
    assert_eq!(k["remapped"], 0);
    assert_eq!(k["unplaced"], 0);
    let text = sb.mascc(&argv![cmd::CHECK, "--checkpoints"], sb.wt("a")).stdout;
    assert_match(&text, r"checkpoints since [0-9a-f]{7}:\n {4}[0-9a-f]{7} {2}c1: foo triples .*2 calls: 1 r, 1 w; src/app\.py");
}

// TS: 'after a rebase, calls made at old commits map to their copies'
#[test]
fn checkpoints_after_a_rebase_calls_made_at_old_commits_map_to_their_copies() {
    let sb = Sandbox::with(RepoOptions::new().files(CP_FILES));
    let alice = agent(&sb, "alice");
    alice.read("src/app.py");
    alice.edit("src/app.py", "a * 2", "a * 3");
    commit(&sb.wt("a"), "c1", &[]);
    alice.edit("src/util.py", "from app import foo\n", "from app import foo\n\nX = foo(1)\n");
    commit(&sb.wt("a"), "c2", &[]);
    // main moves on; alice rebases: c1 and c2 are replaced by copies
    sb.write_file(sb.wt("b"), "README.md", "# by bob\n");
    commit(&sb.wt("b"), "bob", &[]);
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    git(sb.wt("a"), &["rebase", "-q", "main"]);
    let k = checkpoints(&sb);
    assert_eq!(shape(&k), json!([["c1", 1, 1], ["c2", 0, 1]]));
    assert_eq!(k["remapped"], 1, "the call at old c1 is mapped to c1's copy, so it belongs to c2");
    assert_eq!(k["unplaced"], 0);
}

// TS: 'after an amend, calls made since the amended commit belong to its replacement'
#[test]
fn checkpoints_after_an_amend_calls_made_since_the_amended_commit_belong_to_its_replacement() {
    let sb = Sandbox::with(RepoOptions::new().files(CP_FILES));
    let alice = agent(&sb, "alice");
    alice.edit("src/app.py", "a * 2", "a * 3");
    commit(&sb.wt("a"), "c1", &[]);
    alice.edit("src/app.py", "a * 3", "a * 4"); // made at c1, folded into it by the amend
    commit(&sb.wt("a"), "c1", &["--amend"]);
    alice.edit("src/util.py", "from app import foo\n", "from app import foo\n\nX = foo(1)\n");
    commit(&sb.wt("a"), "c2", &[]);
    let k = checkpoints(&sb);
    assert_eq!(shape(&k), json!([["c1", 0, 2], ["c2", 0, 1]]));
    assert_eq!(k["remapped"], 1);
}

// TS: 'without --checkpoints the report has none'
#[test]
fn checkpoints_without_checkpoints_the_report_has_none() {
    let sb = Sandbox::with(RepoOptions::new().files(CP_FILES));
    agent(&sb, "alice").edit("src/app.py", "a * 2", "a * 3");
    assert!(sb.json(cmd::CHECK, sb.wt("a"))["transactions"][0].get("checkpoints").is_none());
}
