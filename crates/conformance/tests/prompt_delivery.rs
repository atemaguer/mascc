//! Conformance: a prompt delivers what interrupts (spec/hooks.md "Warning delivery", "The feed and the hook"). A host
//! that wakes an idle session with a prompt of its own may get an answer without any tool call ("noted, nothing to
//! do"): the `UserPromptSubmit` hook delivers the session's queued `interrupt` warnings in `additionalContext`, once
//! and marked delivered, as `PreToolUse` would; `digest` ones stay for the tool calls and natural breaks. Claude Code
//! and Codex alike.
//!
//! Every other conformance test runs with `MASCC_TEST_TIERS=off`; these unset it, so the tiers decide what interrupts.

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const GUIDE: &str = "# Guide\n\nIntro.\n\n## Install\n\nRun make.\n\n## Usage\n\nCall the tool.\n\nRun it.\n";
const README: &str = "# demo\n\nSee the guide.\n";

fn sandbox() -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&[("docs/guide.md", GUIDE), ("README.md", README)]).env(env::SYNC, "advise"));
    sb.unset_env(env::TEST_TIERS);
    sb
}

fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    let alice = ClaudeAgent::new(sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.start();
    bob.start();
    (alice, bob)
}

fn prompt(a: &ClaudeAgent) -> HookResult {
    a.event("UserPromptSubmit", json!({ "prompt": "Main moved; carry on." }))
}

/// A call that reads nothing of interest: it takes the next delivery.
fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).pre.context
}

fn assert_match(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "/{pattern}/ in:\n{text}");
}

/// The notifications queued for a session: (kind, delivered).
fn notes(sb: &Sandbox, session: &str) -> Vec<(String, bool)> {
    sb.sql("SELECT kind, delivered_at FROM notification WHERE recipient_session = ? ORDER BY id", &[json!(session)])
        .into_iter()
        .map(|n| (n["kind"].as_str().unwrap_or_default().to_string(), !n["delivered_at"].is_null()))
        .collect()
}

#[test]
fn an_interrupt_warning_is_delivered_at_the_prompt_once_and_not_again_at_the_next_tool_call() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    let woken = prompt(&alice);
    assert_eq!(woken.output.as_ref().and_then(|o| o["hookEventName"].as_str()), Some("UserPromptSubmit"), "{}", woken.stdout);
    assert_match(&woken.context, r"(?m)^\[mascc\] 1 warning about parallel work in this repository:\n- \[high\] docs/guide\.md: bob .*\[ww\]");
    assert!(notes(&sb, "alice").iter().any(|n| n.0 == "ww" && n.1), "marked delivered: {:?}", notes(&sb, "alice"));
    assert!(!poke(&alice).contains("[ww]"), "not again at the next tool call");
    assert_eq!(prompt(&alice).context, "", "nor at the next prompt");
}

#[test]
fn a_digest_warning_waits_for_a_tool_call_after_a_natural_break_not_for_the_prompt() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    assert_eq!(prompt(&alice).context, "", "a stale read is digest: not at the prompt");
    assert_eq!(poke(&alice), "", "nor at a tool call before a natural break");
    // The end of the turn makes the digest due; the next prompt still says nothing, and the turn's digest comes at the
    // next tool call.
    assert_eq!(alice.stop().context, "");
    assert_eq!(prompt(&alice).context, "", "the prompt after the turn's end: still no digest");
    assert!(notes(&sb, "alice").iter().all(|n| !n.1), "still queued: {:?}", notes(&sb, "alice"));
    assert_match(&poke(&alice), r"docs/guide\.md: bob .* \[stale_read\]");
    assert!(notes(&sb, "alice").iter().all(|n| n.1), "delivered: {:?}", notes(&sb, "alice"));
}

#[test]
fn codex_a_prompt_delivers_what_interrupts_as_for_claude_code() {
    let sb = sandbox();
    let cx = CodexAgent::new(&sb, "cx1", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    cx.start();
    bob.start();
    cx.patch("docs/guide.md", "Call the tool.", "Call the tool twice.");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    let woken = cx.event("UserPromptSubmit", json!({ "prompt": "Main moved; carry on.", "turn_id": "turn-2" }));
    assert_eq!(woken.output.as_ref().and_then(|o| o["hookEventName"].as_str()), Some("UserPromptSubmit"), "{}", woken.stdout);
    assert_match(&woken.context, r"- \[high\] docs/guide\.md: bob .*\[ww\]");
    assert!(notes(&sb, "cx1").iter().any(|n| n.0 == "ww" && n.1), "{:?}", notes(&sb, "cx1"));
    let next = cx.shell("ls", || "docs\n".into());
    assert!(!next.context.contains("[ww]"), "once: {}", next.context);
}

#[test]
fn a_full_answer_lists_the_prompts_warnings_and_the_feed_lists_them_gone() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    let alice = alice.env("MASCC_ANSWER", "full");
    alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    let feed = sb.json(&argv!["findings", "--all"], &sb.main);
    let cursor = feed["cursor"].as_str().unwrap().to_string();
    let queued: Vec<Value> = feed["works"].as_array().unwrap().iter().flat_map(|g| g["warnings"].as_array().cloned().unwrap_or_default()).filter(|w| w["kind"] == "ww").collect();
    // Alice's: about bob's change.
    let ww = queued.iter().find(|w| w["text"].as_str().is_some_and(|t| t.contains(": bob "))).unwrap_or_else(|| panic!("{feed:#}"));
    let woken = prompt(&alice);
    let a: Value = serde_json::from_str(&woken.stdout).unwrap();
    let ws = a["mascc"]["warnings"].as_array().unwrap();
    assert!(ws.iter().any(|w| w["id"] == ww["id"] && w["delivery"] == "interrupt"), "{a:#}");
    assert_match(a["hookSpecificOutput"]["additionalContext"].as_str().unwrap(), r"\[ww\]");
    let after = sb.json(&argv!["findings", "--all", "--since", &cursor], &sb.main);
    let gone: Vec<&Value> = after["works"].as_array().unwrap().iter().flat_map(|g| g["gone"].as_array().unwrap().iter()).collect();
    assert!(gone.iter().any(|g| g["id"] == ww["id"] && g["why"] == "delivered"), "{after:#}");
}
