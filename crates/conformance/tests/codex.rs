//! Conformance: Codex CLI support, as Codex sends its hook events (payloads observed from codex-cli 0.157.1 and 0.163.0):
//! test results that may or may not prove success, apply_patch writes, shell reads and writes, policy
//! decisions Codex can take, mixed Claude Code and Codex sessions, and `setup --agent codex`.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use mascc_conformance::sandbox_env::{mascc_hooks, read_json, write_local_policy};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const APP: &str = "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n";
const UTIL: &str = "from app import foo\n\nprint(foo(3))\n";
const FILES: &[(&str, &str)] = &[("src/app.py", APP), ("src/util.py", UTIL)];

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES))
}

fn matches(pattern: &str, text: &str) -> bool {
    Regex::new(pattern).unwrap_or_else(|e| panic!("regex {pattern}: {e}")).is_match(text)
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// What one Codex tool call returned: its two hooks' answers, and its tool_use_id.
struct Call {
    pre: HookResult,
    post: HookResult,
    id: String,
}

const DEFAULT_RESPONSE: &str = "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess.\n";

/// One Codex tool call (Pre → tool runs → Post), shaped like the real payloads, through `hook --agent codex`.
fn codex_call(sb: &Sandbox, session: &str, cwd: &Path, tool: &str, input: Value, mutate: Option<&dyn Fn()>, response: Option<Value>) -> Call {
    let id = format!("exec-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed) + 1);
    let base = json!({
        "session_id": session, "cwd": cwd.s(), "tool_name": tool, "tool_input": input, "tool_use_id": id,
        "turn_id": format!("turn-{session}"), "model": "gpt-5.6-luna", "permission_mode": "default", "transcript_path": null,
    });
    let mut pre_p = base.clone();
    pre_p["hook_event_name"] = json!("PreToolUse");
    let pre = sb.hook_as(&pre_p, AgentKind::Codex, &[]);
    if let Some(m) = mutate {
        m();
    }
    let mut post_p = base;
    post_p["hook_event_name"] = json!("PostToolUse");
    post_p["tool_response"] = response.unwrap_or_else(|| json!(DEFAULT_RESPONSE));
    let post = sb.hook_as(&post_p, AgentKind::Codex, &[]);
    Call { pre, post, id }
}

fn bash(sb: &Sandbox, session: &str, cwd: &Path, command: &str, response: Value) -> Call {
    codex_call(sb, session, cwd, "Bash", json!({"command": command}), None, Some(response))
}

fn apply_patch(sb: &Sandbox, session: &str, wt: &Path, patch: &str, mutate: &dyn Fn()) -> Call {
    codex_call(sb, session, wt, "apply_patch", json!({"command": patch}), Some(mutate), None)
}

fn checkpoints(sb: &Sandbox) -> i64 {
    sb.sql("SELECT COUNT(*) AS n FROM notification WHERE kind = 'checkpoint'", &[])[0]["n"].as_i64().unwrap()
}

/// A Claude Code agent's Edit of a file in its workspace.
fn claude_edit(sb: &Sandbox, session: &str, wt: &Path, rel: &str, from: &str, to: &str) {
    ClaudeAgent::new(sb, session, wt).edit(rel, from, to);
}

// ---------------------------------------------------------------- Codex test results

// TS: 'replay November 7 failures without --agent: exec ids select Codex, never Claude success-by-event'
#[test]
fn test_results_replay_november_7_failures_without_agent() {
    let fixtures: Value = read_json(fixture("codex-green.json"));
    for fx in fixtures.as_array().unwrap() {
        for explicit_status in [false, true] {
            let sb = sandbox();
            let wt = sb.wt("a");
            ClaudeAgent::new(&sb, "writer", &wt).write("src/app.py", "changed\n");
            let mut p = fx["payload"].clone();
            p["cwd"] = json!(wt.s());
            if explicit_status {
                p.as_object_mut().unwrap().remove("turn_id"); // exec ids alone must also select Codex.
            }
            // The old hook command has no --agent. SessionStart initially falls back to Claude; the first exec fixes it.
            sb.hook_as(&json!({"session_id": p["session_id"], "cwd": wt.s(), "hook_event_name": "SessionStart"}), AgentKind::Guess, &[]);
            let mut pre = p.clone();
            pre["hook_event_name"] = json!("PreToolUse");
            pre.as_object_mut().unwrap().remove("tool_response");
            sb.hook_as(&pre, AgentKind::Guess, &[]);
            let response = if explicit_status { json!({"exit_code": fx["exitCode"], "stdout": p["tool_response"]}) } else { p["tool_response"].clone() };
            let mut post = p.clone();
            post["tool_response"] = response;
            let result = sb.hook_as(&post, AgentKind::Guess, &[]);
            let passed = fx["exitCode"].as_i64() == Some(0); // The successful fixture is an isolated node:test command.
            assert_eq!(
                matches("Checkpoint:.*passed", &result.context),
                passed,
                "call #{}, status {explicit_status}: {}",
                fx["call"],
                result.context
            );
            assert_eq!(sb.sql("SELECT agent_kind FROM session WHERE id = ?", &[p["session_id"].clone()])[0]["agent_kind"], "codex");
            assert_eq!(checkpoints(&sb), if passed { 1 } else { 0 });
            assert_eq!(
                sb.sql("SELECT prompt_id FROM call WHERE tool_use_id = ?", &[p["tool_use_id"].clone()])[0]["prompt_id"],
                if explicit_status { Value::Null } else { json!("turn-replay") }
            );
        }
    }
}

// TS: 'unknown, chained and truncated Codex results cannot enqueue a passing checkpoint'
#[test]
fn test_results_unknown_chained_and_truncated_cannot_enqueue_a_passing_checkpoint() {
    let sb = sandbox();
    let wt = sb.wt("a");
    ClaudeAgent::new(&sb, "writer", &wt).write("src/app.py", "changed\n");
    let footer = "# tests 1\n# suites 0\n# pass 1\n# fail 0\n# cancelled 0\n# skipped 0\n# todo 0\n# duration_ms 1\n";
    let cases: Vec<(&str, Value)> = vec![
        ("npm test", json!({"exit_code": 1, "stdout": footer})),
        ("npm test", json!(footer.replacen("# pass 1", "# pass 0", 1).replacen("# fail 0", "# fail 1", 1))),
        ("npm test", json!("# fail 0\n")),
        ("npm test", json!(format!("Warning: truncated output\n{footer}"))),
        ("npm test", json!(&footer[..footer.len() - 10])),
        ("npm test; echo done", json!({"exit_code": 0, "stdout": footer})),
        ("cat old.log; npm test > new.log", json!(footer)),
    ];
    for (command, response) in cases {
        let result = bash(&sb, "unknown", &wt, command, response);
        assert!(!matches("Checkpoint:.*passed", &result.post.context), "{command}: {}", result.post.context);
    }
    let unknown = bash(&sb, "unknown", &wt, "npm test", json!(""));
    assert!(matches("Ran the tests.*result unknown", &unknown.post.context), "{}", unknown.post.context);
    assert_eq!(checkpoints(&sb), 0);
    let passed = bash(&sb, "unknown", &wt, "npm test", json!(footer));
    assert!(matches("Checkpoint: `npm test` passed", &passed.post.context), "{}", passed.post.context);
}

// TS: '0.163.0 Bash PostToolUse sends stdout alone for failed and successful tests: neither proves success'
#[test]
fn test_results_0_163_0_bash_post_tool_use_sends_stdout_alone() {
    let sb = sandbox();
    let wt = sb.wt("a");
    let file = wt.join("src/app.py");
    let f = file.clone();
    apply_patch(
        &sb,
        "cx-status",
        &wt,
        &format!("*** Begin Patch\n*** Update File: {}\n@@\n-    return a * 2\n+    return a * 3\n*** End Patch", file.s()),
        &move || fs::write(&f, APP.replacen("a * 2", "a * 3", 1)).unwrap(),
    );
    // Captured with mascc debug capture from separate, foreground `node --test` calls on 2026-11-06.
    // Both events were PostToolUse with tool_name Bash and tool_input.command. The response was
    // only TAP stdout, even for exit 1: no exit_code field or "Exit code: N" wrapper. Trimmed here.
    let payloads = [
        ("node --test fail.test.cjs", "TAP version 13\nnot ok 1 - intentional failure\n# tests 1\n# pass 0\n# fail 1\n"),
        ("node --test pass.test.cjs", "TAP version 13\nok 1 - intentional pass\n# tests 1\n# pass 1\n# fail 0\n"),
    ];
    for (command, response) in payloads {
        let Call { post, .. } = bash(&sb, "cx-status", &wt, command, json!(response));
        assert_eq!(post.code, 0);
        assert!(!matches("Checkpoint:|passed", &post.context), "{command}");
    }
    assert_eq!(sb.sql("SELECT COUNT(*) AS n FROM txn_event WHERE kind = 'boundary'", &[])[0]["n"], 0);
    assert_eq!(checkpoints(&sb), 0);
    // Keep support for older responses with an explicit status; failure must not consume the checkpoint.
    let failed = bash(&sb, "cx-status", &wt, "node --test fail.test.cjs", json!("Exit code: 1\nOutput:\nnot ok 1\n"));
    assert!(!matches("Checkpoint:", &failed.post.context), "{}", failed.post.context);
    let passed = bash(&sb, "cx-status", &wt, "node --test pass.test.cjs", json!("Exit code: 0\nOutput:\nok 1\n"));
    assert!(matches("Checkpoint: `node --test pass.test.cjs` passed", &passed.post.context), "{}", passed.post.context);
}

// ---------------------------------------------------------------- Codex apply_patch and policy

// TS: 'apply_patch: exact multi-hunk ranges, version stamps, turn_id → prompt, agent kind and model'
#[test]
fn apply_patch_exact_multi_hunk_ranges_version_stamps_prompt_kind_and_model() {
    let sb = sandbox();
    let wt = sb.wt("a");
    let file = wt.join("src/app.py");
    let before = fs::read_to_string(&file).unwrap();
    let after = before
        .replacen("def foo(a):\n    return a * 2", "def foo(a, factor=2):\n    \"\"\"doc\"\"\"\n    return a * factor", 1)
        .replacen("return foo(1) + foo(2)", "return foo(1, 3) + foo(2)", 1);
    // The real envelope uses absolute paths and context-free hunks.
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-def foo(a):\n-    return a * 2\n+def foo(a, factor=2):\n+    \"\"\"doc\"\"\"\n+    return a * factor\n@@\n-    return foo(1) + foo(2)\n+    return foo(1, 3) + foo(2)\n*** End Patch",
        file.s()
    );
    sb.hook_as(
        &json!({"session_id": "cx1", "cwd": wt.s(), "hook_event_name": "SessionStart", "source": "startup", "model": "gpt-5.6-luna"}),
        AgentKind::Codex,
        &[],
    );
    let f = file.clone();
    let Call { id, .. } = apply_patch(&sb, "cx1", &wt, &patch, &move || fs::write(&f, &after).unwrap());
    let accs = sb.sql(
        "SELECT a.*, res.path FROM access a JOIN call c ON c.id = a.call_id JOIN resource res ON res.id = a.resource_id WHERE c.tool_use_id = ? ORDER BY a.id",
        &[json!(id)],
    );
    let got: Vec<Value> =
        accs.iter().map(|a| json!([a["mode"], a["path"], a["old_start"], a["old_end"], a["line_start"], a["line_end"]])).collect();
    assert_eq!(got, vec![json!(["write", "src/app.py", 1, 2, 1, 3]), json!(["write", "src/app.py", 6, 6, 7, 7])]);
    let orig = sb.base.join("orig.py");
    fs::write(&orig, &before).unwrap();
    assert_eq!(accs[0]["version_before"], git(&wt, &["hash-object", orig.s()]), "version_before = the pre-image the patch applied to");
    assert_eq!(accs[0]["version_after"], git(&wt, &["hash-object", file.s()]));
    let call = &sb.sql("SELECT prompt_id, pre_state_json FROM call WHERE tool_use_id = ?", &[json!(id)])[0];
    assert_eq!(call["prompt_id"], "turn-cx1", "turn_id becomes the prompt grouping");
    let pre_state = call["pre_state_json"].as_str().expect("pre_state_json is text");
    assert!(!pre_state.contains("\"texts\""), "pre-image texts are dropped after Post");
    let s = &sb.sql("SELECT agent_kind, model FROM session WHERE id = 'cx1'", &[])[0];
    assert_eq!(stable(s), stable(&json!({"agent_kind": "codex", "model": "gpt-5.6-luna"})));
}

// TS: 'apply_patch add, delete and move'
#[test]
fn apply_patch_add_delete_and_move() {
    let sb = sandbox();
    let wt = sb.wt("a");
    let patch = "*** Begin Patch\n*** Add File: src/new.py\n+x = 1\n*** Delete File: src/util.py\n*** Update File: src/app.py\n*** Move to: src/core.py\n@@\n-def foo(a):\n+def foo(a, b):\n*** End Patch";
    let w = wt.clone();
    let Call { id, .. } = apply_patch(&sb, "cx2", &wt, patch, &move || {
        fs::write(w.join("src/new.py"), "x = 1\n").unwrap();
        fs::remove_file(w.join("src/util.py")).unwrap();
        fs::write(w.join("src/core.py"), fs::read_to_string(w.join("src/app.py")).unwrap().replacen("def foo(a):", "def foo(a, b):", 1)).unwrap();
        fs::remove_file(w.join("src/app.py")).unwrap();
    });
    let rows = sb.sql(
        "SELECT res.path, a.version_before IS NOT NULL AS had, a.version_after IS NOT NULL AS has, a.detail_json FROM access a JOIN call c ON c.id = a.call_id JOIN resource res ON res.id = a.resource_id WHERE c.tool_use_id = ? ORDER BY a.id",
        &[json!(id)],
    );
    // As Object.fromEntries: the last row of a path wins.
    let by = |p: &str| rows.iter().rev().find(|r| r["path"] == p).unwrap_or_else(|| panic!("no access to {p}: {rows:?}")).clone();
    assert_eq!(by("src/new.py")["had"], 0);
    assert_eq!(by("src/new.py")["has"], 1);
    assert_eq!(by("src/util.py")["has"], 0);
    assert!(by("src/util.py")["detail_json"].as_str().unwrap().contains("\"deleted\":true"));
    assert_eq!(by("src/app.py")["has"], 0, "moved away");
    assert!(by("src/core.py")["detail_json"].as_str().unwrap().contains("moved_from"));
}

// TS: 'an `ask` policy decision becomes a deny for Codex (Codex fails hook runs that answer ask)'
#[test]
fn apply_patch_an_ask_policy_decision_becomes_a_deny_for_codex() {
    let sb = sandbox();
    write_local_policy(&sb, &json!({"path_rules": [{"paths": ["src/app.py"], "on_conflict": "ask"}]}));
    claude_edit(&sb, "claude1", &sb.wt("b"), "src/app.py", "return a * 2", "return a * 3"); // a Claude Code agent holds the lease
    let file = sb.wt("a").join("src/app.py");
    let pre = sb.hook_as(
        &json!({
            "session_id": "cx3", "cwd": sb.wt("a").s(), "hook_event_name": "PreToolUse", "tool_name": "apply_patch", "tool_use_id": "exec-ask",
            "turn_id": "t",
            "tool_input": {"command": format!("*** Begin Patch\n*** Update File: {}\n@@\n-    return a * 2\n+    return a * 4\n*** End Patch", file.s())},
        }),
        AgentKind::Codex,
        &[],
    );
    assert_eq!(pre.decision(), Some("deny"));
    let reason = pre.reason().unwrap();
    assert!(matches("Approval required .*Codex hooks can't ask", reason), "{reason}");
    assert!(matches("leased by", reason), "{reason}");
}

// TS: 'mixed agents: a Codex patch notifies a Claude Code agent that read the lines, and vice versa'
#[test]
fn apply_patch_mixed_agents_notify_each_other() {
    let sb = sandbox();
    let claude = ClaudeAgent::new(&sb, "claude2", sb.wt("b"));
    sb.hook_as(
        &json!({"hook_event_name": "SessionStart", "session_id": "claude2", "cwd": sb.wt("b").s(), "source": "startup"}),
        AgentKind::ClaudeCode,
        &[(env::AGENT, "claudia")],
    );
    sb.hook_as(
        &json!({"hook_event_name": "SessionStart", "session_id": "cx4", "cwd": sb.wt("a").s(), "source": "startup", "model": "gpt-5.6-luna"}),
        AgentKind::Codex,
        &[],
    );
    claude.read("src/app.py");
    let file = sb.wt("a").join("src/app.py");
    let f = file.clone();
    apply_patch(
        &sb,
        "cx4",
        &sb.wt("a"),
        &format!("*** Begin Patch\n*** Update File: {}\n@@\n-def foo(a):\n+def foo(a, factor):\n*** End Patch", file.s()),
        &move || fs::write(&f, fs::read_to_string(&f).unwrap().replacen("def foo(a):", "def foo(a, factor):", 1)).unwrap(),
    );
    // Claude's next call receives the notice
    let next = claude.call("Glob", json!({"pattern": "*.md"}), || json!({"filenames": []}));
    assert!(
        matches(
            r"src/app\.py: agent cx4 \(workspace wt-a, branch a\) changed the signature of foo \(added a parameter: factor\): `def foo\(a\)` → `def foo\(a, factor\)` in their uncommitted work\. You read foo",
            &next.pre.context
        ),
        "{}",
        next.pre.context
    );
    // and Claude's overlapping edit notifies Codex, through Codex's own output channel
    claude.edit("src/app.py", "def foo(a):", "def foo(a, k=1):");
    let cx = bash(&sb, "cx4", &sb.wt("a"), "python3 src/util.py", json!("6\n"));
    assert!(
        matches(
            r"claudia \(workspace wt-b, branch b\) changed the signature of foo \(added a parameter: k\): `def foo\(a\)` → `def foo\(a, k=1\)` in their uncommitted work\. You are also changing foo",
            &cx.pre.context
        ),
        "{}",
        cx.pre.context
    );
}

// ---------------------------------------------------------------- Codex reads and writes through Bash (shell analysis, D6)

// TS: 'the real discovery payload: sed -n ranges become line reads; rg becomes a Grep predicate plus hit lines'
#[test]
fn shell_the_real_discovery_payload_sed_ranges_and_rg_predicate() {
    let sb = sandbox();
    let wt = sb.wt("a");
    let command = r"sed -n '1,220p' src/app.py && printf '\n--- src/util.py ---\n' && sed -n '1,220p' src/util.py && printf '\n--- foo usages ---\n' && rg -n --hidden --glob '!.git' '\bfoo\b' .";
    let stdout = format!(
        "{APP}\n--- src/util.py ---\n{UTIL}\n--- foo usages ---\n./src/app.py:1:def foo(a):\n./src/app.py:6:    return foo(1) + foo(2)\n./src/util.py:1:from app import foo\n./src/util.py:3:print(foo(3))\n"
    );
    let Call { id, .. } = bash(&sb, "cx5", &wt, command, json!(stdout));
    let accs = sb.sql(
        "SELECT a.mode, res.kind, res.path, res.predicate, a.line_start, a.line_end, a.version_before, a.detail_json FROM access a JOIN call c ON c.id = a.call_id LEFT JOIN resource res ON res.id = a.resource_id WHERE c.tool_use_id = ? ORDER BY a.id",
        &[json!(id)],
    );
    let detail = |a: &Value| -> Value { serde_json::from_str(a["detail_json"].as_str().unwrap()).unwrap() };
    let exec = accs.iter().find(|a| a["mode"] == "exec").unwrap();
    assert_eq!(detail(exec)["opaque"], false, "fully understood");
    let reads: Vec<Value> = accs
        .iter()
        .filter(|a| a["mode"] == "read" && detail(a)["via"] == "shell")
        .map(|a| json!([a["path"], a["line_start"], a["line_end"]]))
        .collect();
    assert_eq!(reads, vec![json!(["src/app.py", 1, 6]), json!(["src/util.py", 1, 3])], "ranges clamped to the file length");
    assert_eq!(accs.iter().find(|a| a["mode"] == "read").unwrap()["version_before"], git(&wt, &["hash-object", wt.join("src/app.py").s()]));
    let pred = accs.iter().find(|a| a["mode"] == "predicate").unwrap();
    let predicate: Value = serde_json::from_str(pred["predicate"].as_str().unwrap()).unwrap();
    assert_eq!(
        stable(&predicate),
        stable(&json!({"glob": null, "i": null, "multiline": null, "output_mode": "content", "path": ".", "pattern": r"\bfoo\b", "tool": "Grep", "type": null}))
    );
    assert_eq!(detail(pred)["matches"], json!(["src/app.py", "src/util.py"]));
    let hits: Vec<Value> = accs
        .iter()
        .filter(|a| a["mode"] == "read" && detail(a)["via"] == "shell-search")
        .map(|a| json!([a["path"], a["line_start"], a["line_end"]]))
        .collect();
    assert_eq!(
        hits,
        vec![json!(["src/app.py", 1, 1]), json!(["src/app.py", 6, 6]), json!(["src/util.py", 1, 1]), json!(["src/util.py", 3, 3])]
    );
}

// TS: 'a heredoc write is diffed into exact ranges; shell writes are subject to leases'
#[test]
fn shell_a_heredoc_write_is_diffed_into_exact_ranges_and_shell_writes_are_leased() {
    let sb = sandbox();
    let wt = sb.wt("a");
    let file = wt.join("src/util.py");
    let next = "from app import foo\n\nprint(foo(3, 2))\n";
    let Call { id, .. } = codex_call(
        &sb,
        "cx6",
        &wt,
        "Bash",
        json!({"command": format!("cat > src/util.py <<'EOF'\n{next}EOF")}),
        Some(&|| fs::write(&file, next).unwrap()),
        Some(json!("")),
    );
    let w = sb.sql(
        "SELECT a.old_start, a.old_end, a.line_start, a.line_end, a.detail_json FROM access a JOIN call c ON c.id = a.call_id WHERE c.tool_use_id = ? AND a.mode = 'write'",
        &[json!(id)],
    );
    let ranges: Vec<Value> = w.iter().map(|x| json!([x["old_start"], x["old_end"], x["line_start"], x["line_end"]])).collect();
    assert_eq!(ranges, vec![json!([3, 3, 3, 3])]);
    assert!(w[0]["detail_json"].as_str().unwrap().contains("\"via\":\"shell\""), "{}", w[0]["detail_json"]);
    // a deny lease held by another agent blocks Codex's shell write. (The old test put the lease on src/util.py,
    // which cx6 had just written: Claude's Edit was itself denied, and only passed because it ran anyway.)
    write_local_policy(&sb, &json!({"path_rules": [{"paths": ["src/app.py"], "on_conflict": "deny"}]}));
    let held = ClaudeAgent::new(&sb, "claude3", sb.wt("b")).edit("src/app.py", "return a * 2", "return a * 4");
    assert!(!held.denied, "nobody else holds src/app.py");
    let pre = sb.hook_as(
        &json!({"session_id": "cx6", "cwd": wt.s(), "hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "exec-lease",
                "turn_id": "t", "tool_input": {"command": "sed -i 's/2/5/' src/app.py"}}),
        AgentKind::Codex,
        &[],
    );
    assert_eq!(pre.decision(), Some("deny"));
    assert!(matches(r"src/app\.py is leased by agent claude3", pre.reason().unwrap()), "{}", pre.reason().unwrap());
}

// ---------------------------------------------------------------- setup --agent codex

// TS: 'writes .codex/hooks.json in every workspace with Codex events and --agent codex; idempotent; uninstall removes'
#[test]
fn setup_writes_codex_hooks_in_every_workspace_idempotent_uninstall_removes() {
    let sb = sandbox();
    let res = sb.mascc(&argv![cmd::SETUP, "--agent", "codex"], &sb.main);
    assert_eq!(res.code, 0, "{}", res.stderr);
    assert!(matches(r"trust them: open /hooks in Codex", &res.stdout), "{}", res.stdout);
    for root in [sb.main.clone(), sb.wt("a"), sb.wt("b")] {
        let cfg = read_json(root.join(".codex").join("hooks.json"));
        let mut keys: Vec<&String> = cfg["hooks"].as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["PostToolUse", "PreToolUse", "SessionEnd", "SessionStart", "Stop", "SubagentStart", "SubagentStop", "UserPromptSubmit"]);
        let command = cfg["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(matches(r"^MASCC_HOOK=1 .* hook --agent codex$", command), "{command}");
        assert_eq!(cfg["hooks"]["PreToolUse"][0]["matcher"], "*");
    }
    let exclude = fs::read_to_string(sb.main.join(".git").join("info").join("exclude")).unwrap();
    assert!(matches(r"(?m)^/\.codex/hooks\.json$", &exclude), "{exclude}");
    let again = sb.mascc(&argv![cmd::SETUP, "--agent", "codex"], &sb.main).stdout;
    assert!(matches("already up to date", &again), "{again}");
    let verbose = sb.mascc(&argv![cmd::STATUS, "--verbose"], &sb.main).stdout;
    assert!(matches("codex project", &verbose), "{verbose}");
    let status = sb.mascc(cmd::STATUS, &sb.main).stdout;
    assert!(matches(r"Hooks\s+Codex in 3 workspaces of 3", &status), "{status}");
    let un = sb.mascc(&argv![cmd::UNINSTALL, "--agent", "codex"], &sb.main);
    assert_eq!(un.code, 0, "{}", un.stderr);
    assert!(read_json(sb.wt("a").join(".codex").join("hooks.json")).get("hooks").is_none());
}

// TS: '--agent all, --print, and the user scope honours CODEX_HOME'
#[test]
fn setup_agent_all_print_and_user_scope_honours_codex_home() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
    let all = sb.mascc(&argv![cmd::SETUP, "--agent", "all"], &sb.main);
    assert_eq!(all.code, 0, "{}", all.stderr);
    assert!(sb.main.join(".claude").join("settings.local.json").exists() && sb.main.join(".codex").join("hooks.json").exists());
    let printed: Value = serde_json::from_str(&sb.mascc(&argv![cmd::SETUP, "--print", "--agent", "codex"], &sb.main).stdout).unwrap();
    let pre = &printed["hooks"]["PreToolUse"];
    let truthy = !(pre.is_null() || pre == &json!(false) || pre == &json!(0) || pre == &json!(""));
    assert!(truthy && printed["hooks"].get("PostToolUseFailure").is_none());
    assert_eq!(mascc_hooks(&printed).1.len(), 1);
    let codex_home = sb.home.join("codex-home");
    assert_eq!(
        sb.mascc_with(&argv![cmd::SETUP, "--agent", "codex", "--scope", "user"], &sb.main, None, &[("CODEX_HOME", codex_home.s())]).code,
        0
    );
    assert!(codex_home.join("hooks.json").exists());
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--agent", "nope"], &sb.main).code, 1);
}

// ---------------------------------------------------------------- what a Codex agent is told when it has to bring main in itself

/// What Codex is told after advice to merge or rebase: its sandbox may stop git (src/hook.ts adaptOutput).
const CODEX_GIT_DENIED: &str =
    "If git cannot write here (a sandbox error such as \"Operation not permitted\" or \"unable to lock\"), tell the user, and do not continue against the old code.";

enum Alice<'a> {
    Codex(CodexAgent<'a>),
    Claude(ClaudeAgent<'a>),
}

fn advice_to_rebase(codex: bool) {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).env(env::SYNC, "advise"));
    let alice =
        if codex { Alice::Codex(CodexAgent::new(&sb, "cx-alice", sb.wt("a"))) } else { Alice::Claude(ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"))) };
    let read = || match &alice {
        Alice::Codex(a) => a.cat("src/app.py").context,
        Alice::Claude(a) => a.read("src/app.py").context,
    };
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    read();
    match &alice {
        Alice::Codex(a) => {
            a.patch("src/app.py", "def foo(a):\n", "def double(a):\n");
        }
        Alice::Claude(a) => {
            a.edit("src/app.py", "def foo(a):", "def double(a):");
        }
    }
    // bob's uncommitted change to the line alice changed: a live warning, with no advice to merge or rebase.
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor=2):");
    let live = read();
    assert!(matches("cc-bob .*uncommitted", &live), "{live}");
    assert!(!live.contains(CODEX_GIT_DENIED), "{live}");
    // bob's change reaches main (plain git): `check --warn` tells alice to rebase.
    git(sb.wt("b"), &["add", "-A"]);
    git(sb.wt("b"), &["commit", "-q", "-m", "bob: factor"]);
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    assert_ne!(sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main).code, 2);
    let told = read();
    assert!(matches("rebase onto main", &told), "{told}");
    assert_eq!(told.matches(CODEX_GIT_DENIED).count(), if codex { 1 } else { 0 }, "{told}");
}

// TS: 'Codex: advice to rebase gets the sandbox sentence, once; a warning without such advice is unchanged'
#[test]
fn codex_advice_to_rebase_gets_the_sandbox_sentence_once() {
    advice_to_rebase(true);
}

// TS: 'Claude Code: advice to rebase is unchanged; a warning without such advice is unchanged'
#[test]
fn claude_code_advice_to_rebase_is_unchanged() {
    advice_to_rebase(false);
}
