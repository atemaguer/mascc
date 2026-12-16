//! Conformance: idle and dormant works (spec/store.md §5.4, spec/policy.md `warn.idle_after`, `warn.dormant_after`).
//! A work nothing was heard of for `warn.idle_after` (default 2 h) is idle: warnings about its change say so ("idle
//! for 3 hours"), at most `[low]`, at the next natural break (tier class `idle`), and arrival notes say it is idle.
//! After `warn.dormant_after` (default 24 h) it is dormant: its queued warnings are dropped (superseded `moot:
//! dormant`), no arrival note names it, until anything is heard of it again. A held work is never idle. `status`
//! shows idle and dormant works. The clock is injected (MASCC_NOW) for every hook event and command.
//!
//! These unset `MASCC_TEST_TIERS` (the tiers decide delivery) and, where they test arrival notes, `MASCC_TEST_ARRIVAL`.

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const HOUR: i64 = 3_600_000;
/// A fixed "now" for the start of each scenario: Date.UTC(2026, 10, 2, 9, 0, 0).
const T0: i64 = 1_793_610_000_000;

const GUIDE: &str = "# Guide\n\nIntro.\n\n## Install\n\nRun make.\n\n## Usage\n\nCall the tool.\n\nRun it.\n";
const README: &str = "# demo\n\nSee the guide.\n";

fn sandbox(policy: Option<Value>) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&[("docs/guide.md", GUIDE), ("README.md", README)]).workspaces(&["a", "b", "c"]).env(env::SYNC, "advise"));
    sb.unset_env(env::TEST_TIERS);
    if let Some(p) = policy {
        local_policy(&sb, &p);
    }
    at(&sb, T0);
    sb
}

/// Every mascc process the sandbox runs from now on (hook events and commands) sees `t` as now.
fn at(sb: &Sandbox, t: i64) {
    sb.set_env(env::NOW, t.to_string());
}

fn agent<'a>(sb: &'a Sandbox, name: &str, ws: &str) -> ClaudeAgent<'a> {
    let a = ClaudeAgent::new(sb, name, sb.wt(ws)).env(env::AGENT, name);
    a.start();
    a
}

/// A call that reads nothing of interest: it takes the next delivery.
fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).pre.context
}

/// The end of the agent's turn, then its next call: what the digest delivers.
fn after_turn(a: &ClaudeAgent) -> String {
    let stop = a.stop().context;
    format!("{stop}{}", poke(a))
}

fn assert_match(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "/{pattern}/ in:\n{text}");
}

/// The `ww` warnings queued for a session about another work: (delivered, superseded).
fn ww(sb: &Sandbox, session: &str) -> Vec<(bool, Option<String>)> {
    sb.sql(
        "SELECT delivered_at, json_extract(detail_json, '$.superseded') AS s FROM notification WHERE recipient_session = ? AND kind = 'ww' ORDER BY id",
        &[json!(session)],
    )
    .into_iter()
    .map(|n| (!n["delivered_at"].is_null(), n["s"].as_str().map(str::to_string)))
    .collect()
}

/// `status --json`'s `leases[].idle` of the open work in workspace `ws`.
fn idle_of(sb: &Sandbox, ws: &str) -> Value {
    let wt = sb.wt(ws);
    let s = sb.json(cmd::STATUS, &sb.main);
    s["leases"].as_array().unwrap().iter().find(|l| l["workspace"] == json!(wt.s())).map(|l| l["idle"].clone()).unwrap_or(Value::Null)
}

fn status_text(sb: &Sandbox) -> String {
    let r = sb.mascc(cmd::STATUS, &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    r.stdout
}

#[test]
fn an_active_works_conflict_interrupts_and_status_has_no_idle_work() {
    let sb = sandbox(None);
    let bob = agent(&sb, "bob", "b");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    at(&sb, T0 + HOUR);
    let alice = agent(&sb, "alice", "a");
    let wrote = alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.").context;
    let told = format!("{wrote}{}", poke(&alice));
    assert_match(&told, r"- \[high\] docs/guide\.md: bob .*\[ww\]");
    assert_match(&told, r"Their work: uncommitted, not worked on now\.");
    assert_eq!(idle_of(&sb, "b"), Value::Null, "an hour is not idle (warn.idle_after: 2h)");
    assert!(!status_text(&sb).contains("\nIdle\n"));
}

#[test]
fn an_idle_works_conflict_waits_for_a_break_is_low_and_says_how_long() {
    let sb = sandbox(None);
    let bob = agent(&sb, "bob", "b");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    at(&sb, T0 + 3 * HOUR);
    let alice = agent(&sb, "alice", "a");
    let wrote = alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.").context;
    assert!(!wrote.contains("[ww]"), "not with the write: {wrote}");
    assert_eq!(poke(&alice), "", "an idle work's change does not interrupt");
    let told = after_turn(&alice);
    assert_match(&told, r"- \[low\] docs/guide\.md: bob .*\[ww\]");
    assert_match(&told, r"Their work: uncommitted, idle for 3 hours\.");
    assert_eq!(ww(&sb, "alice"), vec![(true, None)]);

    let idle = idle_of(&sb, "b");
    assert_eq!(idle["state"], json!("idle"), "{idle}");
    assert_eq!(idle["since"].as_i64().map(|s| s <= T0 + 60_000), Some(true), "{idle}");
    let text = status_text(&sb);
    assert_match(&text, r"\nIdle\n  .*bob.* is idle \(nothing since 3 h ago\): others' warnings about it say so");
}

#[test]
fn a_dormant_work_is_not_named_until_it_is_active_again() {
    let sb = sandbox(None);
    let bob = agent(&sb, "bob", "b");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    at(&sb, T0 + 25 * HOUR);
    let alice = agent(&sb, "alice", "a");
    let wrote = alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.").context;
    let told = format!("{wrote}{}{}", poke(&alice), after_turn(&alice));
    assert!(!told.contains("bob"), "a dormant work is not named: {told}");
    assert!(ww(&sb, "alice").iter().all(|w| w.1.as_deref() == Some("moot: dormant")), "{:?}", ww(&sb, "alice"));
    assert_eq!(idle_of(&sb, "b")["state"], json!("dormant"));
    assert_match(&status_text(&sb), r"bob.* is dormant \(nothing since 25 h ago\): others are not told about it until it is active again; land or abort it");

    // Bob comes back: his work is active again, and his next change to those lines is told as any other.
    at(&sb, T0 + 25 * HOUR + 60_000);
    bob.edit("docs/guide.md", "Call the tool once.", "Call the tool just once.");
    assert_eq!(idle_of(&sb, "b"), Value::Null, "active again");
    let told = format!("{}{}", poke(&alice), after_turn(&alice));
    assert_match(&told, r"- \[high\] docs/guide\.md: bob .*\[ww\]");
}

#[test]
fn a_held_work_is_never_idle_and_the_keys_can_be_off() {
    // Held by its host: paused, not idle, however long it waits.
    let sb = sandbox(None);
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob").env(env::TASK, "t-bob");
    bob.start();
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    let held = sb.json(&["workspace", "hold", "--task", "t-bob", "--reason", "waiting on Ann", "--json"], &sb.main);
    assert_eq!(held["held"], json!(true), "{held}");
    at(&sb, T0 + 30 * HOUR);
    assert_eq!(idle_of(&sb, "b"), Value::Null, "held");
    let alice = agent(&sb, "alice", "a");
    let wrote = alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.").context;
    let told = format!("{wrote}{}", poke(&alice));
    assert_match(&told, r"- \[high\] docs/guide\.md: bob .*\[ww\]");
    assert_match(&told, r"is paused: waiting on Ann");

    // Both keys off: a work quiet for days is told as before.
    let sb = sandbox(Some(json!({"warn": {"idle_after": "off", "dormant_after": "off"}})));
    let bob = agent(&sb, "bob", "b");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    at(&sb, T0 + 72 * HOUR);
    let alice = agent(&sb, "alice", "a");
    let wrote = alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.").context;
    let told = format!("{wrote}{}", poke(&alice));
    assert_match(&told, r"- \[high\] docs/guide\.md: bob .*\[ww\]");
    assert_eq!(idle_of(&sb, "b"), Value::Null);
}

#[test]
fn arrival_notes_say_a_work_is_idle_and_leave_a_dormant_one_out() {
    let sb = sandbox(None);
    sb.unset_env(env::TEST_ARRIVAL);
    let bob = agent(&sb, "bob", "b");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    // An idle work: named, with how long ago it changed the file, and that it is idle (not "is changing").
    at(&sb, T0 + 5 * HOUR);
    let alice = agent(&sb, "alice", "a");
    let note = alice.read("docs/guide.md").context;
    assert_match(&note, r"docs/: Others here: bob \(workspace wt-b, branch b\) changed docs/guide\.md \(1 line\), 5 h ago, and is idle\.");
    // A dormant one: not named at all; the directory is quiet.
    at(&sb, T0 + 49 * HOUR);
    let carol = agent(&sb, "carol", "c");
    assert_eq!(carol.read("docs/guide.md").context, "", "a dormant work is not named");
}
