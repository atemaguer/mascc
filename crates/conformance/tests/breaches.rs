//! Conformance: isolation violations (an agent reaching into another workspace, two sessions sharing one) and coverage
//! (what mascc observed, and the opaque finding for Bash it couldn't analyze), as `check --json` reports them for
//! histories recorded through the hook. Call ids are those of `log --json`.

use std::fs;
use std::path::Path;

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const SA: &str = "aaaaaaaa-1111-4000-8000-000000000001";
const SB: &str = "bbbbbbbb-2222-4000-8000-000000000002";

/// The `check --json` report of the work in `wt` (one transaction).
fn report(sb: &Sandbox, wt: &Path) -> Value {
    let r = sb.json_codes(cmd::CHECK, wt, &[0, 1]);
    let mine: Vec<Value> =
        r["transactions"].as_array().unwrap().iter().filter(|t| t["txn"]["workspace_root"] == wt.s()).cloned().collect();
    assert_eq!(mine.len(), 1, "one txn for {}", wt.display());
    mine.into_iter().next().unwrap()
}

fn findings(t: &Value) -> Vec<Value> {
    t["findings"].as_array().cloned().unwrap_or_default()
}

fn violations(t: &Value) -> Vec<Value> {
    findings(t)
        .into_iter()
        .filter(|f| f["kind"] == finding::ISOLATION_VIOLATION || f["kind"] == finding::OPAQUE)
        .collect()
}

/// Call ids (`log --json` ids) of the tool calls, by tool_use_id.
fn call_ids(sb: &Sandbox, calls: &[&CallResult]) -> Vec<Value> {
    let log = sb.json(cmd::LOG, &sb.main);
    calls
        .iter()
        .map(|c| {
            let row = log.as_array().unwrap().iter().find(|l| l["tool_use_id"] == c.tool_use_id.as_str());
            row.unwrap_or_else(|| panic!("{}", c.tool_use_id))["id"].clone()
        })
        .collect()
}

/// Read any file by absolute path (possibly in another workspace).
fn read_abs(a: &ClaudeAgent, file: &Path) -> CallResult {
    a.call("Read", json!({"file_path": file.s()}), || json!({"type": "text", "file": {"filePath": file.s(), "content": ""}}))
}

/// A tool call that fails: PreToolUse, then PostToolUseFailure.
fn failing(sb: &Sandbox, session: &str, cwd: &Path, tool: &str, input: Value, error: &str, id: &str) {
    let base = json!({"session_id": session, "cwd": cwd.s(), "tool_name": tool, "tool_input": input, "tool_use_id": id,
                      "transcript_path": sb.home.join("t.jsonl").s()});
    let mut pre = base.clone();
    pre["hook_event_name"] = json!("PreToolUse");
    sb.hook(&pre);
    let mut post = base;
    post["hook_event_name"] = json!("PostToolUseFailure");
    post["error"] = json!(error);
    sb.hook(&post);
}

fn bash_out() -> Value {
    json!({"stdout": "src\n", "stderr": "", "interrupted": false, "isImage": false})
}

/// A finding without its level and asOf, as canonical text.
fn sans_level(f: &Value) -> String {
    let mut o = f.as_object().unwrap().clone();
    o.remove("level");
    o.remove("asOf");
    stable(&Value::Object(o))
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

// describe: 'conformance: cross-workspace violations'

// TS: 'reads are medium, writes are high, grouped per (path, workspace)'
#[test]
fn reads_are_medium_writes_are_high_grouped_per_path_workspace() {
    let sb = Sandbox::new();
    let a = ClaudeAgent::new(&sb, SA, sb.wt("a"));
    let other_app = sb.wt("b").join("src/app.py");
    let readme = sb.wt("b").join("README.md");
    let c0 = read_abs(&a, &other_app);
    let c1 = read_abs(&a, &other_app);
    let c2 = read_abs(&a, &readme);
    a.read("README.md"); // own workspace: fine
    let content = "# hijacked\n";
    let c4 = a.call("Write", json!({"file_path": readme.s(), "content": content}), || {
        fs::write(&readme, content).unwrap();
        json!({"type": "update", "filePath": readme.s(), "content": content, "structuredPatch": []})
    });
    let ids = call_ids(&sb, &[&c0, &c1, &c2, &c4]);

    let t = report(&sb, &sb.wt("a"));
    let all = findings(&t);
    let cross: Vec<&Value> = all.iter().filter(|f| f["kind"] == finding::ISOLATION_VIOLATION && f["violation"] == "cross_workspace").collect();
    assert_eq!(cross.len(), 2, "{}", to_json(&Value::Array(all.clone())));
    let app = cross.iter().find(|f| f["path"] == "src/app.py").unwrap();
    assert_eq!(
        sans_level(app),
        stable(&json!({
            "kind": finding::ISOLATION_VIOLATION,
            "violation": "cross_workspace",
            "severity": "medium",
            "txnId": t["txn"]["id"],
            "path": "src/app.py",
            "lines": null,
            "otherLines": null,
            "precision": "file",
            "live": false,
            "other": {"workspace": sb.wt("b").s()},
            "callIds": [ids[0], ids[1]],
            "message": "read src/app.py from workspace wt-b (another agent's uncommitted snapshot)",
        }))
    );
    let rd = cross.iter().find(|f| f["path"] == "README.md").unwrap();
    assert_eq!(rd["severity"], "high");
    assert_eq!(rd["callIds"], json!([ids[2], ids[3]]));
    assert!(re(r"^read and wrote README\.md from workspace wt-b").is_match(rd["message"].as_str().unwrap()), "{}", rd["message"]);
}

// workspaces.allow_reads: reads (and searches) the task needs outside the workspace (a brief, the design document in the
// main checkout) are not violations. Globs match the path relative to the main checkout, or the absolute path. Writes,
// and reads of other files, still are; with no setting, every read is (as above).
#[test]
fn allowed_reads_outside_the_workspace_are_not_violations() {
    let sb = Sandbox::new();
    let a = ClaudeAgent::new(&sb, SA, sb.wt("a"));
    let design = sb.main.join("PLAN.md");
    let brief = sb.main.join(".briefs/t1.md");
    let app = sb.main.join("src/app.py");
    let other_readme = sb.wt("b").join("README.md");
    read_abs(&a, &design);
    read_abs(&a, &brief);
    read_abs(&a, &app);
    read_abs(&a, &other_readme);
    a.call("Grep", json!({"pattern": "task", "path": sb.main.join(".briefs").s()}), || {
        json!({"mode": "files_with_matches", "filenames": [brief.s()], "numFiles": 1})
    });
    let paths = |t: &Value| -> Vec<String> {
        let mut v: Vec<String> = findings(t)
            .iter()
            .filter(|f| f["violation"] == "cross_workspace")
            .map(|f| format!("{} {}", f["path"].as_str().unwrap_or("-"), f["severity"].as_str().unwrap()))
            .collect();
        v.sort();
        v
    };
    // No setting: all of them.
    let before = paths(&report(&sb, &sb.wt("a")));
    assert_eq!(before, ["- medium", ".briefs/t1.md medium", "PLAN.md medium", "README.md medium", "src/app.py medium"], "{before:?}");
    anomaly_kit::local_policy(
        &sb,
        &json!({"workspaces": {"allow_reads": ["PLAN.md", ".briefs/**", format!("{}/README.md", sb.wt("b").s())]}}),
    );
    assert_eq!(paths(&report(&sb, &sb.wt("a"))), ["src/app.py medium"]);
    // A write to an allowed file is still a violation (high).
    let content = "# changed\n";
    a.call("Write", json!({"file_path": design.s(), "content": content}), || {
        json!({"type": "update", "filePath": design.s(), "content": content, "structuredPatch": []})
    });
    let t = report(&sb, &sb.wt("a"));
    assert_eq!(paths(&t), ["PLAN.md high", "src/app.py medium"]);
    let d = findings(&t).into_iter().find(|f| f["path"] == "PLAN.md").unwrap();
    assert!(re(r"^wrote PLAN\.md from workspace ").is_match(d["message"].as_str().unwrap()), "{}", d["message"]);
}

// TS: 'no violation when an agent stays in its own workspace'
#[test]
fn no_violation_when_an_agent_stays_in_its_own_workspace() {
    let sb = Sandbox::new();
    let a = ClaudeAgent::new(&sb, SA, sb.wt("a"));
    let b = ClaudeAgent::new(&sb, SB, sb.wt("b"));
    a.read("src/app.py");
    a.call("Grep", json!({"pattern": "foo", "path": sb.wt("a").s()}), || json!({"mode": "files_with_matches", "filenames": [], "numFiles": 0}));
    b.read("src/app.py");
    assert_eq!(violations(&report(&sb, &sb.wt("a"))), Vec::<Value>::new());
    assert_eq!(violations(&report(&sb, &sb.wt("b"))), Vec::<Value>::new());
}

// describe: 'conformance: shared-workspace violations'

// TS: 'overlapping top-level sessions in one workspace'
#[test]
fn overlapping_top_level_sessions_in_one_workspace() {
    let sb = Sandbox::new();
    let a = ClaudeAgent::new(&sb, SA, sb.wt("a")).env(env::AGENT, "alice");
    let mut b = ClaudeAgent::new(&sb, SB, sb.wt("a"));
    a.start();
    a.read("src/app.py"); // A starts
    let b_call = b.read("src/app.py"); // B runs
    a.read("src/app.py"); // A continues
    b.cwd = sb.wt("b");
    b.read("README.md"); // B elsewhere: other txn
    let b_id = call_ids(&sb, &[&b_call]).remove(0);

    let t = report(&sb, &sb.wt("a"));
    let fs_ = violations(&t);
    assert_eq!(fs_.len(), 1, "{}", to_json(&Value::Array(fs_.clone())));
    let f = &fs_[0];
    assert_eq!(f["kind"], finding::ISOLATION_VIOLATION);
    assert_eq!(f["violation"], "shared_workspace");
    assert_eq!(f["severity"], "medium");
    assert_eq!(f["txnId"], t["txn"]["id"]);
    assert_eq!(f["path"], Value::Null);
    assert_eq!(f["lines"], Value::Null);
    assert_eq!(f["otherLines"], Value::Null);
    assert_eq!(f["live"], false);
    assert_eq!(f["other"], json!({"sessionId": SB}));
    // The overlap window is B's single call, which lies inside A's interval.
    assert_eq!(f["callIds"], json!([b_id]));
    let message = f["message"].as_str().unwrap();
    assert!(re(r"aaaaaaaa \(alice\)").is_match(message), "{message}");
    assert!(re("bbbbbbbb").is_match(message), "{message}");
    assert!(re("read-uncommitted").is_match(message), "{message}");
}

// TS: 'sessions that work one after another are fine'
#[test]
fn sessions_that_work_one_after_another_are_fine() {
    let sb = Sandbox::new();
    let a = ClaudeAgent::new(&sb, SA, sb.wt("a"));
    let b = ClaudeAgent::new(&sb, SB, sb.wt("a"));
    a.read("src/app.py");
    a.read("src/app.py");
    b.read("src/app.py");
    b.read("src/app.py");
    assert_eq!(violations(&report(&sb, &sb.wt("a"))), Vec::<Value>::new());
}

// TS: 'subagent activity overlapping its parent is part of the parent'
#[test]
fn subagent_activity_overlapping_its_parent_is_part_of_the_parent() {
    let sb = Sandbox::new();
    let a = ClaudeAgent::new(&sb, SA, sb.wt("a"));
    a.read("src/app.py");
    ClaudeAgent::new(&sb, SA, sb.wt("a")).agent_id("agent-1").read("src/app.py");
    ClaudeAgent::new(&sb, SA, sb.wt("a")).agent_id("agent-2").read("src/app.py");
    a.read("src/app.py");
    let rows = sb.sql("SELECT COUNT(*) AS n FROM session", &[]);
    assert_eq!(rows[0]["n"], 3);
    assert_eq!(violations(&report(&sb, &sb.wt("a"))), Vec::<Value>::new());
}

// describe: 'conformance: coverage'

// TS: 'counts calls, failures, accesses and Bash calls; opaque only with Bash'
#[test]
fn counts_calls_failures_accesses_and_bash_calls_opaque_only_with_bash() {
    let sb = Sandbox::new();
    let wt = sb.wt("a");
    let a = ClaudeAgent::new(&sb, SA, &wt);
    let file = wt.join("src/app.py");
    a.read("src/app.py");
    failing(&sb, SA, &wt, "Read", json!({"file_path": wt.join("missing.py").s()}), "File does not exist.", "toolu_cov_fail_1");
    a.call("Glob", json!({"pattern": "**/*.py"}), || json!({"filenames": [file.s()], "numFiles": 1}));
    a.edit("src/app.py", "return a", "return a + 1");

    let t = report(&sb, &wt);
    let c = &t["coverage"];
    assert_eq!(c["calls"], 4);
    assert_eq!(c["failedCalls"], 1);
    assert_eq!(c["reads"], 1);
    assert!(c["predicates"].as_i64().unwrap() >= 1);
    assert_eq!(c["writes"], 1);
    assert_eq!(c["execCalls"], 0);
    assert_eq!(findings(&t).iter().filter(|f| f["kind"] == finding::OPAQUE).count(), 0);

    a.bash("python3 build.py", String::new);
    failing(&sb, SA, &wt, "Bash", json!({"command": "make lint"}), "Exit code 2", "toolu_cov_fail_2");
    a.call("Bash", json!({"command": "cat $(git ls-files)"}), bash_out);
    // Fully understood by the shell analyzer: not opaque, so not counted.
    a.call("Bash", json!({"command": "ls && make"}), bash_out);
    let t = report(&sb, &wt);
    let c = &t["coverage"];
    assert_eq!(c["calls"], 8);
    assert_eq!(c["failedCalls"], 2);
    assert_eq!(c["execCalls"], 3, "the understood `ls && make` is not counted; the failed `make lint` is");
    let opaque: Vec<Value> = findings(&t).into_iter().filter(|f| f["kind"] == finding::OPAQUE).collect();
    assert_eq!(opaque.len(), 1);
    assert_eq!(
        sans_level(&opaque[0]),
        stable(&json!({
            "kind": finding::OPAQUE,
            "severity": "info",
            "txnId": t["txn"]["id"],
            "path": null,
            "lines": null,
            "otherLines": null,
            "precision": "unknown",
            "live": false,
            "other": null,
            "callIds": [],
            "message": "3 Bash calls mascc couldn't fully analyze: their reads are unobservable, so stale-read checks may miss dependencies",
        }))
    );
}

// Writes outside the workspace that the instructions ask for (a worker keeps its notes in the main
// checkout's gitignored private/notes/<task>.md). A write to a path the main checkout's git ignores is a warning
// (low) that never blocks the landing; `workspaces.allow_writes` (globs, matched as allow_reads) allows a write
// outright, and a read of the same file with it. Any other write outside the workspace is still high and blocks.
#[test]
fn writes_the_main_checkout_ignores_warn_and_allow_writes_allows_them() {
    use mascc_conformance::scenario::land;
    let files = [("src/app.py", "def foo(a):\n    return a\n"), (".gitignore", "private/notes/\n"), ("private/plan.md", "# plan\n")];
    let sb = Sandbox::with(RepoOptions::new().files(&files).workspaces(&["a"]));
    let a = ClaudeAgent::new(&sb, SA, sb.wt("a"));
    let notes = sb.main.join("private/notes/task.md");
    let write_abs = |file: &Path, content: &str| {
        a.call("Write", json!({"file_path": file.s(), "content": content}), || {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, content).unwrap();
            json!({"type": "create", "filePath": file.s(), "content": content, "structuredPatch": []})
        })
    };
    a.edit("src/app.py", "return a", "return a + 1");
    write_abs(&notes, "# notes\n");
    let cross = |t: &Value| -> Vec<String> {
        findings(t).iter().filter(|f| f["violation"] == "cross_workspace").map(|f| format!("{} {}", f["path"].as_str().unwrap_or("-"), f["severity"].as_str().unwrap())).collect()
    };
    assert_eq!(cross(&report(&sb, &sb.wt("a"))), ["private/notes/task.md low"]);
    a.commit("a: plus one");
    let r = land(&sb, sb.wt("a"), &[] as &[&str]);
    assert_eq!(r.result, land::LANDED, "a write the main checkout ignores never blocks: {}", r.raw);

    // A tracked file of the main checkout: high, blocking; allowed by allow_writes, not reported (nor its read).
    let sb = Sandbox::with(RepoOptions::new().files(&files).workspaces(&["a"]));
    let a = ClaudeAgent::new(&sb, SA, sb.wt("a"));
    let plan = sb.main.join("private/plan.md");
    a.edit("src/app.py", "return a", "return a + 1");
    read_abs(&a, &plan);
    a.call("Write", json!({"file_path": plan.s(), "content": "# plan 2\n"}), || {
        fs::write(&plan, "# plan 2\n").unwrap();
        json!({"type": "update", "filePath": plan.s(), "content": "# plan 2\n", "structuredPatch": []})
    });
    assert_eq!(cross(&report(&sb, &sb.wt("a"))), ["private/plan.md high"]);
    a.commit("a: plus one");
    assert_eq!(land(&sb, sb.wt("a"), &["--dry-run"]).result, land::REJECTED);
    anomaly_kit::local_policy(&sb, &json!({"workspaces": {"allow_writes": ["/private/*.md"]}}));
    assert_eq!(cross(&report(&sb, &sb.wt("a"))), Vec::<String>::new());
    let r = land(&sb, sb.wt("a"), &[] as &[&str]);
    assert_eq!(r.result, land::LANDED, "{}", r.raw);
}
