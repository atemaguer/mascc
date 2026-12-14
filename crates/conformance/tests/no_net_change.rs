//! Conformance: another work whose copy of a file is byte for byte the integration branch's has nothing there for anyone
//! to account for, whatever writes of it mascc recorded (it undid its change, or the branch has the same change).
//! spec/cli.md `mascc diff`, spec/hooks.md "Warning delivery", spec/policy.md "moot".
//!
//! What agents met in the field (2026-12): a write-write warning about a file, then `mascc diff --uncommitted <file>`
//! printing "(no difference from main)" for a work "committed, not landed". Two causes:
//! - the look compared the other copy with `git show <tip>:<file>`, whose output loses the file's last newline, so a
//!   copy equal to the branch's never compared equal: the work was listed, then its diff was empty;
//! - live warnings come from recorded writes, and a work's net change to a file can be none (an edit undone; a change
//!   the branch got too; before 2026-12-05, what a rebase brought in): the warning had nothing behind it.

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const GEOMETRY: &str = "def area(width, height):\n    return width * height\n\n\ndef perimeter(width, height):\n    return 2 * (width + height)\n";
const README: &str = "# demo\n\nSee the guide.\n";

/// alice (wt-a) commits a README change, and changes src/geometry.py's `area`, then undoes it: her work wrote the file
/// but her copy is main's. `tiers`: the tiers of delivery are on (the moot ones are only recorded).
fn undone(tiers: bool) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&[("README.md", README), ("src/geometry.py", GEOMETRY)]).workspaces(&["a", "b"]).env(env::SYNC, "advise"));
    if tiers {
        sb.unset_env(env::TEST_TIERS);
    }
    // Lines, not symbols: the warning is the file-level one the agents got ("is also changing the same file").
    local_policy(&sb, &json!({"warn": {"relevance": "lines"}}));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    alice.start();
    alice.edit("README.md", "See the guide.", "See the guide first.");
    alice.commit("README first");
    alice.edit("src/geometry.py", "return width * height", "return height * width");
    alice.edit("src/geometry.py", "return height * width", "return width * height");
    assert_eq!(sb.read_file(sb.wt("a"), "src/geometry.py"), GEOMETRY);
    sb
}

fn bob(sb: &Sandbox) -> ClaudeAgent<'_> {
    let bob = ClaudeAgent::new(sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    bob.start();
    bob
}

/// A call that reads nothing of interest: it takes the next delivery.
fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).pre.context
}

#[track_caller]
fn assert_match(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "/{pattern}/ does not match:\n{text}");
}

/// A session's warnings: (kind, delivered, superseded).
fn notes(sb: &Sandbox, session: &str) -> Vec<(String, bool, Option<String>)> {
    sb.sql("SELECT kind, delivered_at, json_extract(detail_json, '$.superseded') AS s FROM notification WHERE recipient_session = ? ORDER BY id", &[json!(session)])
        .into_iter()
        .map(|n| (n["kind"].as_str().unwrap_or_default().to_string(), !n["delivered_at"].is_null(), n["s"].as_str().map(str::to_string)))
        .collect()
}

#[test]
fn diff_says_in_words_that_their_copy_equals_the_integration_branch() {
    let sb = undone(false);
    let bob = bob(&sb);
    bob.edit("src/geometry.py", "return 2 * (width + height)", "return 2 * width + 2 * height");
    let out = sb.mascc(&argv![cmd::PEEK, "src/geometry.py"], sb.wt("b"));
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(!out.stdout.contains("no difference"), "{}", out.stdout);
    assert_match(
        &out.stdout,
        r"^src/geometry\.py: no other work has a change to it that is not landed\.\n\nwt-a \(alice, branch a\): committed, not landed; [^\n]*\ntheir copy of src/geometry\.py equals main: nothing to account for\n$",
    );
    // --json: alice is with the equal ones, not with the changes.
    let j: Value = serde_json::from_str(&sb.mascc(&argv![cmd::PEEK, "src/geometry.py", "--json"], sb.wt("b")).stdout).unwrap();
    assert_eq!(j["peers"], json!([]));
    assert_eq!(j["equal"].as_array().map(Vec::len), Some(1), "{j}");
    assert_eq!((j["equal"][0]["work"]["branch"].as_str(), j["equal"][0]["against"].as_str()), (Some("a"), Some("main")));
    // Looking at a copy equal to main reads nothing of alice's: no dirty read is recorded.
    let peeks = sb.sql("SELECT a.id FROM access a WHERE a.mode = 'peek'", &[]);
    assert!(peeks.is_empty(), "{peeks:?}");
    // Once she changes it again, it is a change.
    ClaudeAgent::new(&sb, "alice", sb.wt("a")).edit("src/geometry.py", "return width * height", "return height * width");
    let out = sb.mascc(&argv![cmd::PEEK, "src/geometry.py"], sb.wt("b"));
    assert_match(&out.stdout, r"^src/geometry\.py: 1 other work changes it, not landed yet\. Diffs against main\.\n(?s:.*)\n-    return width \* height\n\+    return height \* width\n");
}

#[test]
fn diff_a_copy_with_the_same_change_as_the_integration_branch() {
    // alice's change is real, and main got the very same one by another way: her copy is main's.
    let sb = undone(false);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    alice.edit("src/geometry.py", "def area(width, height):", "def area(width, height, unit=1):");
    std::fs::write(sb.main.join("src/geometry.py"), sb.read_file(sb.wt("a"), "src/geometry.py")).unwrap();
    git(&sb.main, &["commit", "-qam", "area takes a unit"]);
    let out = sb.mascc(&argv![cmd::PEEK, "src/geometry.py"], sb.wt("b"));
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_match(&out.stdout, r"wt-a \(alice, branch a\): uncommitted; [^\n]*\ntheir copy of src/geometry\.py equals main: nothing to account for\n$");
}

#[test]
fn a_warning_about_a_copy_equal_to_the_integration_branch_is_moot_never_delivered() {
    let sb = undone(true);
    let bob = bob(&sb);
    let told = bob.edit("src/geometry.py", "return 2 * (width + height)", "return 2 * width + 2 * height").context + &poke(&bob);
    assert!(!told.contains("alice"), "alice has no change to the file:\n{told}");
    // Queued from her recorded writes, then marked superseded when it would have been delivered.
    let ns = notes(&sb, "bob");
    assert!(ns.iter().any(|n| n.0 == "ww" && n.2.as_deref() == Some("moot: no change")), "{ns:?}");
    assert!(!sb.mascc(&argv![cmd::STATUS, "--warnings", "--verbose"], sb.wt("b")).stdout.contains("alice"), "not even on request");
}

#[test]
fn the_same_warning_with_a_change_behind_it_is_delivered() {
    // The control: alice's change stays, and bob is told at his next tool call.
    let sb = undone(true);
    ClaudeAgent::new(&sb, "alice", sb.wt("a")).edit("src/geometry.py", "return width * height", "return height * width");
    let bob = bob(&sb);
    let told = bob.edit("src/geometry.py", "return 2 * (width + height)", "return 2 * width + 2 * height").context + &poke(&bob);
    assert_match(&told, r"src/geometry\.py: alice \(workspace wt-a, branch a\) is also changing .*\[ww\]");
    let ns = notes(&sb, "bob");
    assert!(ns.iter().all(|n| n.2.is_none()), "{ns:?}");
}
