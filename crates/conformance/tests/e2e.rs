//! Conformance, end to end: payloads go through `mascc hook`, then the read-side commands are asserted on (log --json,
//! log --accesses, sessions --json, contention --json, status --json before and after `setup`, debug capture shapes).
//! What the hook writes is what the commands read.
//!
//! Each test builds its state itself ([`fixture`]): no test depends on another's effects (`setup` in the status
//! test touches only hooks files, which the capture test doesn't read).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const S1: &str = "sess-one-0001";
const S2: &str = "sess-two-0002";
const AGENT: &str = "agent-sub-01";

const ORIGINAL: &str = "def foo(a):\n    return a\n\n\ndef bar():\n    return foo(1)\n";
const S1_OLD: &str = "def foo(a):\n    return a\n";
const S1_NEW: &str = "def foo(a, b):\n    return a + b\n";
const S2_OLD: &str = "    return a\n";
const S2_NEW: &str = "    return a * 2\n";

fn sub() -> String {
    format!("{S1}/{AGENT}")
}

fn cli_json<A: AsRef<str>>(sb: &Sandbox, args: &[A], cwd: impl AsRef<Path>) -> Value {
    let res = sb.mascc(args, cwd);
    let shown: Vec<&str> = args.iter().map(|a| a.as_ref()).collect();
    assert_eq!(res.code, 0, "mascc {} failed: {}", shown.join(" "), res.stderr);
    serde_json::from_str(&res.stdout).unwrap()
}

/// Apply an Edit to disk the way the tool would, between Pre and Post (the response is empty, as in older harnesses).
fn apply_edit<'f>(file: &'f Path, old_s: &'f str, new_s: &'f str) -> impl FnOnce() -> Value + 'f {
    move || {
        let text = fs::read_to_string(file).unwrap();
        assert!(text.contains(old_s));
        fs::write(file, text.replacen(old_s, new_s, 1)).unwrap();
        json!({})
    }
}

struct Fixture {
    sb: Sandbox,
    wt_a: PathBuf,
    wt_b: PathBuf,
    file_a: PathBuf,
    /// Blob oids: original (both workspaces), after S1's edit in wt-a, after S2's edit in wt-b.
    v0: String,
    v1: String,
    v2: String,
    ids: BTreeMap<&'static str, String>,
}

impl Fixture {
    fn id(&self, k: &str) -> &str {
        &self.ids[k]
    }
}

fn fixture() -> Fixture {
    let sb = Sandbox::new();
    let wt_a = sb.wt("a");
    let wt_b = sb.wt("b");
    let file_a = wt_a.join("src").join("app.py");
    let file_b = wt_b.join("src").join("app.py");
    assert_eq!(fs::read_to_string(&file_a).unwrap(), ORIGINAL);
    let v0 = git(&wt_a, &["hash-object", file_a.s()]);
    assert_eq!(git(&wt_b, &["hash-object", file_b.s()]), v0);

    let ok = |res: CallResult| -> String {
        assert_eq!(res.pre.code, 0);
        assert_eq!(res.post.as_ref().map(|p| p.code), Some(0));
        res.tool_use_id
    };
    let mut ids = BTreeMap::new();
    let (v1, v2);
    {
        let s1 = ClaudeAgent::new(&sb, S1, &wt_a);
        let sub_agent = ClaudeAgent::new(&sb, S1, &wt_a).agent_id(AGENT);
        let s2 = ClaudeAgent::new(&sb, S2, &wt_b);

        // S1 (wt-a): Read the whole file, then Edit lines 1-2.
        ids.insert("read", ok(s1.call("Read", json!({"file_path": file_a.s()}), || json!({}))));
        ids.insert(
            "editA",
            ok(s1.call("Edit", json!({"file_path": file_a.s(), "old_string": S1_OLD, "new_string": S1_NEW}), apply_edit(&file_a, S1_OLD, S1_NEW))),
        );
        v1 = git(&wt_a, &["hash-object", file_a.s()]);

        // S2 (wt-b): Edit line 2 of its own copy, which is still the original version.
        ids.insert(
            "editB",
            ok(s2.call("Edit", json!({"file_path": file_b.s(), "old_string": S2_OLD, "new_string": S2_NEW}), apply_edit(&file_b, S2_OLD, S2_NEW))),
        );
        v2 = git(&wt_b, &["hash-object", file_b.s()]);

        // Subagent of S1: Grep, then Bash.
        ids.insert(
            "grep",
            ok(sub_agent.call("Grep", json!({"pattern": "return"}), || json!({"mode": "files_with_matches", "filenames": [file_a.s()], "numFiles": 1}))),
        );
        ids.insert(
            "bash",
            ok(sub_agent.call("Bash", json!({"command": "pytest -q", "description": "Run tests"}), || {
                json!({"stdout": "1 passed", "stderr": "", "interrupted": false})
            })),
        );

        // S2: one failing call and one denied call.
        let base = json!({"session_id": S2, "transcript_path": s2.transcript.s(), "cwd": wt_b.s()});
        let with = |extra: Value| -> Value {
            let mut p = base.clone();
            p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            p
        };
        ids.insert("fail", "toolu_e2e_failed".to_string());
        let fail = with(json!({"tool_name": "Bash", "tool_input": {"command": "make lint"}, "tool_use_id": "toolu_e2e_failed"}));
        let ev = |p: &Value, extra: Value| -> Value {
            let mut q = p.clone();
            q.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            q
        };
        assert_eq!(sb.hook(&ev(&fail, json!({"hook_event_name": "PreToolUse"}))).code, 0);
        assert_eq!(sb.hook(&ev(&fail, json!({"hook_event_name": "PostToolUseFailure", "error": "Exit code 2\nlint failed"}))).code, 0);
        ids.insert("denied", "toolu_e2e_denied".to_string());
        let denied = with(json!({"tool_name": "Write", "tool_input": {"file_path": wt_b.join("README.md").s(), "content": "x\n"}, "tool_use_id": "toolu_e2e_denied"}));
        assert_eq!(sb.hook(&ev(&denied, json!({"hook_event_name": "PreToolUse"}))).code, 0);
        assert_eq!(sb.hook(&ev(&denied, json!({"hook_event_name": "PermissionDenied", "reason": "Write denied by user"}))).code, 0);
    }

    // The hook never fails loudly; make sure it did not fail quietly either.
    assert_eq!(sb.errors_log(), None, "hook logged errors");
    Fixture { sb, wt_a, wt_b, file_a, v0, v1, v2, ids }
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

#[track_caller]
fn assert_match(text: &str, pattern: &str) {
    assert!(re(pattern).is_match(text), "/{pattern}/ does not match: {text}");
}

fn or_null(v: &Value) -> Value {
    v.clone()
}

/// The fields of one access the log test compares.
fn pick(a: &Value) -> Value {
    json!({
        "mode": a["mode"],
        "kind": or_null(&a["resource"]["kind"]),
        "scope": or_null(&a["resource"]["scope"]),
        "path": or_null(&a["resource"]["path"]),
        "workspace_root": a["workspace_root"],
        "lines": [a["line_start"], a["line_end"]],
        "old": [a["old_start"], a["old_end"]],
        "versions": [a["version_before"], a["version_after"]],
    })
}

fn picks(call: &Value) -> Vec<Value> {
    call["accesses"].as_array().unwrap().iter().map(pick).collect()
}

/// An access with `{mode, workspace_root, lines, old, versions}` on the file src/app.py.
fn file_access(mode: &str, workspace_root: Value, lines: Value, old: Value, versions: Value) -> Value {
    json!({"mode": mode, "kind": "file", "scope": "repo", "path": "src/app.py", "workspace_root": workspace_root,
           "lines": lines, "old": old, "versions": versions})
}

// TS: 'log --json: tools, statuses, workspaces, accesses'
#[test]
fn log_json_tools_statuses_workspaces_accesses() {
    let fx = fixture();
    let (sb, wt_a, wt_b) = (&fx.sb, fx.wt_a.s(), fx.wt_b.s());
    let calls = cli_json(sb, &argv![cmd::LOG, "--json"], &sb.main);
    let calls = calls.as_array().unwrap();
    let by_id = |id: &str| calls.iter().find(|c| c["tool_use_id"] == id).unwrap().clone();
    let rows: Vec<Value> = calls
        .iter()
        .map(|c| json!([c["tool_use_id"], c["session_id"], c["tool_name"], c["status"], c["workspace_root"], c["branch"]]))
        .collect();
    assert_eq!(
        rows,
        vec![
            json!([fx.id("read"), S1, "Read", "ok", wt_a, "a"]),
            json!([fx.id("editA"), S1, "Edit", "ok", wt_a, "a"]),
            json!([fx.id("editB"), S2, "Edit", "ok", wt_b, "b"]),
            json!([fx.id("grep"), sub(), "Grep", "ok", wt_a, "a"]),
            json!([fx.id("bash"), sub(), "Bash", "ok", wt_a, "a"]),
            json!([fx.id("fail"), S2, "Bash", "failed", wt_b, "b"]),
            json!([fx.id("denied"), S2, "Write", "denied", wt_b, "b"]),
        ]
    );
    for c in calls {
        assert!(c["ts_pre"].is_number(), "{} ts_pre", c["tool_name"]);
        assert!(c["ts_post"].is_number(), "{} ts_post", c["tool_name"]);
        assert_eq!(c["head_commit"], git(c["workspace_root"].as_str().unwrap(), &["rev-parse", "HEAD"]));
    }

    let read = by_id(fx.id("read"));
    assert_eq!(picks(&read), vec![file_access("read", json!(wt_a), json!([1, 6]), json!([null, null]), json!([fx.v0, null]))]);
    assert_eq!(read["accesses"][0]["detail"], Value::Null);

    let edit_a = by_id(fx.id("editA"));
    assert_eq!(picks(&edit_a), vec![file_access("write", json!(wt_a), json!([1, 2]), json!([1, 2]), json!([fx.v0, fx.v1]))]);
    // The whole lines the edit left, so a later re-read can tell what was written after it.
    assert_eq!(edit_a["accesses"][0]["detail"], json!({"source": "pre-image", "text": "def foo(a, b):\n    return a + b"}));

    let edit_b = by_id(fx.id("editB"));
    assert_eq!(
        picks(&edit_b),
        vec![
            file_access("write", json!(wt_b), json!([2, 2]), json!([2, 2]), json!([fx.v0, fx.v2])),
            // The warning about S1's change of foo, delivered with this call, showed S1's code: an implicit peek.
            file_access("peek", Value::Null, json!([1, 2]), json!([null, null]), json!([fx.v1, null])),
        ]
    );
    // Same workspace-relative resource in both workspaces.
    assert_eq!(edit_a["accesses"][0]["resource"]["id"], edit_b["accesses"][0]["resource"]["id"]);

    let grep = by_id(fx.id("grep"));
    assert_eq!(
        picks(&grep),
        vec![
            // The warning about S2's change, delivered before the call ran (PreToolUse), showed S2's code: an implicit peek.
            file_access("peek", Value::Null, json!([1, 2]), json!([null, null]), json!([fx.v2, null])),
            json!({"mode": "predicate", "kind": "predicate", "scope": "repo", "path": "", "workspace_root": wt_a,
                   "lines": [null, null], "old": [null, null], "versions": [null, null]}),
        ]
    );
    let pred: Value = serde_json::from_str(grep["accesses"][1]["resource"]["predicate"].as_str().unwrap()).unwrap();
    assert_eq!(pred["pattern"], "return");
    assert_eq!(pred["path"], ".");
    assert_eq!(grep["accesses"][1]["detail"], json!({"matches": ["src/app.py"], "count": 1, "truncated": false}));

    let bash = by_id(fx.id("bash"));
    assert_eq!(
        picks(&bash),
        vec![json!({"mode": "exec", "kind": null, "scope": null, "path": null, "workspace_root": wt_a,
                    "lines": [null, null], "old": [null, null], "versions": [null, null]})]
    );
    assert_eq!(bash["accesses"][0]["detail"]["command"], "pytest -q");

    let fail = by_id(fx.id("fail"));
    assert_eq!(fail["error"], "Exit code 2\nlint failed");
    assert_eq!(fail["accesses"], json!([]));
    assert_eq!(fail["input"], json!({"command": "make lint"}));

    let denied = by_id(fx.id("denied"));
    assert_eq!(denied["error"], "Write denied by user");
    assert_eq!(denied["accesses"], json!([]));
}

// TS: 'log --accesses renders the hook rows'
#[test]
fn log_accesses_renders_the_hook_rows() {
    let fx = fixture();
    let sb = &fx.sb;
    let res = sb.mascc(&argv![cmd::LOG, "--accesses"], &sb.main);
    assert_eq!(res.code, 0, "{}", res.stderr);
    let out = &res.stdout;
    let s1 = &S1[..8];
    let sub = format!("{s1}/{}", &AGENT[..6]);
    let line = |tool: &str, sess: &str| -> String {
        out.split('\n')
            .find(|l| l.contains(&format!(" {tool} ")) && l.contains(sess))
            .unwrap_or_else(|| panic!("no {tool} line of {sess}: {out}"))
            .to_string()
    };
    assert_match(&line("Read", s1), r"wt-a\(a\)\s+sess-one\s+Read\s+✓ R src/app\.py:L1-6");
    assert_match(&line("Edit", s1), r"✓ W src/app\.py:L1-2→L1-2");
    assert_match(&line("Edit", &S2[..8]), r"wt-b\(b\)\s+sess-two\s+Edit\s+✓ W src/app\.py:L2→L2");
    // Its first access is the implicit peek of S2's code (the predicate is the second).
    assert_match(&line("Grep", &sub), r"✓ K src/app\.py:L\d+(-\d+)? \(\+1\)");
    assert_match(&line("Bash", &sub), r"✓ X pytest -q");
    assert_match(out, r"Bash\s+✗ make lint");
    assert_match(out, r"error: Exit code 2\n");
    assert_match(out, r"Write\s+⊘ README\.md");
    // Per-access version stamps under --accesses.
    assert_match(out, &format!(r"R src/app\.py:L1-6  @{}", &fx.v0[..7]));
    assert_match(out, &format!(r"W src/app\.py:L1-2→L1-2  {}→{}", &fx.v0[..7], &fx.v1[..7]));
    assert_match(out, &format!(r"W src/app\.py:L2→L2  {}→{}", &fx.v0[..7], &fx.v2[..7]));
}

// TS: 'sessions --json counts match'
#[test]
fn sessions_json_counts_match() {
    let fx = fixture();
    let sb = &fx.sb;
    let list = cli_json(sb, &argv![cmd::SESSIONS, "--json"], &sb.main);
    let list = list.as_array().unwrap();
    let got: Vec<Value> = list
        .iter()
        .map(|s| {
            json!({"id": s["id"], "parent_id": s["parent_id"], "workspace_root": s["workspace_root"], "branch": s["branch"],
                   "calls": s["calls"], "reads": s["reads"], "writes": s["writes"], "files_written": s["files_written"], "state": s["state"]})
        })
        .collect();
    assert_eq!(
        got,
        vec![
            json!({"id": S1, "parent_id": null, "workspace_root": fx.wt_a.s(), "branch": "a", "calls": 2, "reads": 1, "writes": 1, "files_written": 1, "state": "active"}),
            json!({"id": S2, "parent_id": null, "workspace_root": fx.wt_b.s(), "branch": "b", "calls": 3, "reads": 0, "writes": 1, "files_written": 1, "state": "active"}),
            json!({"id": sub(), "parent_id": S1, "workspace_root": fx.wt_a.s(), "branch": "a", "calls": 2, "reads": 0, "writes": 0, "files_written": 0, "state": "active"}),
        ]
    );
    for s in list {
        assert_eq!(s["base_commit"], git(s["workspace_root"].as_str().unwrap(), &["rev-parse", "HEAD"]));
    }
}

// TS: 'contention --json: ww on overlapping line 2 (both edits saw the same version)'
#[test]
fn contention_json_ww_on_overlapping_line_2_both_edits_saw_the_same_version() {
    let fx = fixture();
    let sb = &fx.sb;
    let entries = cli_json(sb, &argv![cmd::CONTENTION, "--json"], &sb.main);
    let entries = entries.as_array().unwrap();
    let files: Vec<&Value> = entries.iter().filter(|e| e["kind"] == "file").collect();
    assert_eq!(files.len(), 1);
    // The symbols both edits touched are contended too (the file's entry comes first: its heat is the same, its severity higher).
    assert_eq!(entries[0]["kind"], "file");
    let kinds: Vec<Value> = entries.iter().map(|e| json!([e["kind"], e["symbol"]])).collect();
    assert!(
        entries
            .iter()
            .filter(|e| e["kind"] == "symbol")
            .all(|e| e["path"] == "src/app.py" && e["writers"].as_array().map(Vec::len) == Some(2)),
        "{}",
        to_json(&json!(kinds))
    );
    let f = files[0];
    assert_eq!(f["path"], "src/app.py");
    assert_eq!(f["scope"], "repo");
    let sessions: Vec<Value> = f["sessions"].as_array().unwrap().iter().map(|s| json!([s["session_id"], s["workspaces"], s["modes"]])).collect();
    assert_eq!(
        sessions,
        vec![
            json!([S1, [{"workspace_root": fx.wt_a.s(), "branch": "a"}], ["read", "write"]]),
            json!([S2, [{"workspace_root": fx.wt_b.s(), "branch": "b"}], ["write"]]),
        ]
    );
    // The read is not reported separately: S1 and S2 both wrote, so the pair is ww only.
    let findings = f["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1);
    let w = &findings[0];
    let calls = cli_json(sb, &argv![cmd::LOG, "--json"], &sb.main);
    let access_id = |id: &str| calls.as_array().unwrap().iter().find(|c| c["tool_use_id"] == id).unwrap()["accesses"][0]["id"].clone();
    assert_eq!(
        *w,
        json!({
            "kind": "ww", "sessions": [S1, S2], "reader": null, "writer": null, "first": S1, "order": null,
            "precision": "overlapping", "lines": {"start": 2, "end": 2}, "access_ids": [access_id(fx.id("editA")), access_id(fx.id("editB"))],
            "relation": null, "severity": 6,
        })
    );

    let text = sb.mascc(cmd::CONTENTION, &sb.main);
    assert_eq!(text.code, 0);
    assert_match(&text.stdout, r"write-write conflict {2}sess-one and sess-two both wrote \(sess-one first\): overlapping lines L2");
}

// TS: 'status --json: hooks absent until `mascc setup`'
#[test]
fn status_json_hooks_absent_until_mascc_setup() {
    let fx = fixture();
    let sb = &fx.sb;
    let st = cli_json(sb, &argv![cmd::STATUS, "--json"], &sb.main);
    assert_eq!(st["enabled"], true);
    assert_eq!(st["totals"], json!({"sessions": 3, "calls": 7, "accesses": 7, "raw_payloads": 0})); // 5, and 2 implicit peeks
    assert_eq!(st["raw_capture"], json!({"enabled": false, "meta": false, "env": false}));
    assert_eq!(st["errors"], Value::Null);
    let wts: Vec<Value> =
        st["workspaces"].as_array().unwrap().iter().map(|w| json!([w["root"], w["branch"], w["sessions"], w["calls"]])).collect();
    assert_eq!(wts, vec![json!([sb.main.s(), "main", 0, 0]), json!([fx.wt_a.s(), "a", 2, 4]), json!([fx.wt_b.s(), "b", 1, 3])]);
    // Claude Code: user + (project, local) per workspace; Codex: user + one .codex/hooks.json per workspace.
    let hooks = st["hooks"].as_array().unwrap();
    assert_eq!(hooks.iter().filter(|h| h["agent"] == "claude-code").count(), 1 + 2 * 3);
    assert_eq!(hooks.iter().filter(|h| h["agent"] == "codex").count(), 1 + 3);
    for h in hooks {
        assert_eq!(json!([h["exists"], h["events"]]), json!([false, []]), "{}", h["path"]);
    }

    let inst = sb.mascc(cmd::SETUP, &sb.main);
    assert_eq!(inst.code, 0, "{}", inst.stderr);
    let after = cli_json(sb, &argv![cmd::STATUS, "--json"], &sb.main);
    let after_hooks = after["hooks"].as_array().unwrap();
    let installed: Vec<&Value> = after_hooks.iter().filter(|h| !h["events"].as_array().unwrap().is_empty()).collect();
    let got: Vec<Value> = installed.iter().map(|h| json!([h["scope"], h["workspace_root"], h["path"]])).collect();
    let want: Vec<Value> = [&sb.main, &fx.wt_a, &fx.wt_b]
        .iter()
        .map(|w| json!(["local", w.s(), w.join(".claude").join("settings.local.json").s()]))
        .collect();
    assert_eq!(got, want);
    let mut expected = vec![
        "CwdChanged", "PermissionDenied", "PostToolBatch", "PostToolUse", "PostToolUseFailure", "PreToolUse", "SessionEnd",
        "SessionStart", "Stop", "SubagentStart", "SubagentStop", "TaskCompleted", "UserPromptSubmit", "WorktreeCreate",
        "WorktreeRemove",
    ];
    expected.sort();
    for h in &installed {
        let mut events: Vec<&str> = h["events"].as_array().unwrap().iter().map(|e| e.as_str().unwrap()).collect();
        events.sort();
        assert_eq!(events, expected);
    }
    for h in after_hooks.iter().filter(|x| x["scope"] != "local") {
        assert_eq!(h["events"], json!([]), "{}", h["path"]);
    }
}

// TS: 'debug capture on, then more calls: raw shapes lists tool_response paths'
#[test]
fn debug_capture_on_then_more_calls_raw_shapes_lists_tool_response_paths() {
    let fx = fixture();
    let sb = &fx.sb;
    let file_a = fx.file_a.s();
    assert_eq!(cli_json(sb, &argv![cmd::CAPTURE, "on", "--json"], &sb.main), json!({"raw_capture": true, "env": false}));
    ClaudeAgent::new(sb, S1, &fx.wt_a).call("Read", json!({"file_path": file_a, "offset": 1, "limit": 2}), || {
        json!({"type": "text", "file": {"filePath": file_a, "content": "def foo(a, b):\n    return a + b", "numLines": 2, "startLine": 1, "totalLines": 6}})
    });
    ClaudeAgent::new(sb, S1, &fx.wt_a)
        .agent_id(AGENT)
        .call("Bash", json!({"command": "ls"}), || json!({"stdout": "src\n", "stderr": "", "interrupted": false}));

    let shapes = cli_json(sb, &argv![cmd::CAPTURE, "shapes", "--json"], &sb.main);
    let shapes = shapes.as_array().unwrap();
    let get = |tool: &str, event: &str| shapes.iter().find(|s| s["tool_name"] == tool && s["event"] == event).cloned();
    let read_post = get("Read", "PostToolUse").unwrap_or_else(|| panic!("{}", to_json(&json!(shapes))));
    assert_eq!(read_post["payloads"], 1);
    assert_eq!(read_post["missing"], 0);
    let paths: Vec<Value> = read_post["paths"].as_array().unwrap().iter().map(|p| json!([p["path"], p["types"]])).collect();
    assert_eq!(
        paths,
        vec![
            json!(["tool_response", {"object": 1}]),
            json!(["tool_response.file", {"object": 1}]),
            json!(["tool_response.file.content", {"string": 1}]),
            json!(["tool_response.file.filePath", {"string": 1}]),
            json!(["tool_response.file.numLines", {"number": 1}]),
            json!(["tool_response.file.startLine", {"number": 1}]),
            json!(["tool_response.file.totalLines", {"number": 1}]),
            json!(["tool_response.type", {"string": 1}]),
        ]
    );
    let bash_post = get("Bash", "PostToolUse").expect("a Bash PostToolUse shape");
    let bash_paths: Vec<Value> = bash_post["paths"].as_array().unwrap().iter().map(|p| p["path"].clone()).collect();
    assert_eq!(bash_paths, vec![json!("tool_response"), json!("tool_response.interrupted"), json!("tool_response.stderr"), json!("tool_response.stdout")]);
    // PreToolUse payloads carry no tool_response.
    let read_pre = get("Read", "PreToolUse").unwrap_or(Value::Null);
    assert_eq!(json!([read_pre["payloads"], read_pre["missing"]]), json!([1, 1]));

    // The new Read used the response's startLine/numLines, and raw rows link to their calls.
    let calls = cli_json(sb, &argv![cmd::LOG, "--json"], &sb.main);
    let last_read = calls.as_array().unwrap().iter().rfind(|c| c["tool_name"] == "Read").unwrap().clone();
    let a = &last_read["accesses"][0];
    assert_eq!(json!([a["line_start"], a["line_end"], a["version_before"]]), json!([1, 2, fx.v1]));
    let shown = cli_json(sb, &argv![cmd::CAPTURE, "show", "--json", "--limit", "10"], &sb.main);
    let shown = shown.as_array().unwrap();
    assert_eq!(shown.len(), 4);
    assert!(shown.iter().all(|p| !p["call_id"].is_null()));
    assert_eq!(cli_json(sb, &argv![cmd::STATUS, "--json"], &sb.main)["totals"]["raw_payloads"], 4);
}
