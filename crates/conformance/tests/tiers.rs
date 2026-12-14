//! Conformance: the tiers of delivery (spec/hooks.md "Warning delivery", spec/policy.md `signals.tier`). Each kind
//! lands in its tier: what interrupts at the agent's next tool call (ww, breaks, the exceptions), what waits for a
//! natural break (stale reads, sync notices, "another agent is in this checkout" after the first time), what is only
//! recorded (reads of another workspace by themselves, anything moot); one message per other work and topic; the
//! overrides (`signals.tier`, `signals.delivery`); the ceiling on interruptions (`signals.budget`).
//!
//! Every other conformance test runs with `MASCC_TEST_TIERS=off` (warnings delivered as before the tiers); these unset
//! it.

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const GUIDE: &str = "# Guide\n\nIntro.\n\n## Install\n\nRun make.\n\n## Usage\n\nCall the tool.\n\nRun it.\n";
const README: &str = "# demo\n\nSee the guide.\n";
const APP: &str = "def connect(cfg):\n    return cfg[\"port\"]\n";
const UTIL: &str = "RATE = 3\n";

fn sandbox(policy: Option<Value>) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&[("docs/guide.md", GUIDE), ("README.md", README), ("app.py", APP), ("src/util.py", UTIL)]).env(env::SYNC, "advise"));
    sb.unset_env(env::TEST_TIERS);
    if let Some(p) = policy {
        local_policy(&sb, &p);
    }
    sb
}

fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    let alice = ClaudeAgent::new(sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.start();
    bob.start();
    (alice, bob)
}

/// A call that reads nothing of interest: it takes the next delivery.
fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).pre.context
}

fn assert_match(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "/{pattern}/ in:\n{text}");
}

/// The notifications queued for a session: (kind, delivered, superseded).
fn notes(sb: &Sandbox, session: &str) -> Vec<(String, bool, Option<String>)> {
    sb.sql("SELECT kind, delivered_at, json_extract(detail_json, '$.superseded') AS s FROM notification WHERE recipient_session = ? ORDER BY id", &[json!(session)])
        .into_iter()
        .map(|n| (n["kind"].as_str().unwrap_or_default().to_string(), !n["delivered_at"].is_null(), n["s"].as_str().map(str::to_string)))
        .collect()
}

fn held(sb: &Sandbox, ws: &str) -> String {
    let r = sb.mascc(&argv![cmd::STATUS, "--warnings", "--verbose"], sb.wt(ws));
    assert_eq!(r.code, 0, "{}", r.stderr);
    r.stdout
}

// ---------------------------------------------------------------- each kind in its tier

#[test]
fn interrupt_lines_both_works_wrote_are_told_at_the_next_tool_call() {
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    let told = poke(&alice);
    assert_match(&told, r"- \[high\] docs/guide\.md: bob .*\[ww\]");
}

#[test]
fn interrupt_a_name_the_agents_own_lines_use_changed_by_parse() {
    // The exception "a changed or removed name the work uses": alice's new line links to the heading bob renames.
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    alice.edit("README.md", "See the guide.", "See the guide.\n\nInstall: [guide](docs/guide.md#install).");
    bob.edit("docs/guide.md", "## Install", "## Setup");
    let told = poke(&alice);
    assert_match(&told, r"Your README\.md line 5 refers to `#install`\. \[stale_read\]");
}

#[test]
fn digest_a_stale_read_waits_for_a_commit_a_passing_test_run_or_the_end_of_the_turn() {
    for at in ["commit", "tests", "turn", "request"] {
        let sb = sandbox(None);
        let (alice, bob) = agents(&sb);
        alice.read("docs/guide.md");
        bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
        assert_eq!(poke(&alice), "", "{at}: alice only read it: not at the next call");
        assert_eq!(poke(&alice), "", "{at}: still held");
        let told = match at {
            "commit" => {
                alice.edit("README.md", "# demo", "# Demo");
                alice.commit("Capitalize the title").context
            }
            "tests" => {
                alice.edit("README.md", "# demo", "# Demo");
                alice
                    .call("Bash", json!({"command": "pytest -q", "description": "tests"}), || {
                        json!({"stdout": "3 passed in 0.01s", "stderr": "", "interrupted": false, "isImage": false, "exit_code": 0})
                    })
                    .context
            }
            "turn" => {
                assert_eq!(alice.stop().context, "", "{at}: nothing said at Stop");
                poke(&alice)
            }
            _ => {
                let shown = held(&sb, "a");
                assert_match(&shown, r"^\(digest\) - \[medium\] docs/guide\.md: bob ");
                shown
            }
        };
        assert_match(&told, r"docs/guide\.md: bob .* \(adds `--fast`\)\. You read lines 1–13 of it\. \[stale_read\]");
        assert!(notes(&sb, "alice").iter().all(|n| n.1), "{at}: delivered");
        assert_eq!(poke(&alice), "", "{at}: once");
    }
}

#[test]
fn record_a_read_of_another_workspace_by_itself_is_recorded_not_said() {
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    bob.edit("src/util.py", "RATE = 3", "RATE = 4");
    let other = sb.wt("b").join("src/util.py");
    alice.call("Read", json!({"file_path": other.s()}), || {
        json!({"type": "text", "file": {"filePath": other.s(), "content": "RATE = 4\n", "numLines": 1, "startLine": 1, "totalLines": 1}})
    });
    let r = sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main);
    assert_ne!(r.code, 2, "{}", r.stderr);
    assert!(notes(&sb, "alice").iter().any(|n| n.0 == "isolation_violation"), "{:?}", notes(&sb, "alice"));
    assert!(!poke(&alice).contains("Isolation broken: you accessed"));
    alice.edit("README.md", "# demo", "# Demo");
    assert!(!alice.commit("Capitalize").context.contains("Isolation broken: you accessed"), "not in the digest either");
    assert_match(&held(&sb, "a"), r"\(silent\) - \[\w+\] .*Isolation broken: you accessed src/util\.py in workspace wt-b");
}

// One review pass over another workspace is one row, not one per file: still
// recorded, never said, and while it is undelivered a later read of another file there updates it.
#[test]
fn record_reads_of_several_files_of_another_workspace_are_one_silent_row() {
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    bob.edit("src/util.py", "RATE = 3", "RATE = 4");
    let read_b = |f: &str| {
        let p = sb.wt("b").join(f);
        alice.call("Read", json!({"file_path": p.s()}), || {
            json!({"type": "text", "file": {"filePath": p.s(), "content": sb.read_file(sb.wt("b"), f), "numLines": 1, "startLine": 1, "totalLines": 1}})
        });
    };
    let check = || {
        let r = sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main);
        assert_ne!(r.code, 2, "{}", r.stderr);
    };
    read_b("src/util.py");
    check();
    read_b("app.py");
    read_b("README.md");
    check();
    assert!(!poke(&alice).contains("Isolation broken"));
    let rows = sb.sql("SELECT message, delivered_at FROM notification WHERE recipient_session = 'alice' AND kind = 'isolation_violation'", &[]);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0]["delivered_at"].is_null(), "{rows:?}");
    assert_match(rows[0]["message"].as_str().unwrap(), r"^Isolation broken: you read 3 files in workspace wt-b \(another agent's uncommitted work\)");
    assert_match(&held(&sb, "a"), r"\(silent\) - \[medium\] Isolation broken: you read 3 files in workspace wt-b");
}

#[test]
fn another_agent_in_this_checkout_interrupts_the_first_time_then_waits_for_the_digest() {
    let sb = sandbox(None);
    let alice = ClaudeAgent::new(&sb, "alice-session", sb.wt("a"));
    let carol = ClaudeAgent::new(&sb, "carol-session", sb.wt("a"));
    alice.start();
    alice.read("README.md");
    carol.start();
    carol.read("app.py");
    // The first time: at alice's next tool call.
    assert_match(&poke(&alice), r"Another agent \(agent carol-se\) started working in this same checkout \(wt-a\)");
    // Told again (the landing check's finding): it waits for the digest.
    alice.edit("README.md", "# demo", "# Demo");
    let r = sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main);
    assert_ne!(r.code, 2, "{}", r.stderr);
    let again: Vec<_> = notes(&sb, "alice-session").into_iter().filter(|n| n.0 == "isolation_violation" && !n.1).collect();
    assert!(!again.is_empty(), "{:?}", notes(&sb, "alice-session"));
    assert!(!poke(&alice).contains("working in your workspace"), "the second time is not an interruption");
    assert_match(&held(&sb, "a"), r"\(digest\) .*working in your workspace at the same time");
}

// ---------------------------------------------------------------- moot

#[test]
fn moot_a_stale_read_of_work_that_landed_since_is_recorded_not_delivered() {
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    assert_eq!(poke(&alice), "", "a stale read waits for the digest");
    bob.commit("Fast");
    let r = sb.mascc(&argv![cmd::LAND], sb.wt("b"));
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    alice.edit("README.md", "# demo", "# Demo");
    let digest = alice.commit("Capitalize").context;
    assert!(!digest.contains("in their uncommitted work"), "the live one is moot: bob's work landed\n{digest}");
    let ns = notes(&sb, "alice");
    assert!(ns.iter().any(|n| n.0 == "stale_read" && n.2.as_deref() == Some("moot: landed")), "{ns:?}");
}

// ---------------------------------------------------------------- consolidation

#[test]
fn consolidation_one_message_per_other_work_and_topic() {
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.");
    alice.edit("README.md", "See the guide.", "See the guide twice.");
    poke(&alice);
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    bob.edit("README.md", "See the guide.", "See the guide once.");
    let told = poke(&alice);
    let items = warning_items(&told);
    assert_eq!(items.len(), 1, "one message for bob's two overlaps: {told}");
    assert_match(&told, r"- \[high\] bob \(workspace wt-b, branch b\): 2 changes to lines you are also changing: (docs/guide\.md, README\.md|README\.md, docs/guide\.md)\. \[ww\]\n");
    assert_match(&told, r"\n  · docs/guide\.md: .*\n  · README\.md: |\n  · README\.md: .*\n  · docs/guide\.md: ");
    assert_match(&told, r"\n  Do: agree with them who changes these lines \(or wait for their work to land\) before you edit them again\. Details: `mascc check --live`\.");
    assert!(notes(&sb, "alice").iter().all(|n| n.1), "each warning is marked delivered");
}

// ---------------------------------------------------------------- overrides

#[test]
fn overrides_signals_tier_moves_a_class_and_signals_delivery_still_decides_a_kind() {
    // signals.tier: stale reads interrupt.
    let sb = sandbox(Some(json!({"signals": {"tier": {"stale_read": "interrupt"}}})));
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    assert_match(&poke(&alice), r"You read lines 1–13 of it\. \[stale_read\]");
    let d = sb.json(&argv![cmd::POLICY, "show"], &sb.main);
    assert_eq!((d["signals"]["tier"]["stale_read"].as_str(), d["signals"]["tier"]["ww"].as_str(), d["signals"]["delivery"]["ww"].as_str()), (Some("interrupt"), Some("interrupt"), Some("tier")));
    // signals.delivery.<kind> wins over the tier: ww waits for the digest.
    let sb = sandbox(Some(json!({"signals": {"delivery": {"ww": "digest"}}})));
    let (alice, bob) = agents(&sb);
    alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    assert_eq!(poke(&alice), "");
    assert_match(&alice.commit("Twice").context, r"\[ww\]");
    // signals.tier.cross_workspace: digest: a read of another workspace comes with the digest.
    let sb = sandbox(Some(json!({"signals": {"tier": {"cross_workspace": "digest"}}})));
    let (alice, bob) = agents(&sb);
    bob.edit("src/util.py", "RATE = 3", "RATE = 4");
    let other = sb.wt("b").join("src/util.py");
    alice.call("Read", json!({"file_path": other.s()}), || {
        json!({"type": "text", "file": {"filePath": other.s(), "content": "RATE = 4\n", "numLines": 1, "startLine": 1, "totalLines": 1}})
    });
    let r = sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main);
    assert_ne!(r.code, 2, "{}", r.stderr);
    assert!(!poke(&alice).contains("Isolation broken: you accessed"));
    alice.edit("README.md", "# demo", "# Demo");
    assert_match(&alice.commit("Capitalize").context, r"Isolation broken: you accessed src/util\.py in workspace wt-b");
}

// ---------------------------------------------------------------- the ceiling

#[test]
fn ceiling_past_it_interruptions_wait_for_the_next_natural_break_and_one_line_says_so() {
    let sb = sandbox(Some(json!({"signals": {"budget": 1}})));
    let (alice, bob) = agents(&sb);
    alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.");
    alice.edit("README.md", "See the guide.", "See the guide twice.");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool once.");
    let first = poke(&alice);
    assert_eq!(warning_items(&first).len(), 1, "the first interruption: {first}");
    bob.edit("README.md", "See the guide.", "See the guide once.");
    let next = poke(&alice);
    assert_eq!(
        next,
        "[mascc] Warnings about parallel work in this repository:\n- 1 more warning held: this session's interruptions reached their ceiling (1 an hour, `signals.budget`). They come at your next commit or passing test run. See them: `mascc status --warnings`."
    );
    assert_eq!(poke(&alice), "", "said once while their number does not change");
    assert_match(&alice.commit("Twice").context, r"- \[high\] README\.md: bob .*\[ww\]");
}
