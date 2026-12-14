//! Conformance: hook events from Claude Code and Codex are recorded, and warnings reach the other agent at its next
//! tool call, in its own context.

use mascc_conformance::scenario::{AREA_SIG, FILES};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

fn rx(re: &str) -> Regex {
    Regex::new(re).expect("a regex")
}

/// `mode:path` of each access of a call.
fn modes(call: &Value) -> Vec<String> {
    call["accesses"]
        .as_array()
        .expect("accesses")
        .iter()
        .map(|x| format!("{}:{}", x["mode"].as_str().unwrap_or(""), x["resource"]["path"].as_str().unwrap_or("")))
        .collect()
}

// TS: 'a Claude Code session: its calls, their workspace and accesses are in log --json, sessions --json and the store'
#[test]
fn a_claude_code_session_is_in_log_sessions_and_the_store() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let wt_a = sb.wt("a");
    let a = ClaudeAgent::new(&sb, "cc-alice", &wt_a);
    assert_eq!(a.start().code, 0);
    let read = a.read("pkg/geo.py");
    let edit = a.edit("pkg/report.py", "return \"area \"", "return \"area: \"");
    let bash = a.bash("python3 -m pytest -q", || "1 passed".to_string());
    for c in [&read, &edit, &bash] {
        assert_eq!((c.pre.code, c.post.as_ref().map(|p| p.code)), (0, Some(0)));
    }
    assert_eq!(sb.errors_log(), None);

    let calls = sb.json(cmd::LOG, &sb.main);
    let calls = calls.as_array().expect("an array");
    let rows: Vec<Value> = calls
        .iter()
        .map(|c| json!([c["tool_use_id"], c["session_id"], c["tool_name"], c["status"], c["workspace_root"], c["branch"]]))
        .collect();
    assert_eq!(
        rows,
        vec![
            json!([read.tool_use_id, "cc-alice", "Read", "ok", wt_a.s(), "a"]),
            json!([edit.tool_use_id, "cc-alice", "Edit", "ok", wt_a.s(), "a"]),
            json!([bash.tool_use_id, "cc-alice", "Bash", "ok", wt_a.s(), "a"]),
        ]
    );
    let m: Vec<Vec<String>> = calls.iter().map(modes).collect();
    assert_eq!(m, vec![vec!["read:pkg/geo.py"], vec!["write:pkg/report.py"], vec!["exec:"]]);

    let sessions = sb.json(cmd::SESSIONS, &sb.main);
    let srows: Vec<Value> = sessions
        .as_array()
        .expect("an array")
        .iter()
        .map(|s| json!([s["id"], s["workspace_root"], s["calls"], s["reads"], s["writes"]]))
        .collect();
    assert_eq!(srows, vec![json!(["cc-alice", wt_a.s(), 3, 1, 1])]);
    let row = sb.sql("SELECT s.agent_kind, w.locator AS workspace_root, s.branch FROM session s LEFT JOIN workspace w ON w.id = s.workspace_id WHERE s.id = ?", &[json!("cc-alice")]);
    assert_eq!(row[0], json!({"agent_kind": "claude-code", "workspace_root": wt_a.s(), "branch": "a"}));
    let blob = git(&wt_a, &["hash-object", "pkg/report.py"]);
    let w = sb.sql(
        "SELECT a.version_after AS v FROM access a JOIN call c ON c.id = a.call_id WHERE c.tool_use_id = ? AND a.mode = 'write'",
        &[json!(edit.tool_use_id)],
    );
    assert_eq!(w.first().map(|r| r["v"].clone()), Some(json!(blob)), "the write is recorded with the blob it left");
}

// TS: 'a Codex session: exec ids, apply_patch writes and shell reads are recorded as a codex agent'
#[test]
fn a_codex_session_is_recorded_as_a_codex_agent() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let cx = CodexAgent::new(&sb, "cx-carol", sb.wt("a"));
    cx.start();
    let cat = cx.cat("pkg/geo.py");
    let patch = cx.patch("pkg/geo.py", "    return w * h\n", "    return w * h  # m2\n");
    assert_eq!(
        [cat.pre.code, cat.post.as_ref().map_or(-99, |p| p.code), patch.pre.code, patch.post.as_ref().map_or(-99, |p| p.code)],
        [0, 0, 0, 0]
    );
    let s = sb.sql("SELECT agent_kind FROM session WHERE id = ?", &[json!("cx-carol")]);
    assert_eq!(s.first().map(|r| r["agent_kind"].clone()), Some(json!("codex")));
    let calls = sb.json(cmd::LOG, &sb.main);
    let calls = calls.as_array().expect("an array");
    let p = calls.iter().find(|c| c["tool_use_id"] == patch.tool_use_id.as_str());
    let ids: Vec<&Value> = calls.iter().map(|c| &c["tool_use_id"]).collect();
    let p = p.unwrap_or_else(|| panic!("{}", to_json(&json!(ids))));
    assert!(
        p["accesses"].as_array().expect("accesses").iter().any(|x| x["mode"] == "write" && x["resource"]["path"] == "pkg/geo.py"),
        "{}",
        to_json(&p["accesses"])
    );
    assert_eq!(sb.errors_log(), None);
}

// TS: 'the harness: `--agent` (or MASCC_HARNESS) names it and turns the guess off; an unknown one does nothing; without either, the guess'
#[test]
fn the_harness_agent_or_mascc_harness_names_it() {
    let sb = Sandbox::new();
    let wt = sb.wt("a");
    let kind = |id: &str| -> Option<String> {
        sb.sql("SELECT agent_kind FROM session WHERE id = ?", &[json!(id)]).first().and_then(|r| r["agent_kind"].as_str().map(str::to_string))
    };
    // A Claude Code payload that looks like Codex (no transcript, an exec- id): --agent claude-code keeps it Claude Code.
    let looks_codex = |id: &str| {
        json!({"session_id": id, "cwd": wt.s(), "transcript_path": null, "hook_event_name": "PreToolUse", "tool_name": "Read",
               "tool_use_id": format!("exec-{id}"), "tool_input": {"file_path": wt.join("README.md").s()}})
    };
    assert_eq!(sb.hook_as(&looks_codex("c1"), AgentKind::ClaudeCode, &[]).code, 0);
    assert_eq!(kind("c1").as_deref(), Some("claude-code"));
    // Without --agent (a hook command from an older setup): guessed.
    sb.hook_as(&looks_codex("g1"), AgentKind::Guess, &[]);
    assert_eq!(kind("g1").as_deref(), Some("codex"));
    // MASCC_HARNESS has the meaning of --agent; --agent wins over it.
    sb.hook_as(&looks_codex("e1"), AgentKind::Guess, &[(env::HARNESS, "claude-code")]);
    assert_eq!(kind("e1").as_deref(), Some("claude-code"));
    sb.hook_as(
        &json!({"session_id": "e2", "cwd": wt.s(), "hook_event_name": "SessionStart", "transcript_path": "/t"}),
        AgentKind::Guess,
        &[(env::HARNESS, "codex")],
    );
    assert_eq!(kind("e2").as_deref(), Some("codex"));
    sb.hook_as(&looks_codex("e3"), AgentKind::ClaudeCode, &[(env::HARNESS, "codex")]);
    assert_eq!(kind("e3").as_deref(), Some("claude-code"));
    // A session stored as Codex doesn't carry over to an event that names Claude Code.
    sb.hook_as(
        &json!({"session_id": "g1", "cwd": wt.s(), "hook_event_name": "SessionEnd", "transcript_path": "/t"}),
        AgentKind::ClaudeCode,
        &[],
    );
    assert_eq!(kind("g1").as_deref(), Some("claude-code"));
    // An unknown harness: one line on stderr, exit 0, no answer, nothing recorded.
    let calls = sb.sql("SELECT id FROM call", &[]).len();
    type Case<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)]);
    let cases: [Case; 2] = [(&["--agent", "gemini"], &[]), (&[], &[(env::HARNESS, "gemini")])];
    for (args, extra) in cases {
        let mut input = looks_codex("u1");
        input["tool_use_id"] = json!("x");
        let mut e = vec![(env::HOOK_MARKER, "1")];
        e.extend_from_slice(extra);
        let r = sb.mascc_with(&argv![cmd::HOOK, args], &wt, Some(&to_json(&input)), &e);
        assert_eq!(r.code, 0);
        assert_eq!(r.stdout, "");
        assert_eq!(r.stderr.trim().split('\n').count(), 1, "{}", r.stderr);
        assert!(rx(r"^mascc hook: unknown harness 'gemini'").is_match(&r.stderr), "{}", r.stderr);
    }
    assert_eq!(sb.sql("SELECT id FROM call", &[]).len(), calls, "nothing recorded");
    assert_eq!(kind("u1"), None);
}

// TS: 'a read, then another agent changes the signature: the warning comes with the reader\'s next tool call, once'
#[test]
fn a_read_then_another_agent_changes_the_signature_warned_once() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.start();
    bob.start();
    assert_eq!(alice.read("pkg/geo.py").context, "");
    let change = bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    assert_eq!(warning_items(&change.context).len(), 0, "the writer is not warned about its own change");

    let next = alice.read("README.md");
    assert!(next.pre.context.starts_with(WARNING_HEADER), "delivered before the call runs (PreToolUse): {}", next.context);
    let items = warning_items(&next.context);
    assert_eq!(items.len(), 1, "{}", next.context);
    assert!(rx(r"pkg/geo\.py").is_match(&items[0]), "{}", items[0]);
    assert!(rx(r"cc-bob").is_match(&items[0]), "{}", items[0]);
    assert!(rx(r"area").is_match(&items[0]), "{}", items[0]);
    assert!(rx(r"def area\(w, h, unit\)").is_match(&next.context), "the warning shows the new signature: {}", next.context);
    assert!(rx(r" \[stale_read\]$").is_match(&items[0]), "the warning line ends with the finding id: {}", items[0]);

    assert_eq!(warning_items(&alice.read("README.md").context).len(), 0, "not delivered twice");
    let n = sb.sql(
        "SELECT COUNT(*) AS n FROM notification WHERE recipient_session = 'cc-alice' AND delivered_at IS NOT NULL AND path = 'pkg/geo.py'",
        &[],
    );
    assert_eq!(n[0]["n"], 1);
}

// TS: 'a Claude Code agent\'s change reaches a Codex agent that read the file, at its next call'
#[test]
fn a_claude_code_agents_change_reaches_a_codex_agent() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let cx = CodexAgent::new(&sb, "cx-carol", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    cx.start();
    cx.cat("pkg/geo.py");
    cx.patch("pkg/report.py", "    return \"area \" + str(geo.area(w, h))\n", "    return \"area \" + str(geo.area(w, h)) + \" m2\"\n");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    let next = cx.shell("ls", String::new);
    let items = warning_items(&next.context);
    assert!(!items.is_empty(), "{}", next.context);
    assert!(items.iter().any(|i| rx(r"pkg/geo\.py").is_match(i) && rx(r"area").is_match(i)), "{}", next.context);
}

// TS: 'two agents edit the same lines: the second writer is warned at its next call'
#[test]
fn two_agents_edit_the_same_lines_the_second_writer_is_warned() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.edit("pkg/geo.py", "    return w * h\n", "    return w * h * 1.0\n");
    bob.edit("pkg/geo.py", "    return w * h\n", "    return abs(w * h)\n");
    let next_a = alice.read("README.md");
    let next_b = bob.read("README.md");
    let mut all = warning_items(&next_a.context);
    all.extend(warning_items(&next_b.context));
    assert!(all.iter().any(|i| rx(r"pkg/geo\.py").is_match(i)), "{}\n---\n{}", next_a.context, next_b.context);
    assert!(warning_items(&next_a.context).iter().any(|i| rx(r"cc-bob").is_match(i)), "alice hears of bob's write: {}", next_a.context);
    assert!(all.iter().all(|i| rx(r" \[(ww|stale_read)\]$").is_match(i)), "each warning line ends with its finding id: {}", all.join("\n"));
}
