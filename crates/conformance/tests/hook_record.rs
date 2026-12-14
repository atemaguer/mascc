//! Conformance: what one hook event records in the store (read-only through SQL): a Read's line range and the blob it
//! saw, an Edit's pre- and post-image ranges, a new file, Grep and Glob predicates, Bash as an opaque exec, failed and
//! denied calls, accesses to another workspace's copy and to files outside the repository, sessions, subagents and
//! their lifecycle, calls that pair up without a PreToolUse or a tool_use_id, raw capture, truncated inputs, and the
//! hook's latency.
//!
//! Each test has its own sandbox (the tests run on parallel threads, and none depends on another's state).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::Instant;

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Map, Value};

/// The latency test measures alone, as it did in node:test (one test of a file at a time): it holds this for writing,
/// every other test of the file for reading, so the file's other tests run in parallel but never beside it.
static SERIAL: RwLock<()> = RwLock::new(());

/// Date.UTC(2026, 10, 2, 9, 0, 0)
const T0: i64 = 1_793_610_000_000;

/// The sandbox of the first describe, with its workspaces a and b.
struct Fx {
    sb: Sandbox,
    a: PathBuf,
    b: PathBuf,
}

fn fx() -> Fx {
    let sb = Sandbox::new();
    let a = sb.wt("a");
    let b = sb.wt("b");
    Fx { sb, a, b }
}

impl Fx {
    fn accesses_for(&self, tool_use_id: &str) -> Vec<Value> {
        self.sb.sql(
            "SELECT a.*, aw.locator AS workspace_root, res.kind, res.scope, res.path, res.predicate FROM access a
             JOIN call c ON c.id = a.call_id LEFT JOIN resource res ON res.id = a.resource_id LEFT JOIN workspace aw ON aw.id = a.workspace_id
             WHERE c.tool_use_id = ? ORDER BY a.id",
            &[json!(tool_use_id)],
        )
    }

    fn call_for(&self, tool_use_id: &str) -> Option<Value> {
        self.sb.sql("SELECT c.*, w.locator AS workspace_root FROM call c LEFT JOIN workspace w ON w.id = c.workspace_id WHERE c.tool_use_id = ?", &[json!(tool_use_id)]).into_iter().next()
    }

    fn agent(&self, session: &str, cwd: &Path) -> ClaudeAgent<'_> {
        ClaudeAgent::new(&self.sb, session, cwd)
    }

    /// The blob id of some content (the versions in the store are git blob ids).
    fn blob_of(&self, content: &str) -> String {
        let f = self.sb.base.join("blob.tmp");
        fs::write(&f, content).unwrap();
        let oid = git(&self.sb.main, &["hash-object", f.s()]);
        fs::remove_file(&f).unwrap();
        oid
    }
}

/// An object from a JSON literal, extended with more fields (`{ ...base, k: v }`).
fn with(base: &Value, extra: Value) -> Value {
    let mut o: Map<String, Value> = base.as_object().expect("an object").clone();
    if let Value::Object(x) = extra {
        o.extend(x);
    }
    Value::Object(o)
}

fn parse(v: &Value) -> Value {
    serde_json::from_str(v.as_str().unwrap_or_else(|| panic!("JSON text: {v}"))).expect("JSON")
}

/// JavaScript truthiness.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn no_response() -> Value {
    json!({})
}

// ---------------------------------------------------------------- what a hook event records

// TS: 'no-op outside an enabled repo; never fails on garbage input'
#[test]
fn no_op_outside_an_enabled_repo_never_fails_on_garbage_input() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    {
        let plain = Sandbox::with(RepoOptions::new().no_setup().workspaces(&[]));
        let res = plain.hook(&json!({"hook_event_name": "PreToolUse", "session_id": "s", "cwd": plain.main.s(), "tool_name": "Read",
            "tool_input": {"file_path": plain.main.join("README.md").s()}}));
        assert_eq!(res.code, 0);
        assert_eq!(res.stdout, "");
        let err = plain.try_store_path().expect_err("nothing created");
        assert!(Regex::new("no mascc store").unwrap().is_match(&err), "nothing created: {err}");
    }
    let bad = f.sb.mascc_with(cmd::HOOK, &f.sb.main, Some("{not json"), &[(env::HOOK_MARKER, "1")]);
    assert_eq!(bad.code, 0);
    assert_eq!(bad.stdout, "");
    let log = f.sb.errors_log().unwrap_or_default();
    assert!(Regex::new("JSON").unwrap().is_match(&log), "{log}");
}

// TS: 'Read records line range and the blob version the agent saw'
#[test]
fn read_records_line_range_and_the_blob_version_the_agent_saw() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let file = f.a.join("src").join("app.py");
    let r = f.agent("sess-a", &f.a).call("Read", json!({"file_path": file.s(), "offset": 2, "limit": 3}), no_response);
    assert_eq!(r.pre.code, 0);
    assert_eq!(r.post.as_ref().expect("a PostToolUse").code, 0);
    let accs = f.accesses_for(&r.tool_use_id);
    let acc = accs.first().expect("an access");
    assert_eq!(acc["mode"], "read");
    assert_eq!(acc["path"], "src/app.py");
    assert_eq!(acc["scope"], "repo");
    assert_eq!(acc["workspace_root"], f.a.s());
    assert_eq!(json!([acc["line_start"], acc["line_end"]]), json!([2, 4]));
    assert_eq!(acc["version_before"], git(&f.a, &["hash-object", file.s()]));
    let call = f.call_for(&r.tool_use_id).expect("a call");
    assert_eq!(call["status"], "ok");
    assert_eq!(call["branch"], "a");
    assert_eq!(call["head_commit"], git(&f.a, &["rev-parse", "HEAD"]));
}

// TS: 'Read prefers the response file.startLine/numLines when present'
#[test]
fn read_prefers_the_response_start_line_num_lines_when_present() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let file = f.a.join("src").join("app.py");
    let r = f.agent("sess-a", &f.a).call("Read", json!({"file_path": file.s()}), || {
        json!({"type": "text", "file": {"filePath": file.s(), "startLine": 1, "numLines": 2, "totalLines": 6}})
    });
    let accs = f.accesses_for(&r.tool_use_id);
    let acc = accs.first().expect("an access");
    assert_eq!(json!([acc["line_start"], acc["line_end"]]), json!([1, 2]));
}

// TS: 'Edit records pre-image and post-image ranges with before/after versions'
#[test]
fn edit_records_pre_image_and_post_image_ranges_with_before_after_versions() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let file = f.a.join("src").join("app.py");
    let before_oid = git(&f.a, &["hash-object", file.s()]);
    let r = f.agent("sess-a", &f.a).call(
        "Edit",
        json!({"file_path": file.s(), "old_string": "def bar():", "new_string": "def bar(x):\n    \"\"\"doc\"\"\""}),
        || {
            let text = fs::read_to_string(&file).unwrap();
            fs::write(&file, text.replacen("def bar():", "def bar(x):\n    \"\"\"doc\"\"\"", 1)).unwrap();
            json!({})
        },
    );
    let accs = f.accesses_for(&r.tool_use_id);
    let acc = accs.first().expect("an access");
    assert_eq!(acc["mode"], "write");
    assert_eq!(json!([acc["old_start"], acc["old_end"]]), json!([5, 5]));
    assert_eq!(json!([acc["line_start"], acc["line_end"]]), json!([5, 6]));
    assert_eq!(acc["version_before"], before_oid);
    assert_eq!(acc["version_after"], git(&f.a, &["hash-object", file.s()]));
    assert_eq!(parse(&acc["detail_json"])["source"], "pre-image");
}

// TS: 'Edit uses structuredPatch from the response when available'
#[test]
fn edit_uses_structured_patch_from_the_response_when_available() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let file = f.b.join("README.md");
    let r = f.agent("sess-b", &f.b).call("Edit", json!({"file_path": file.s(), "old_string": "# demo", "new_string": "# Demo"}), || {
        fs::write(&file, "# Demo\n").unwrap();
        json!({"filePath": file.s(), "structuredPatch": [{"oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 1, "lines": ["-# demo", "+# Demo"]}]})
    });
    let accs = f.accesses_for(&r.tool_use_id);
    let acc = accs.first().expect("an access");
    assert_eq!(parse(&acc["detail_json"])["source"], "patch");
    assert_eq!(json!([acc["old_start"], acc["line_start"]]), json!([1, 1]));
}

// TS: 'Edit without a Pre snapshot takes version_before from the response originalFile'
#[test]
fn edit_without_a_pre_snapshot_takes_version_before_from_the_response_original_file() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let file = f.b.join("src").join("orig.py");
    let original = "a = 1\nb = 2\n";
    fs::write(&file, "a = 1\nb = 3\n").unwrap(); // already edited when Post arrives
    let ag = f.agent("sess-b", &f.b);
    f.sb.hook(&json!({
        "session_id": "sess-b", "transcript_path": ag.transcript.s(), "cwd": f.b.s(), "hook_event_name": "PostToolUse", "tool_name": "Edit",
        "tool_use_id": "toolu_orig",
        "tool_input": {"file_path": file.s(), "old_string": "b = 2", "new_string": "b = 3"},
        "tool_response": {"filePath": file.s(), "originalFile": original,
            "structuredPatch": [{"oldStart": 1, "oldLines": 2, "newStart": 1, "newLines": 2, "lines": [" a = 1", "-b = 2", "+b = 3"]}]},
    }));
    let accs = f.accesses_for("toolu_orig");
    let acc = accs.first().expect("an access");
    assert_eq!(acc["version_before"], f.blob_of(original));
    assert_eq!(json!([acc["old_start"], acc["old_end"], acc["line_start"], acc["line_end"]]), json!([2, 2, 2, 2]));
}

// TS: 'Write of a new file is a whole-file write marked created'
#[test]
fn write_of_a_new_file_is_a_whole_file_write_marked_created() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let r = f.agent("sess-b", &f.b).write("src/new_mod.py", "x = 1\ny = 2\n");
    let accs = f.accesses_for(&r.tool_use_id);
    let acc = accs.first().expect("an access");
    assert_eq!(json!([acc["line_start"], acc["line_end"], acc["old_start"]]), json!([1, 2, null]));
    assert_eq!(acc.get("version_before"), Some(&Value::Null));
    assert_eq!(parse(&acc["detail_json"])["created"], true);
}

// TS: 'Grep is a predicate read with workspace-relative matches; content mode records matching lines'
#[test]
fn grep_is_a_predicate_read_with_workspace_relative_matches_content_mode_records_matching_lines() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let app = f.a.join("src").join("app.py");
    let r = f.agent("sess-a", &f.a).call("Grep", json!({"pattern": "foo", "path": f.a.s(), "output_mode": "content", "-n": true}), || {
        json!({"mode": "content", "numFiles": 1, "content": format!("{0}:1:def foo(a):\n{0}:7:    return foo(1)", app.s())})
    });
    let accs = f.accesses_for(&r.tool_use_id);
    let pred = accs.iter().find(|a| a["mode"] == "predicate").expect("a predicate access");
    assert_eq!(pred["kind"], "predicate");
    let p = parse(&pred["predicate"]);
    assert_eq!(p["pattern"], "foo");
    assert_eq!(p["path"], ".", "search root is stored workspace-relative");
    assert_eq!(parse(&pred["detail_json"]).get("matches"), Some(&json!(["src/app.py"])));
    let reads: Vec<Value> = accs.iter().filter(|a| a["mode"] == "read").map(|a| json!([a["line_start"], a["line_end"]])).collect();
    assert_eq!(reads, vec![json!([1, 1]), json!([7, 7])]);
}

// TS: 'the same Grep in two workspaces maps to the same predicate resource'
#[test]
fn the_same_grep_in_two_workspaces_maps_to_the_same_predicate_resource() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let input = |root: &Path| json!({"pattern": "TODO", "path": root.join("src").s()});
    let a = f.agent("sess-a", &f.a).call("Grep", input(&f.a), || json!({"filenames": []}));
    let b = f.agent("sess-b", &f.b).call("Grep", input(&f.b), || json!({"filenames": []}));
    let ra = f.accesses_for(&a.tool_use_id)[0]["resource_id"].clone();
    let rb = f.accesses_for(&b.tool_use_id)[0]["resource_id"].clone();
    assert_eq!(ra, rb);
}

// TS: 'Glob is a predicate with its result set'
#[test]
fn glob_is_a_predicate_with_its_result_set() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let r = f
        .agent("sess-a", &f.a)
        .call("Glob", json!({"pattern": "**/*.py"}), || json!({"filenames": [f.a.join("src").join("app.py").s()], "numFiles": 1}));
    let accs = f.accesses_for(&r.tool_use_id);
    let acc = accs.first().expect("an access");
    assert_eq!(acc["mode"], "predicate");
    assert_eq!(parse(&acc["detail_json"]).get("matches"), Some(&json!(["src/app.py"])));
}

// TS: 'Bash is an opaque exec; bashEditDiff files become writes'
#[test]
fn bash_is_an_opaque_exec_bash_edit_diff_files_become_writes() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let file = f.a.join("gen.txt");
    fs::write(&file, "generated\n").unwrap();
    let r = f.agent("sess-a", &f.a).call("Bash", json!({"command": "echo generated > gen.txt", "description": "gen"}), || {
        json!({"stdout": "", "stderr": "", "bashEditDiff": {"changedFiles": ["gen.txt"]}})
    });
    let accs = f.accesses_for(&r.tool_use_id);
    assert_eq!(accs[0]["mode"], "exec");
    assert_eq!(parse(&accs[0]["detail_json"])["command"], "echo generated > gen.txt");
    assert_eq!(accs[1]["mode"], "write");
    assert_eq!(accs[1]["path"], "gen.txt");
    assert_eq!(accs[1]["version_after"], git(&f.a, &["hash-object", file.s()]));
}

// TS: 'failed and denied calls are recorded without accesses'
#[test]
fn failed_and_denied_calls_are_recorded_without_accesses() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let ag = f.agent("sess-a", &f.a);
    let base = json!({"session_id": "sess-a", "transcript_path": ag.transcript.s(), "cwd": f.a.s()});
    let read = with(&base, json!({"tool_name": "Read", "tool_input": {"file_path": f.a.join("missing.txt").s()}, "tool_use_id": "toolu_failed"}));
    f.sb.hook(&with(&read, json!({"hook_event_name": "PreToolUse"})));
    f.sb.hook(&with(&read, json!({"hook_event_name": "PostToolUseFailure", "error": "File does not exist."})));
    assert_eq!(f.call_for("toolu_failed").expect("a call")["status"], "failed");
    assert_eq!(f.call_for("toolu_failed").expect("a call")["error"], "File does not exist.");
    assert_eq!(f.accesses_for("toolu_failed").len(), 0);

    let bash = with(&base, json!({"tool_name": "Bash", "tool_input": {"command": "rm -rf /"}, "tool_use_id": "toolu_denied"}));
    f.sb.hook(&with(&bash, json!({"hook_event_name": "PreToolUse"})));
    f.sb.hook(&with(&bash, json!({"hook_event_name": "PermissionDenied", "reason": "nope"})));
    assert_eq!(f.call_for("toolu_denied").expect("a call")["status"], "denied");
}

// TS: "cross-workspace access: agent in a reads b's copy"
#[test]
fn cross_workspace_access_agent_in_a_reads_bs_copy() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let file = f.b.join("src").join("app.py");
    let r = f.agent("sess-a", &f.a).call("Read", json!({"file_path": file.s()}), no_response);
    let accs = f.accesses_for(&r.tool_use_id);
    let acc = accs.first().expect("an access");
    assert_eq!(acc["workspace_root"], f.b.s(), "access records whose copy was read");
    assert_eq!(acc["path"], "src/app.py");
    assert_eq!(f.call_for(&r.tool_use_id).expect("a call")["workspace_root"], f.a.s(), "call records where the agent works");
}

// TS: 'external files are recorded with absolute paths'
#[test]
fn external_files_are_recorded_with_absolute_paths() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let outside = f.sb.base.join("outside.txt");
    fs::write(&outside, "hi\n").unwrap();
    let r = f.agent("sess-a", &f.a).call("Read", json!({"file_path": outside.s()}), no_response);
    let accs = f.accesses_for(&r.tool_use_id);
    let acc = accs.first().expect("an access");
    assert_eq!(acc["scope"], "external");
    assert_eq!(acc["path"], outside.s());
    assert_eq!(acc.get("workspace_root"), Some(&Value::Null));
}

// TS: 'sessions, subagents, lifecycle, and per-workspace transactions'
#[test]
fn sessions_subagents_lifecycle_and_per_workspace_transactions() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let sb = &f.sb;
    let carol = ClaudeAgent::new(sb, "sess-c", f.b.clone()).env(env::AGENT, "carol");
    carol.start();
    ClaudeAgent::new(sb, "sess-c", f.b.clone()).agent_id("agent42").read("README.md");
    carol.event("SubagentStop", json!({"agent_id": "agent42", "agent_type": "Explore"}));
    carol.end();
    let parent = sb.sql("SELECT s.*, w.locator AS workspace_root FROM session s LEFT JOIN workspace w ON w.id = s.workspace_id WHERE s.id = ?", &[json!("sess-c")]).into_iter().next().expect("the session");
    assert_eq!(parent["label"], "carol");
    assert_eq!(parent["workspace_root"], f.b.s());
    assert_eq!(parent["branch"], "b");
    assert_eq!(parent["base_commit"], git(&f.b, &["rev-parse", "HEAD"]));
    assert!(truthy(&parent["ended_at"]));
    assert_eq!(parent["end_reason"], "exit");
    let sub = sb.sql("SELECT * FROM session WHERE id = ?", &[json!("sess-c/agent42")]).into_iter().next().expect("the subagent's session");
    assert_eq!(sub["parent_id"], "sess-c");
    assert!(truthy(&sub["ended_at"]), "SubagentStop ends the subagent session");
    // (In the TypeScript file, earlier tests' sessions were still open in wt-b, so sess-c also entered shared mode:
    // SharedCheckout. It is left out either way.)
    let events: Vec<Value> = sb
        .sql("SELECT event FROM lifecycle WHERE session_id LIKE 'sess-c%' AND event != 'SharedCheckout' ORDER BY id", &[])
        .into_iter()
        .map(|x| x["event"].clone())
        .collect();
    assert_eq!(events, vec![json!("SessionStart"), json!("SubagentStop"), json!("SessionEnd")]);
    let txns = sb.sql("SELECT locator AS workspace_root, branch FROM txn_workspace ORDER BY id", &[]);
    let keys: BTreeSet<String> = txns.iter().map(|t| format!("{}|{}", to_json(&t["workspace_root"]), to_json(&t["branch"]))).collect();
    assert_eq!(keys.len(), txns.len(), "one open txn per workspace/branch");
}

// TS: 'Post without Pre and calls without tool_use_id still pair up'
#[test]
fn post_without_pre_and_calls_without_tool_use_id_still_pair_up() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let transcript = f.agent("sess-a", &f.a).transcript;
    f.sb.hook(&json!({"hook_event_name": "PostToolUse", "session_id": "sess-a", "transcript_path": transcript.s(), "cwd": f.a.s(),
        "tool_name": "Read", "tool_input": {"file_path": f.a.join("README.md").s()}, "tool_use_id": "toolu_orphan", "tool_response": {}}));
    let orphan = f.call_for("toolu_orphan").expect("a call");
    assert_eq!(orphan["status"], "ok");
    assert_eq!(orphan.get("ts_pre"), Some(&Value::Null));

    let input = json!({"file_path": f.a.join("README.md").s(), "limit": 1});
    let base = json!({"session_id": "sess-nokey", "transcript_path": f.agent("sess-nokey", &f.a).transcript.s(), "cwd": f.a.s(),
        "tool_name": "Read", "tool_input": input});
    f.sb.hook(&with(&base, json!({"hook_event_name": "PreToolUse"})));
    f.sb.hook(&with(&base, json!({"hook_event_name": "PostToolUse", "tool_response": {}})));
    let rows = f.sb.sql("SELECT status, ts_pre FROM call WHERE session_id = 'sess-nokey'", &[]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["status"], "ok");
    assert!(truthy(&rows[0]["ts_pre"]));
}

// TS: 'raw capture stores full payloads only when enabled'
#[test]
fn raw_capture_stores_full_payloads_only_when_enabled() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let raw = f.agent("sess-raw", &f.a);
    raw.read("README.md");
    let count = || f.sb.sql("SELECT COUNT(*) AS n FROM raw_payload WHERE session_id = 'sess-raw'", &[])[0]["n"].clone();
    assert_eq!(count(), json!(0));
    f.sb.hook_as(
        &json!({"hook_event_name": "PreToolUse", "session_id": "sess-raw", "transcript_path": raw.transcript.s(), "cwd": f.a.s(),
            "tool_name": "Read", "tool_input": {"file_path": f.a.join("README.md").s()}, "tool_use_id": "toolu_raw"}),
        AgentKind::ClaudeCode,
        &[(env::CAPTURE, "1")],
    );
    assert_eq!(count(), json!(1));
}

// TS: 'long tool inputs are truncated in input_json'
#[test]
fn long_tool_inputs_are_truncated_in_input_json() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let r = f.agent("sess-a", &f.a).write("big.txt", &"z".repeat(10_000));
    let input = parse(&f.call_for(&r.tool_use_id).expect("a call")["input_json"]);
    let content = input["content"].as_str().expect("content");
    assert!(content.encode_utf16().count() < 4200);
    assert!(Regex::new(r"\[\+5904 chars\]$").unwrap().is_match(content), "{content}");
}

// TS: 'hook latency stays within budget (cold process per call)'
// A speed check: a busy machine (load 30 to 200 on the shared one) makes it fail without a regression, so it is not in
// the default run. Run it on a quiet machine: `--test hook_record -- --ignored hook_latency` (README, "Tests that
// measure speed"). That the hook records the call is checked by the tests above.
#[test]
#[ignore = "speed: run on a quiet machine with --ignored"]
fn hook_latency_stays_within_budget() {
    let _alone = SERIAL.write().unwrap_or_else(|e| e.into_inner());
    let f = fx();
    let mut times: Vec<f64> = Vec::new();
    let transcript = f.agent("sess-perf", &f.a).transcript;
    for i in 0..15 {
        let t0 = Instant::now();
        f.sb.hook(&json!({"hook_event_name": "PreToolUse", "session_id": "sess-perf", "transcript_path": transcript.s(), "cwd": f.a.s(),
            "tool_name": "Read", "tool_input": {"file_path": f.a.join("src").join("app.py").s()}, "tool_use_id": format!("toolu_perf_{i}")}));
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let p50 = times[times.len() / 2];
    let p95 = times[(times.len() as f64 * 0.95).floor() as usize];
    println!("hook PreToolUse latency (spawn + run): p50={p50:.1}ms p95={p95:.1}ms");
    assert!(p50 < 250.0, "p50 {p50}ms");
}

// ---------------------------------------------------------------- a clock that goes backwards
// The clock going backwards between two events (MASCC_NOW per event, spec/gaps.md U20): "which came first?" follows
// the order mascc recorded the events in (store revisions), not their times (was test/revisions.test.ts).

// TS: 'a turn end closes the calls that started before it, whatever their times'
#[test]
fn clock_backwards_a_turn_end_closes_the_calls_that_started_before_it() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    let sb = Sandbox::new();
    let a = sb.wt("a");
    let alice = ClaudeAgent::new(&sb, "sess", a.clone());
    let base = json!({"session_id": "sess", "transcript_path": alice.transcript.s(), "cwd": a.s(), "tool_name": "Read",
        "tool_input": {"file_path": a.join("README.md").s()}});
    let late = (T0 + 60_000).to_string();
    sb.hook_as(&with(&base, json!({"hook_event_name": "PreToolUse", "tool_use_id": "toolu_late"})), AgentKind::ClaudeCode, &[(env::NOW, &late)]);
    // The next event's clock reads a minute earlier.
    let t0 = T0.to_string();
    sb.hook_as(
        &json!({"session_id": "sess", "transcript_path": alice.transcript.s(), "cwd": a.s(), "hook_event_name": "Stop", "stop_hook_active": false}),
        AgentKind::ClaudeCode,
        &[(env::NOW, &t0)],
    );
    let got = sb.sql("SELECT status, error, ts_pre FROM call WHERE tool_use_id = 'toolu_late'", &[]);
    assert_eq!(stable(&Value::Array(got)), stable(&json!([{"status": "abandoned", "error": "no result before Stop", "ts_pre": T0 + 60_000}])));
}

// ---------------------------------------------------------------- the clock going backwards, judged by revisions
// "Had the sender written the signature when the agent was told?" (the dirty_read of a delivered warning, under
// landing.reads read-committed) follows the store's revisions, not the events' clocks. The sender's Edit is a hook
// event at a chosen time (MASCC_NOW); the delivered warning is seeded (Sandbox.seed), so that it can come before or
// after the very write it is judged against; warnings are off, so it is the only one.

const GEO: &str = "def area(width, height):\n    return width * height\n";
const REPORT: &str = "from geo import area\n\n\ndef summary():\n    return area(2, 3, \"m\")\n";

struct Case {
    write_at: i64,
    told_at: i64,
    tell_first: bool,
    written: bool,
    why: &'static str,
}

fn revisions_case(c: Case) {
    let sb = Sandbox::with(RepoOptions::new().files(&[("geo.py", GEO), ("README.md", "# demo\n")]));
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    write_local_policy(&sb, &json!({"warn": {"enabled": false}, "landing": {"reads": "read-committed"}}));
    let alice = ClaudeAgent::new(&sb, "sess-alice", a.clone()).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(&sb, "sess-bob", b.clone()).env(env::AGENT, "bob");
    sb.set_env(env::NOW, T0.to_string());
    bob.read("geo.py");
    alice.read("README.md");
    let txn = |wt: &Path| sb.sql("SELECT id FROM txn_workspace WHERE locator = ?", &[json!(wt.s())])[0]["id"].clone();
    let tell = || {
        sb.seed1(
            "INSERT INTO notification (recipient_session, recipient_txn, source_session, source_txn, kind, severity, path, message,
                dedupe_key, coalesce_key, created_at, delivered_at)
              VALUES ('sess-bob', ?, 'sess-alice', ?, 'write_skew', 'high', 'geo.py', 'area changed', 'seed:told', 'live:seed', ?, ?)",
            vec![txn(&b), txn(&a), json!(T0 + c.told_at), json!(T0 + c.told_at)],
        )
    };
    let write = || {
        sb.set_env(env::NOW, (T0 + c.write_at).to_string());
        alice.edit("geo.py", "def area(width, height):", "def area(width, height, unit):");
    };
    if c.tell_first {
        tell();
        write();
    } else {
        write();
        tell();
    }
    sb.set_env(env::NOW, (T0 + 20_000).to_string());
    bob.write("report.py", REPORT);
    let found: Vec<Vec<Option<Value>>> = findings_of(&sb.json_codes(cmd::CHECK, &b, &[0, 1]))
        .iter()
        .filter(|f| f["kind"] == finding::DIRTY_READ)
        .map(|f| vec![f.get("severity").cloned(), f.get("symbols").cloned()])
        .collect();
    let want: Vec<Vec<Option<Value>>> = if c.written { vec![vec![Some(json!("high")), Some(json!(["area (signature)"]))]] } else { vec![] };
    assert_eq!(
        found,
        want,
        "{}",
        to_json(&json!({"writeAt": c.write_at, "toldAt": c.told_at, "tellFirst": c.tell_first, "written": c.written, "why": c.why}))
    );
}

// TS: 'clocks agree: a dirty_read of the signature'
#[test]
fn revisions_clocks_agree_a_dirty_read_of_the_signature() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    revisions_case(Case { write_at: 1_000, told_at: 2_000, tell_first: false, written: true, why: "clocks agree" });
}

// TS: 'the same time: a dirty_read of the signature'
#[test]
fn revisions_the_same_time_a_dirty_read_of_the_signature() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    revisions_case(Case { write_at: 2_000, told_at: 2_000, tell_first: false, written: true, why: "the same time" });
}

// TS: 'the clock went back between the write and the notice: a dirty_read of the signature'
#[test]
fn revisions_the_clock_went_back_between_the_write_and_the_notice_a_dirty_read() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    revisions_case(Case {
        write_at: 9_000,
        told_at: 1_000,
        tell_first: false,
        written: true,
        why: "the clock went back between the write and the notice",
    });
}

// TS: "told first, though the write's clock says earlier: no dirty_read"
#[test]
fn revisions_told_first_though_the_writes_clock_says_earlier_no_dirty_read() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    revisions_case(Case {
        write_at: 1_000,
        told_at: 9_000,
        tell_first: true,
        written: false,
        why: "told first, though the write's clock says earlier",
    });
}

// TS: 'told first, at the same time: no dirty_read'
#[test]
fn revisions_told_first_at_the_same_time_no_dirty_read() {
    let _shared = SERIAL.read().unwrap_or_else(|e| e.into_inner());
    revisions_case(Case { write_at: 2_000, told_at: 2_000, tell_first: true, written: false, why: "told first, at the same time" });
}
