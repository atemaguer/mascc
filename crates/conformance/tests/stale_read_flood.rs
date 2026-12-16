//! Conformance: stale reads of what a work only read don't flood its agent (spec/hooks.md "Warning delivery",
//! spec/policy.md `warn.reads_fade_after` and "Moot"). A stale read whose reader's newest access of the file came more
//! than `warn.reads_fade_after` (default 2 h) before the change is moot (`moot: faded read`), never delivered; several
//! stale reads at one delivery are one message with a count, the first files and the command that lists each; a stale
//! read the agent's own change depends on (`uses`) is told as before, whatever its age. The clock is injected
//! (MASCC_NOW) for every hook event and command.
//!
//! These unset `MASCC_TEST_TIERS` (the tiers decide delivery).

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const HOUR: i64 = 3_600_000;
const T0: i64 = 1_793_610_000_000;
const N: usize = 12;

fn page(i: usize) -> String {
    format!("# Page {i}\n\nIntro {i}.\n\n## Usage\n\nCall tool {i}.\n")
}

fn sandbox(policy: Option<Value>) -> Sandbox {
    let pages: Vec<(String, String)> = (1..=N).map(|i| (format!("docs/p{i:02}.md"), page(i))).collect();
    let mut files: Vec<(&str, &str)> = pages.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    files.push(("README.md", "# demo\n\nSee the guide.\n"));
    let sb = Sandbox::with(RepoOptions::new().files(&files).workspaces(&["a", "b"]).env(env::SYNC, "advise"));
    sb.unset_env(env::TEST_TIERS);
    if let Some(p) = policy {
        local_policy(&sb, &p);
    }
    at(&sb, T0);
    sb
}

fn at(sb: &Sandbox, t: i64) {
    sb.set_env(env::NOW, t.to_string());
}

fn agent<'a>(sb: &'a Sandbox, name: &str, ws: &str) -> ClaudeAgent<'a> {
    let a = ClaudeAgent::new(sb, name, sb.wt(ws)).env(env::AGENT, name);
    a.start();
    a
}

fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).pre.context
}

fn after_turn(a: &ClaudeAgent) -> String {
    let stop = a.stop().context;
    format!("{stop}{}", poke(a))
}

fn assert_match(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "/{pattern}/ in:\n{text}");
}


/// The stale reads queued for alice: (delivered, superseded).
fn stale(sb: &Sandbox) -> Vec<(bool, Option<String>)> {
    sb.sql("SELECT delivered_at, json_extract(detail_json, '$.superseded') AS s FROM notification WHERE recipient_session = 'alice' AND kind = 'stale_read' ORDER BY id", &[])
        .into_iter()
        .map(|n| (!n["delivered_at"].is_null(), n["s"].as_str().map(str::to_string)))
        .collect()
}

fn read_all(a: &ClaudeAgent) {
    for i in 1..=N {
        a.read(&format!("docs/p{i:02}.md"));
    }
}

/// Bob changes every page, then commits and lands; what alice hears while his work is uncommitted, then after it landed.
fn bob_changes_every_page(sb: &Sandbox, alice: &ClaudeAgent) -> (String, String) {
    let bob = agent(sb, "bob", "b");
    for i in 1..=N {
        bob.edit(&format!("docs/p{i:02}.md"), &format!("Call tool {i}."), &format!("Call tool {i} twice."));
    }
    let live = format!("{}{}", poke(alice), after_turn(alice));
    bob.commit("Twice");
    let r = sb.mascc(&argv![cmd::LAND], sb.wt("b"));
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let landed = format!("{}{}", poke(alice), after_turn(alice));
    (live, landed)
}

#[test]
fn reads_long_before_the_change_are_moot_not_told() {
    let sb = sandbox(None);
    let alice = agent(&sb, "alice", "a");
    read_all(&alice);
    at(&sb, T0 + 72 * HOUR);
    poke(&alice);
    let (live, landed) = bob_changes_every_page(&sb, &alice);
    assert!(!live.contains("[stale_read]"), "read three days before: {live}");
    assert!(!landed.contains("[stale_read]"), "read three days before: {landed}");
    let s = stale(&sb);
    assert!(s.len() >= 2 * N && s.iter().all(|x| x.1.as_deref() == Some("moot: faded read") || x.1.as_deref() == Some("moot: landed")), "{s:?}");
    // The landing check still has them, as before.
    let r = sb.mascc(&argv![cmd::CHECK], sb.wt("a"));
    assert_match(&r.stdout, r"docs/p12\.md.*\[stale_read\]");
}

#[test]
fn several_recent_stale_reads_are_one_message_with_a_count_and_the_command_that_lists_them() {
    let sb = sandbox(None);
    let alice = agent(&sb, "alice", "a");
    read_all(&alice);
    at(&sb, T0 + HOUR);
    let (live, landed) = bob_changes_every_page(&sb, &alice);
    for told in [&live, &landed] {
        assert_eq!(warning_items(told).len(), 1, "one message: {told}");
        assert_match(told, r"(?m)^- \[medium\] 12 files you only read changed since you read them, in docs/: p01\.md, p02\.md, p03\.md and 9 more( \(bob \(workspace wt-b, branch b\)\))?\. None of them changed a signature or a name your code uses\. \[stale_read\]\n  Do: read a file again before you rely on it\. Details: `mascc check --live`\.$");
        assert!(!told.contains("more (run"), "all of them at once: {told}");
    }
    assert_match(&live, r"\(bob \(workspace wt-b, branch b\)\)");
    assert!(stale(&sb).iter().all(|x| x.0 || x.1.is_some()), "each one delivered or moot: {:?}", stale(&sb));
}

#[test]
fn with_reads_fade_after_off_old_reads_are_told_grouped() {
    let sb = sandbox(Some(json!({"warn": {"reads_fade_after": "off"}})));
    let alice = agent(&sb, "alice", "a");
    read_all(&alice);
    at(&sb, T0 + 72 * HOUR);
    poke(&alice);
    let (_, landed) = bob_changes_every_page(&sb, &alice);
    assert_match(&landed, r"- \[medium\] 12 files you only read changed since you read them, in docs/: p01\.md, p02\.md, p03\.md and 9 more\. ");
    let d = sb.json(&argv![cmd::POLICY, "show"], &sb.main);
    assert_eq!(d["warn"]["reads_fade_after_ms"], Value::Null);
}

#[test]
fn a_stale_read_the_agents_change_depends_on_is_told_whatever_its_age() {
    let sb = sandbox(None);
    let alice = agent(&sb, "alice", "a");
    read_all(&alice);
    alice.edit("README.md", "See the guide.", "See the guide.\n\nUsage: [page 1](docs/p01.md#usage).");
    at(&sb, T0 + 72 * HOUR);
    poke(&alice);
    let bob = agent(&sb, "bob", "b");
    bob.edit("docs/p01.md", "## Usage", "## Running");
    bob.edit("docs/p02.md", "Call tool 2.", "Call tool 2 twice.");
    let told = poke(&alice);
    assert_eq!(warning_items(&told).len(), 1, "{told}");
    assert_match(&told, r"Your README\.md line 5 refers to `#usage`; you read lines 1–7 of it\. \[stale_read\]");
    let s = stale(&sb);
    assert!(s.iter().any(|x| x.1.as_deref() == Some("moot: faded read")), "the read of docs/p02.md faded, though it is [high] (alice's work writes): {s:?}");
}
