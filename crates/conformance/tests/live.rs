//! Conformance: live warnings and write leases, through hook events only.
//! - Live warnings: queued at a peer's write (the store's `notification` table), delivered in the reader's next hook
//!   answer (PreToolUse) or at once in its PostToolUse, once; coalesced; delivered on subagents' calls; policy that
//!   silences them (record paths, a rule at "off", warn.enabled false).
//! - Write leases (path rules with on_conflict deny / ask): the first writer leases the path; a prepared work keeps it,
//!   an aborted or abandoned one doesn't; a write in flight already holds it; lease.ttl of holder inactivity.
//! - Warnings judged by symbols (warn.relevance "symbol", the default): only a change that can affect the reader's work
//!   is delivered; the rest is recorded, not delivered. Python and TypeScript; fallback to lines.

use std::fs;

use mascc_conformance::anomaly_kit::{local_policy, read_lines};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n"),
    ("migrations/001.sql", "create table t (id int);\n"),
    ("README.md", "# demo\n"),
];

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap_or_else(|e| panic!("regex {s}: {e}"))
}

fn assert_match(text: &str, pattern: &str) {
    assert!(re(pattern).is_match(text), "/{pattern}/ in: {text}");
}

/// alice in wt-a, bob in wt-b, labelled by MASCC_AGENT, both started.
fn setup_with(files: &[(&str, &str)]) -> Sandbox {
    Sandbox::with(RepoOptions::new().files(files))
}

fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    let alice = ClaudeAgent::new(sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.start();
    bob.start();
    (alice, bob)
}

/// A subagent of a session: same session id, its own agent id.
fn subagent<'a>(a: &ClaudeAgent<'a>, agent_id: &str) -> ClaudeAgent<'a> {
    let mut s = ClaudeAgent::new(a.sb, &a.session, a.cwd.clone()).agent_id(agent_id);
    s.env = a.env.clone();
    s
}

/// A harmless tool call: the moment queued warnings get delivered. Returns the PreToolUse context.
fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.md"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).pre.context
}

/// Warnings queued for a session and not delivered yet.
fn pending(sb: &Sandbox, session: &str) -> i64 {
    sb.sql("SELECT COUNT(*) AS n FROM notification WHERE recipient_session = ? AND delivered_at IS NULL", &[json!(session)])[0]["n"]
        .as_i64()
        .unwrap()
}

#[derive(Debug)]
struct Note {
    severity: String,
    kind: String,
    message: String,
    delivered: bool,
    detail: Value,
}

fn notes(sb: &Sandbox, session: &str) -> Vec<Note> {
    sb.sql(
        "SELECT severity, kind, message, delivered_at, detail_json FROM notification WHERE recipient_session = ? ORDER BY id",
        &[json!(session)],
    )
    .into_iter()
    .map(|n| Note {
        severity: n["severity"].as_str().unwrap_or_default().to_string(),
        kind: n["kind"].as_str().unwrap_or_default().to_string(),
        message: n["message"].as_str().unwrap_or_default().to_string(),
        delivered: !n["delivered_at"].is_null(),
        detail: serde_json::from_str(n["detail_json"].as_str().unwrap_or("{}")).unwrap(),
    })
    .collect()
}

/// A PreToolUse alone (no tool run, no PostToolUse): an Edit or Write the agent is about to make.
fn pre_only(a: &ClaudeAgent, id: &str, tool: &str, input: Value) -> HookResult {
    let env: Vec<(&str, &str)> = a.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    a.sb.hook_as(
        &json!({"hook_event_name": "PreToolUse", "session_id": a.session, "transcript_path": a.transcript.s(), "cwd": a.cwd.s(),
                "tool_name": tool, "tool_use_id": id, "tool_input": input}),
        AgentKind::ClaudeCode,
        &env,
    )
}

fn migration_edit(a: &ClaudeAgent, id: &str, to: &str) -> HookResult {
    pre_only(a, id, "Edit", json!({"file_path": a.cwd.join("migrations/001.sql").s(), "old_string": "int", "new_string": to}))
}

fn decision(h: &HookResult) -> Option<String> {
    h.decision().map(str::to_string)
}

// ---------------------------------------------------------------- live warnings

// TS: 'conformance: live warnings' › 'a peer changes lines I read → warning delivered on my next tool call, once'
#[test]
fn live_warnings_a_peer_changes_lines_i_read_warning_delivered_on_my_next_tool_call_once() {
    let sb = setup_with(FILES);
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py");
    let b = bob.edit("src/app.py", "def foo(a):", "def foo(a, factor=2):");
    assert_eq!(b.post.as_ref().unwrap().context, "", "bob had read nothing: nothing for him");
    assert_eq!(pending(&sb, "alice"), 1);
    let next = alice.call("Glob", json!({"pattern": "*.md"}), || json!({"filenames": []}));
    let text = &next.pre.context;
    assert!(text.starts_with(&format!("{WARNING_HEADER} 1 warning about parallel work in this repository:\n")), "the first line says how many follow: {text}");
    assert_match(text, r"src/app\.py: bob \(workspace wt-b, branch b\) changed the signature of foo \(added a parameter: factor\): `def foo\(a\)` → `def foo\(a, factor=2\)` in their uncommitted work\. You read foo");
    assert_eq!(next.pre.output.as_ref().unwrap()["hookEventName"], "PreToolUse");
    assert_eq!(pending(&sb, "alice"), 0);
    assert_eq!(poke(&alice), "", "delivered only once");
}

// TS: 'conformance: live warnings' › 'I read a file a peer already changed → told immediately in my PostToolUse (relevance lines: with their edit)'
#[test]
fn live_warnings_i_read_a_file_a_peer_already_changed_told_immediately_in_my_post_tool_use() {
    for relevance in ["symbol", "lines"] {
        let sb = setup_with(FILES);
        let (alice, bob) = agents(&sb);
        local_policy(&sb, &json!({"warn": {"relevance": relevance}}));
        bob.edit("src/app.py", "def foo(a):", "def foo(a, factor=2):");
        let r = alice.read("src/app.py");
        let post = r.post.as_ref().unwrap();
        assert_eq!(post.output.as_ref().unwrap()["hookEventName"], "PostToolUse");
        assert_match(
            &post.context,
            if relevance == "symbol" {
                r"bob \(workspace wt-b, branch b\) changed the signature of foo \(added a parameter: factor\): `def foo\(a\)` → `def foo\(a, factor=2\)` in their uncommitted work\. You read foo"
            } else {
                r"bob \(workspace wt-b, branch b\) has uncommitted changes to L1, lines you just read \(`def foo\(a\):` → `def foo\(a, factor=2\):`\)"
            },
        );
    }
}

// TS: 'conformance: live warnings' › 'regression (live run): an early signature edit is reported even after later edits by the same peer'
#[test]
fn live_warnings_regression_an_early_signature_edit_is_reported_even_after_later_edits_by_the_same_peer() {
    let sb = setup_with(FILES);
    let (alice, bob) = agents(&sb);
    bob.edit("src/app.py", "def foo(a):\n    return a * 2", "def foo(a, factor):\n    return a * factor");
    bob.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1, factor=2) + foo(2, factor=2)");
    let text = alice.read("src/app.py").post.unwrap().context;
    // the signature change is listed first, the later edit too
    assert_match(&text, r"\[medium\] src/app\.py: bob \(workspace wt-b, branch b\) changed the signature of foo \(added a parameter: factor\): `def foo\(a\)` → `def foo\(a, factor\)` and what it returns: `return a \* 2` → `return a \* factor`; and changed what bar returns: `return foo\(1\) \+ foo\(2\)` → `return foo\(1, factor=2\) \+ foo\(2, factor=2\)` in their uncommitted work\. You read foo");
}

// TS: 'conformance: live warnings' › 'overlapping writes → high ww warnings to both agents'
#[test]
fn live_warnings_overlapping_writes_high_ww_warnings_to_both_agents() {
    let sb = setup_with(FILES);
    let (alice, bob) = agents(&sb);
    alice.edit("src/app.py", "def foo(a):", "def double(a):");
    let b = bob.edit("src/app.py", "def foo(a):", "def foo(a, k=1):");
    assert_match(&b.post.unwrap().context, r"\[high\] src/app\.py: alice \(workspace wt-a, branch a\) renamed foo to double in their uncommitted work\. You are also changing foo\. Whoever integrates second");
    assert_match(&poke(&alice), r"\[high\] src/app\.py: bob \(workspace wt-b, branch b\) changed the signature of foo \(added a parameter: k\): `def foo\(a\)` → `def foo\(a, k=1\)` in their uncommitted work\. You are also changing foo");
}

// TS: 'conformance: live warnings' › 'a peer changes lines I never read → no warning'
#[test]
fn live_warnings_a_peer_changes_lines_i_never_read_no_warning() {
    let sb = setup_with(FILES);
    let (alice, bob) = agents(&sb);
    read_lines(&alice, "src/app.py", 5, 2); // L5-6
    bob.edit("src/app.py", "def foo(a):", "def foo(a, k=1):"); // L1
    assert_eq!(pending(&sb, "alice"), 0);
}

// TS: 'conformance: live warnings' › 'several edits by the same peer coalesce into one warning'
#[test]
fn live_warnings_several_edits_by_the_same_peer_coalesce_into_one_warning() {
    let sb = setup_with(FILES);
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, k=1):");
    bob.edit("src/app.py", "def foo(a, k=1):", "def foo(a, k=2):");
    assert_eq!(pending(&sb, "alice"), 1);
}

// TS: 'conformance: live warnings' › "warnings for a session are delivered on its subagents' calls too"
#[test]
fn live_warnings_warnings_for_a_session_are_delivered_on_its_subagents_calls_too() {
    let sb = setup_with(FILES);
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, k=1):");
    assert_match(&poke(&subagent(&alice, "explore1")), "bob");
}

// TS: 'conformance: live warnings' › 'my own subagent changing what I read is not a warning'
#[test]
fn live_warnings_my_own_subagent_changing_what_i_read_is_not_a_warning() {
    let sb = setup_with(FILES);
    let (alice, _bob) = agents(&sb);
    alice.read("src/app.py");
    subagent(&alice, "worker1").edit("src/app.py", "def foo(a):", "def foo(a, k=1):");
    assert_eq!(pending(&sb, "alice"), 0);
}

// TS: 'conformance: live warnings' › 'policy: warnings disabled, a rule at "off", and record paths suppress warnings'
#[test]
fn live_warnings_policy_warnings_disabled_a_rule_at_off_and_record_paths_suppress_warnings() {
    let sb = setup_with(FILES);
    let (alice, bob) = agents(&sb);
    local_policy(&sb, &json!({"path_rules": [{"paths": ["src/**"], "on_conflict": "record"}]}));
    alice.read("src/app.py");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, k=1):");
    assert_eq!(pending(&sb, "alice"), 0, "record paths are observed only");

    local_policy(&sb, &json!({"rules": {"stale_read": "off"}}));
    alice.read("README.md");
    bob.edit("README.md", "# demo", "# Demo"); // a stale read: its rule is off, so nothing is queued
    assert_eq!(pending(&sb, "alice"), 0);

    local_policy(&sb, &json!({"warn": {"enabled": false}}));
    alice.edit("migrations/001.sql", "int", "bigint");
    bob.edit("migrations/001.sql", "int", "integer");
    assert_eq!(pending(&sb, "alice") + pending(&sb, "bob"), 0);
}

// ---------------------------------------------------------------- write leases

// TS: 'conformance: write leases (deny / ask policies)' › 'deny: a second agent cannot edit a leased path; the lease ends when the holder aborts'
#[test]
fn write_leases_deny_a_second_agent_cannot_edit_a_leased_path_the_lease_ends_when_the_holder_aborts() {
    let sb = setup_with(FILES);
    let (alice, bob) = agents(&sb);
    local_policy(&sb, &json!({"path_rules": [{"paths": ["migrations/**"], "on_conflict": "deny"}]}));
    let first = bob.edit("migrations/001.sql", "int", "bigint");
    assert_eq!(decision(&first.pre), None, "first writer takes the lease");

    let h = migration_edit(&alice, "toolu_lease_1", "integer");
    assert_eq!(h.decision(), Some("deny"));
    let reason = h.reason().unwrap();
    assert_match(reason, r"migrations/001\.sql is leased by bob \(workspace wt-b, branch b\)");
    assert_match(reason, r"rule #0 \(migrations/\*\*\)");

    // other paths are unaffected
    assert_eq!(decision(&alice.edit("README.md", "# demo", "# alice").pre), None);

    // A prepared work still holds its lease (prepare doesn't end it); an aborted one doesn't.
    sb.mascc(cmd::DONE, sb.wt("b"));
    assert_eq!(decision(&migration_edit(&alice, "toolu_lease_2", "integer")).as_deref(), Some("deny"), "prepared: the lease is held");
    assert_eq!(sb.mascc(cmd::DROP, sb.wt("b")).code, 0);
    let third = alice.edit("migrations/001.sql", "int", "integer");
    assert_eq!(decision(&third.pre), None, "lease released when the holder work was aborted");
}

// TS: 'conformance: write leases (deny / ask policies)' › 'an abandoned work (workspace removed) no longer holds the lease'
#[test]
fn write_leases_an_abandoned_work_workspace_removed_no_longer_holds_the_lease() {
    let sb = setup_with(FILES);
    if kinds::skip_if_clone(&sb, "b", "a git worktree is gone when its directory is; a clone is known only by what it published (its work-in-progress ref), so its lease holds until it lapses") {
        return;
    }
    let (alice, bob) = agents(&sb);
    local_policy(&sb, &json!({"path_rules": [{"paths": ["migrations/**"], "on_conflict": "deny"}]}));
    bob.edit("migrations/001.sql", "int", "bigint");
    assert_eq!(decision(&migration_edit(&alice, "toolu_abandon_1", "x")).as_deref(), Some("deny"));
    let _ = fs::remove_dir_all(sb.wt("b")); // bob's workspace is gone; no check/land has run yet
    assert_eq!(decision(&migration_edit(&alice, "toolu_abandon_2", "x")), None);
}

// TS: 'conformance: write leases (deny / ask policies)' › 'a write in flight (Pre seen, Post not yet) already holds the lease'
#[test]
fn write_leases_a_write_in_flight_pre_seen_post_not_yet_already_holds_the_lease() {
    let sb = setup_with(FILES);
    let (alice, bob) = agents(&sb);
    local_policy(&sb, &json!({"path_rules": [{"paths": ["migrations/**"], "on_conflict": "deny"}]}));
    migration_edit(&bob, "toolu_inflight_b", "x");
    assert_eq!(decision(&migration_edit(&alice, "toolu_inflight_a", "x")).as_deref(), Some("deny"));
}

// TS: 'conformance: write leases (deny / ask policies)' › 'ask, and leases expiring after their TTL of holder inactivity (the clock set with MASCC_NOW)'
#[test]
fn write_leases_ask_and_leases_expiring_after_their_ttl_of_holder_inactivity() {
    let sb = setup_with(FILES);
    let (alice, bob) = agents(&sb);
    local_policy(&sb, &json!({"lease": {"ttl": "1s"}, "path_rules": [{"paths": ["migrations/**"], "on_conflict": "ask"}]}));
    let t0: i64 = 1_793_610_000_000; // Date.UTC(2026, 10, 2, 9, 0, 0)
    sb.set_env(env::NOW, t0.to_string());
    bob.edit("migrations/001.sql", "int", "bigint");
    let file = sb.wt("a").join("migrations/001.sql");
    let write = |id: &str| pre_only(&alice, id, "Write", json!({"file_path": file.s(), "content": "x"}));
    sb.set_env(env::NOW, (t0 + 900).to_string());
    assert_eq!(decision(&write("toolu_ask_1")).as_deref(), Some("ask"));
    sb.set_env(env::NOW, (t0 + 1200).to_string());
    assert_eq!(decision(&write("toolu_ask_2")), None, "bob idle past the TTL: lease expired");
}

// TS: 'conformance: write leases (deny / ask policies)' › 'an invalid policy falls back to defaults and logs, never blocking the agent'
#[test]
fn write_leases_an_invalid_policy_falls_back_to_defaults_and_logs_never_blocking_the_agent() {
    let sb = setup_with(FILES);
    let (alice, _bob) = agents(&sb);
    fs::write(sb.store_path().parent().unwrap().join("policy.json"), r#"{"version": 1, "rules": [{"paths": "oops"}]}"#).unwrap();
    let res = alice.edit("README.md", "# demo", "# x");
    assert_eq!(res.pre.code, 0);
    assert_eq!(decision(&res.pre), None);
}

// ---------------------------------------------------------------- live warnings judged by symbols
// warn.relevance 'symbol' (the default): a warning reaches the agent only when the change can affect its work.

const UTIL: &str = "def helper(x):\n    y = x + 1\n    return y\n\n\ndef other(x):\n    return x - 1\n";
const LIB: &str = "export function area(w: number, h: number): number {\n  const a = w * h;\n  return a;\n}\n\nexport function perimeter(w: number, h: number): number {\n  return 2 * (w + h);\n}\n";
const INDEX: &str = "export { area, perimeter } from './lib';\n";

fn with_files(extra: &[(&str, &str)]) -> Sandbox {
    let mut files: Vec<(&str, &str)> = FILES.to_vec();
    for (k, v) in extra {
        files.retain(|(f, _)| f != k);
        files.push((k, v));
    }
    setup_with(&files)
}

// TS: 'conformance: live warnings judged by symbols' › 'a body-only change to a function the peer read: recorded, not delivered under symbol; delivered under lines'
#[test]
fn symbols_a_body_only_change_to_a_function_the_peer_read_recorded_not_delivered_under_symbol_delivered_under_lines() {
    for relevance in ["symbol", "lines"] {
        let sb = with_files(&[("src/util.py", UTIL)]);
        let (alice, bob) = agents(&sb);
        local_policy(&sb, &json!({"warn": {"relevance": relevance}}));
        alice.read("src/util.py");
        bob.edit("src/util.py", "y = x + 1", "y = x + 2");
        let text = poke(&alice);
        let ns = notes(&sb, "alice");
        let n = ns.first().expect("a notification");
        if relevance == "symbol" {
            assert_eq!(text, "", "nothing delivered");
            assert_eq!(n.severity, "low");
            assert!(!n.delivered);
            assert_eq!(n.detail["relevant"], false);
            assert_eq!(n.detail["precision"], "symbol");
            assert_match(&n.message, r"bob \(workspace wt-b, branch b\) changed the body of helper in their uncommitted work\. Nothing you read, call or changed depends on it\.");
        } else {
            assert_match(&text, r"\[medium\] src/util\.py: bob \(workspace wt-b, branch b\) just changed L2, lines you read \(L1-7\)");
            assert_eq!(n.detail["precision"], "lines");
        }
    }
}

// TS: 'conformance: live warnings judged by symbols' › 'a signature change to a function the peer read: delivered, high when the peer has writes'
#[test]
fn symbols_a_signature_change_to_a_function_the_peer_read_delivered_high_when_the_peer_has_writes() {
    let sb = with_files(&[("src/util.py", UTIL)]);
    let (alice, bob) = agents(&sb);
    alice.read("src/util.py");
    bob.edit("src/util.py", "def helper(x):", "def helper(x, step):");
    assert_match(&poke(&alice), r"\[medium\] src/util\.py: bob \(workspace wt-b, branch b\) changed the signature of helper \(added a parameter: step\): `def helper\(x\)` → `def helper\(x, step\)` in their uncommitted work\. You read helper, and you don't have their change in your checkout yet\. If your change depends on it, account for their change before integrating\.");
    alice.edit("README.md", "# demo", "# alice");
    alice.read("src/util.py");
    bob.edit("src/util.py", "def helper(x, step):", "def helper(x, step, scale):");
    assert_match(&poke(&alice), r"\[high\] src/util\.py: bob .* changed the signature of helper \(added 2 parameters: step, scale\)");
}

// TS: 'conformance: live warnings judged by symbols' › 'a signature change to a function the peer calls in its own edits: delivered with where it calls it, even outside the lines it read'
#[test]
fn symbols_a_signature_change_to_a_function_the_peer_calls_in_its_own_edits_delivered_with_where_it_calls_it() {
    let sb = with_files(&[("src/util.py", UTIL)]);
    let (alice, bob) = agents(&sb);
    read_lines(&alice, "src/util.py", 6, 2); // other(), not helper()
    // A call of util's helper (imported from util: a name that resolves nowhere is only a 'may use').
    alice.edit("src/app.py", "return foo(1) + foo(2)", "from util import helper\n    return foo(1) + helper(2)");
    bob.edit("src/util.py", "def helper(x):", "def helper(x, step):");
    let text = poke(&alice);
    assert_match(&text, r"\[high\] src/util\.py: bob \(workspace wt-b, branch b\) changed the signature of helper \(added a parameter: step\): `def helper\(x\)` → `def helper\(x, step\)` in their uncommitted work\. You call helper in src/app\.py lines 6–7; account for their change before integrating\.");
    assert_match(&text, r"Callers must pass step\.");
}

// TS: 'conformance: live warnings judged by symbols' › 'a change to another symbol of the same file is not delivered: to a reader, and to a writer of other symbols'
#[test]
fn symbols_a_change_to_another_symbol_of_the_same_file_is_not_delivered() {
    {
        let sb = with_files(&[("src/util.py", UTIL)]);
        let (alice, bob) = agents(&sb);
        alice.read("src/util.py");
        bob.edit("src/util.py", "def other(x):\n    return x - 1\n", "def other(x):\n    return x - 1\n\n\ndef third(x):\n    return x * 3\n");
        assert_eq!(poke(&alice), "", "bob added a function: nothing alice read depends on it");
        assert_match(&notes(&sb, "alice")[0].message, r"bob .* added third in their uncommitted work");
    }
    let sb = with_files(&[("src/util.py", UTIL)]);
    let (alice, bob) = agents(&sb);
    // alice changes helper's body, bob other's signature: different symbols, both sides withheld
    alice.edit("src/util.py", "y = x + 1", "y = x + 10");
    bob.edit("src/util.py", "def other(x):", "def other(x, k):");
    assert_eq!(poke(&alice), "");
    assert_eq!(poke(&bob), "");
    let all: Vec<Note> = notes(&sb, "alice").into_iter().chain(notes(&sb, "bob")).filter(|n| n.kind == "ww").collect();
    assert!(
        all.len() >= 2 && all.iter().all(|n| n.severity == "low" && !n.delivered && n.detail["relevant"] == false),
        "{all:?}"
    );
    // …but a change to the symbol alice is changing reaches her
    bob.edit("src/util.py", "    return y\n", "    return y * 2\n");
    assert_match(&poke(&alice), r"\[high\] src/util\.py: bob .* changed what helper returns: `return y` → `return y \* 2`; and changed the signature of other \(added a parameter: k\): `def other\(x\)` → `def other\(x, k\)` in their uncommitted work\. You are also changing helper\. Whoever integrates second");
}

// The long workload's pairs (bench/workload.ts generateLong): a disruptor changes the helper a feature calls.
const H0: &str = "# helper h0\n\n\ndef h0(x):\n    return x + 3\n";
const M0: &str = "# module m0\nfrom pkg import h0\n\n\ndef f0_0(x):\n    return h0.h0(x) + 5\n\n\ndef f0_1(x):\n    return x + 7\n";
const T0: &str = "from pkg import m0\n\n\ndef test_f0_0():\n    assert m0.f0_0(1) == 9\n";
const LONG: &[(&str, &str)] = &[("pkg/__init__.py", ""), ("pkg/h0.py", H0), ("pkg/m0.py", M0), ("tests/test_m0.py", T0)];
const FEAT: (&str, &str) =
    ("def f0_1(x):\n    return x + 7\n", "def f0_1(x):\n    return x + 7\n\n\ndef feat0_0(x):\n    return h0.h0(x) * 2\n");

fn long_workload(from: &str, to: &str, says: &str) {
    for order in ["disruptor-first", "feature-first"] {
        let sb = with_files(LONG);
        let (alice, bob) = agents(&sb);
        if order == "disruptor-first" {
            bob.edit("pkg/h0.py", from, to);
        }
        alice.read("pkg/h0.py");
        alice.edit("pkg/m0.py", FEAT.0, FEAT.1);
        if order == "feature-first" {
            bob.edit("pkg/h0.py", from, to);
        }
        let mut text = poke(&alice);
        if text.is_empty() {
            text = notes(&sb, "alice").into_iter().filter(|n| n.delivered).map(|n| n.message).collect::<Vec<_>>().join("\n");
        }
        assert!(re(says).is_match(&text), "{order}: {text}");
        let ns = notes(&sb, "alice");
        let told = ns.iter().find(|n| n.message.starts_with("pkg/h0.py:"));
        assert_eq!(told.map(|n| n.detail["relevant"].clone()), Some(json!(true)));
        if order == "feature-first" {
            assert_match(&text, r"You call h0 in pkg/m0\.py lines 9–14; account for their change before integrating\.");
            assert_eq!(told.unwrap().severity, "high", "alice has writes");
        } else {
            assert!(re(r"You read h0, and you don't have their change in your checkout yet").is_match(&text), "told when she read it, before her edits: {text}");
        }
    }
}

// TS: 'conformance: live warnings judged by symbols' › `long workload, disruptor ${kind}: the feature that calls the helper is told, both orders` (param)
#[test]
fn symbols_long_workload_disruptor_param_the_feature_that_calls_the_helper_is_told_both_orders() {
    long_workload("def h0(x):\n    return x + 3", "def h0(x, y):\n    return x + y + 3", r"changed the signature of h0 \(added a parameter: y\)");
}

// TS: 'conformance: live warnings judged by symbols' › `long workload, disruptor ${kind}: …` (rename)
#[test]
fn symbols_long_workload_disruptor_rename_the_feature_that_calls_the_helper_is_told_both_orders() {
    long_workload("def h0(x):", "def h0_v2(x):", r"renamed h0 to h0_v2");
}

// TS: 'conformance: live warnings judged by symbols' › `long workload, disruptor ${kind}: …` (return)
#[test]
fn symbols_long_workload_disruptor_return_the_feature_that_calls_the_helper_is_told_both_orders() {
    long_workload("return x + 3", "return (x + 3, x)", r"changed what h0 returns");
}

// TS: 'conformance: live warnings judged by symbols' › "long workload noise: the disruptor is not told about the feature's new test and new function"
#[test]
fn symbols_long_workload_noise_the_disruptor_is_not_told_about_the_features_new_test_and_new_function() {
    let sb = with_files(LONG);
    let (alice, bob) = agents(&sb);
    // bob (disruptor) reads the tests, changes h0's signature and updates the call in m0
    bob.read("tests/test_m0.py");
    bob.edit("pkg/h0.py", "def h0(x):", "def h0(x, y=0):");
    bob.edit("pkg/m0.py", "return h0.h0(x) + 5", "return h0.h0(x, 0) + 5");
    // alice (feature) adds a function to m0 and its test
    alice.edit("pkg/m0.py", FEAT.0, FEAT.1);
    alice.edit("tests/test_m0.py", "    assert m0.f0_0(1) == 9\n", "    assert m0.f0_0(1) == 9\n\n\ndef test_feat0_0():\n    assert m0.feat0_0(1) == 8\n");
    assert_eq!(poke(&bob), "", "{:?}", notes(&sb, "bob"));
    let b = notes(&sb, "bob");
    assert!(b.len() >= 2 && b.iter().all(|n| !n.delivered && n.detail["relevant"] == false), "{b:?}");
}

// TS: 'conformance: live warnings judged by symbols' › 'TypeScript: a body-only change is withheld; a signature change and a removed re-export reach a caller'
#[test]
fn symbols_typescript_a_body_only_change_is_withheld_a_signature_change_and_a_removed_reexport_reach_a_caller() {
    let sb = with_files(&[("src/lib.ts", LIB), ("src/index.ts", INDEX), ("src/main.ts", "import { area } from './index';\nexport const x = 1;\n")]);
    let (alice, bob) = agents(&sb);
    alice.read("src/lib.ts");
    bob.edit("src/lib.ts", "const a = w * h;", "const a = h * w;");
    assert_eq!(poke(&alice), "");
    bob.edit("src/lib.ts", "export function area(w: number, h: number): number", "export function area(w: number, h: number, unit: string): number");
    assert_match(&poke(&alice), r"\[medium\] src/lib\.ts: bob .* changed the signature of area \(added a parameter: unit\): `export function area\(w: number, h: number\): number` → `export function area\(w: number, h: number, unit: string\): number` in their uncommitted work\. You read area");

    alice.read("src/index.ts");
    // A call of index's perimeter (imported from it: a free name that resolves nowhere is only a 'may use').
    alice.edit("src/main.ts", "import { area } from './index';", "import { area, perimeter } from './index';");
    alice.edit("src/main.ts", "export const x = 1;", "export const x = perimeter(1, 2);");
    bob.edit("src/index.ts", "export { area, perimeter } from './lib';", "export { area } from './lib';");
    assert_match(&poke(&alice), r"\[high\] src/index\.ts: bob .* stopped exporting perimeter in their uncommitted work\. You call perimeter in src/main\.ts line 2");
}

// TS: 'conformance: live warnings judged by symbols' › 'fallback to lines: a file without a parser, and versions that are not comparable'
#[test]
fn symbols_fallback_to_lines_a_file_without_a_parser_and_versions_that_are_not_comparable() {
    let sb = with_files(&[("src/util.py", UTIL)]);
    let (alice, bob) = agents(&sb);
    // `symbol` judges a file without a parser by lines (the default, `auto`, by names: tests/signals.rs).
    local_policy(&sb, &json!({"warn": {"relevance": "symbol"}}));
    alice.read("migrations/001.sql");
    bob.edit("migrations/001.sql", "int", "bigint");
    assert_match(&poke(&alice), r"\[medium\] migrations/001\.sql: bob .* just changed L1, lines you read");
    assert_eq!(notes(&sb, "alice")[0].detail["precision"], "lines");
    // alice changed util.py outside her recorded writes: bob's change can't be compared by symbols
    fs::write(sb.wt("a").join("src/util.py"), UTIL.replace("x - 1", "x - 2")).unwrap();
    alice.read("src/util.py");
    bob.edit("src/util.py", "y = x + 1", "y = x + 2");
    let ns = notes(&sb, "alice");
    let n = ns.last().unwrap();
    assert_ne!(n.detail["precision"], "symbol");
    assert!(n.delivered || n.detail["relevant"] != false, "line-level warnings are delivered");
}
