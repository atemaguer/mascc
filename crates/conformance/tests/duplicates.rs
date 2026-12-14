//! Conformance: duplicate work (spec/findings.md `duplicate`, spec/hooks.md "Warning delivery"). Two open works that
//! define the same new names (same language, same signature, in neither's starting code, not tests), or add the same
//! ten new lines, are each told about the other, once per pair: at the next tool call when the names are in the same
//! file (before either landed), else at the next natural break. An identical edit in the same place adds a sentence to
//! the pair's `ww`. The exclusions are the false positives a measurement on recorded stores found:
//! methods of one API in other layers (signatures differ), SDKs in other languages, templates copied from main, tests.
//!
//! These run with the tiers on (`MASCC_TEST_TIERS` unset), as tests/tiers.rs does.

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const ACCESS: &str = "pub struct Grant {\n    pub channel: String,\n    pub verbs: Vec<String>,\n}\n\npub fn explain(g: &Grant) -> String {\n    g.channel.clone()\n}\n";
const HARNESS: &str = "pub fn on_both(f: impl Fn(&Board)) {\n    f(&memory());\n    f(&sqlite());\n}\n";
const README: &str = "# demo\n\nSee the guide.\n";
const APP: &str = "def connect(cfg):\n    return cfg[\"port\"]\n";
const DEFAULTS: &str = "pub fn defaults() -> Limits {\n    Limits {\n        debounce_ms: 3_000,\n    }\n}\n";

/// The known case (docs/examples/two-agents-coordinate.md): `grant_id` with the same FNV body, written by both.
const GRANT_ID: &str = "pub fn grant_id(g: &Grant) -> String {\n    let mut h: u64 = 0xcbf2_9ce4_8422_2325;\n    for b in g.channel.bytes() {\n        h ^= b as u64;\n        h = h.wrapping_mul(0x0000_0100_0000_01b3);\n    }\n    format!(\"{h:016x}\")\n}\n";

fn sandbox() -> Sandbox {
    let sb = Sandbox::with(
        RepoOptions::new()
            .files(&[
                ("crates/board/core/src/access.rs", ACCESS),
                ("crates/board/core/tests/harness.rs", HARNESS),
                ("crates/board/core/src/limits.rs", DEFAULTS),
                ("README.md", README),
                ("app.py", APP),
            ])
            .env(env::SYNC, "advise"),
    );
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

/// A call that reads nothing of interest: it takes the next delivery.
fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).pre.context
}

fn assert_match(text: &str, pattern: &str) {
    assert!(Regex::new(pattern).unwrap().is_match(text), "/{pattern}/ in:\n{text}");
}

/// The `duplicate` notifications queued for a session: (message, detail).
fn dups(sb: &Sandbox, session: &str) -> Vec<(String, Value)> {
    sb.sql("SELECT message, detail_json FROM notification WHERE recipient_session = ? AND kind = 'duplicate' ORDER BY id", &[json!(session)])
        .into_iter()
        .map(|n| (n["message"].as_str().unwrap_or_default().to_string(), serde_json::from_str(n["detail_json"].as_str().unwrap_or("null")).unwrap_or(Value::Null)))
        .collect()
}

/// Add `text` after the struct `Grant` of access.rs: what the call was told.
fn add_to_access(a: &ClaudeAgent, text: &str) -> String {
    a.edit("crates/board/core/src/access.rs", "    pub verbs: Vec<String>,\n}\n", &format!("    pub verbs: Vec<String>,\n}}\n\n{text}")).context
}

// ---------------------------------------------------------------- 1. the same new name

#[test]
fn the_known_case_grant_id_written_by_both_in_access_rs_is_told_to_both_at_once() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    add_to_access(&bob, GRANT_ID);
    poke(&bob);
    let to_alice = add_to_access(&alice, GRANT_ID) + &poke(&alice);
    assert_match(
        &to_alice,
        r"- \[high\] crates/board/core/src/access\.rs: bob \(workspace wt-b, branch b\) also defines `grant_id` with the same signature in their uncommitted work, in the same file; neither of you started with it\. One of you can use the other's: agree with them who keeps it\. \[duplicate\]",
    );
    // The ww both get says the edit is the same: one of them can drop it.
    assert_match(&to_alice, r"Your new lines are identical to their lines L3-13; one of you can drop them\.");
    let to_bob = poke(&bob);
    assert_match(&to_bob, r"- \[high\] crates/board/core/src/access\.rs: alice \(workspace wt-a, branch a\) also defines `grant_id` .*\[duplicate\]");
    assert_match(&to_bob, r"Their new lines are identical to your lines L3-13; one of you can drop them\.");
    let d = &dups(&sb, "alice")[0].1;
    assert_eq!((d["duplicate"].as_str(), d["same_file"].as_bool(), d["names"].clone()), (Some("names"), Some(true), json!(["grant_id"])));
    // Once per pair: another write of the same names says nothing new.
    alice.edit("crates/board/core/src/access.rs", "    format!(\"{h:016x}\")\n", "    format!(\"{h:016x}\") // hex\n");
    assert!(!poke(&alice).contains("[duplicate]"));
    assert_eq!(dups(&sb, "alice").len(), 1);
}

#[test]
fn the_same_names_in_other_files_wait_for_the_digest_and_are_one_finding_per_pair() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    let kinds = "pub const CHANNEL_CREATED: &str = \"mascc.board.channel.created.v1\";\npub const CHANNEL_ARCHIVED: &str = \"mascc.board.channel.archived.v1\";\npub const ITEM_POSTED: &str = \"mascc.board.item.posted.v1\";\n";
    bob.write("crates/board/core/src/events.rs", kinds);
    alice.write("crates/conformance/src/board_kinds.rs", kinds);
    assert!(!poke(&alice).contains("[duplicate]"), "other files: not at the next call");
    let told = alice.commit("event kinds").context;
    assert_match(
        &told,
        r"- \[medium\] crates/conformance/src/board_kinds\.rs: bob \(workspace wt-b, branch b\) also defines `CHANNEL_ARCHIVED`, `CHANNEL_CREATED` and `ITEM_POSTED` with the same signatures in their uncommitted work, in crates/board/core/src/events\.rs; .*\[duplicate\]",
    );
    assert_eq!(dups(&sb, "alice").len(), 1, "one finding for the pair, not one per name");
    assert_eq!(dups(&sb, "bob").len(), 1);
}

#[test]
fn not_a_duplicate_methods_of_one_api_in_other_layers_have_other_signatures() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    bob.write("crates/board/core/src/tasks.rs", "impl Board {\n    pub fn claim_task(&self, id: &str, by: &str) -> Result<Task> {\n        todo!()\n    }\n}\n");
    alice.write("crates/board/server/src/tasks.rs", "impl Service {\n    async fn claim_task(&self, req: Request<ClaimTask>) -> Result<Response<Task>, Status> {\n        todo!()\n    }\n}\n");
    alice.commit("server");
    bob.commit("core");
    assert!(dups(&sb, "alice").is_empty() && dups(&sb, "bob").is_empty());
}

#[test]
fn not_a_duplicate_an_sdk_in_another_language() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    add_to_access(&bob, GRANT_ID);
    alice.write("sdk/python/mascc/board.py", "def grant_id(g):\n    h = 0xcbf29ce484222325\n    return format(h, '016x')\n");
    alice.commit("sdk");
    assert!(dups(&sb, "alice").is_empty() && dups(&sb, "bob").is_empty());
}

#[test]
fn not_a_duplicate_a_template_from_main_copied_by_both() {
    // `on_both` is in main's tests/harness.rs: both copying it into a new file is no duplicate of each other's.
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    let copy = format!("use super::*;\n\n{HARNESS}");
    bob.write("crates/board/core/src/fx.rs", &copy);
    alice.write("crates/board/server/src/fx.rs", &copy);
    alice.commit("fx");
    assert!(dups(&sb, "alice").is_empty() && dups(&sb, "bob").is_empty());
}

#[test]
fn not_a_duplicate_tests_both_suites_have() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    let test = "#[test]\nfn hops_are_inferred_from_the_authors_newest_wake() {\n    assert!(true);\n}\n";
    bob.write("crates/board/core/src/inbox.rs", &format!("pub fn inbox() {{}}\n\n{test}"));
    alice.write("crates/board/core/tests/inbox.rs", test);
    alice.commit("tests");
    assert!(dups(&sb, "alice").is_empty() && dups(&sb, "bob").is_empty());
}

// ---------------------------------------------------------------- 2. new shared lines

fn limits(n: usize) -> String {
    let fields = ["debounce_ms: 3_000,", "max_hops: 4,", "wakes_per_actor_hour: 20,", "wakes_per_channel_hour: 60,", "max_item_bytes: 65_536,", "max_thread_items: 1_000,", "quiet_after_ms: 30_000,", "max_mentions: 16,", "digest_every_ms: 600_000,", "max_labels: 32,", "max_waiters: 128,", "retry_after_ms: 2_500,"];
    fields[..n].iter().map(|f| format!("        {f} // the inbox's default\n")).collect()
}

#[test]
fn ten_new_lines_both_added_are_a_duplicate_told_at_the_digest() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    bob.write("crates/board/core/src/inbox/limits.rs", &format!("fn inbox_limits() -> Limits {{\n    Limits {{\n{}    }}\n}}\n", limits(12)));
    alice.write("crates/board/server/src/serve.rs", &format!("fn server_limits() -> Limits {{\n    Limits {{\n{}    }}\n}}\n", limits(12)));
    assert!(!poke(&alice).contains("[duplicate]"));
    let told = alice.commit("limits").context;
    assert_match(&told, r"- \[medium\] crates/board/server/src/serve\.rs: bob \(workspace wt-b, branch b\) added the same 12 new lines as you in their uncommitted work, in crates/board/core/src/inbox/limits\.rs \(such as `[^`]+`\); .*\[duplicate\]");
    assert_eq!(dups(&sb, "bob").len(), 1);
}

#[test]
fn nine_new_shared_lines_are_not_enough() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    bob.write("crates/board/core/src/inbox/limits.rs", &format!("fn inbox_limits() -> Limits {{\n    Limits {{\n{}    }}\n}}\n", limits(9)));
    alice.write("crates/board/server/src/serve.rs", &format!("fn server_limits() -> Limits {{\n    Limits {{\n{}    }}\n}}\n", limits(9)));
    alice.commit("limits");
    assert!(dups(&sb, "alice").is_empty());
}

#[test]
fn not_a_duplicate_lines_main_already_has() {
    let base = format!("pub fn main_limits() -> Limits {{\n    Limits {{\n{}    }}\n}}\n", limits(12));
    let sb = Sandbox::with(RepoOptions::new().files(&[("crates/board/core/src/defaults.rs", base.as_str()), ("README.md", README)]).env(env::SYNC, "advise"));
    sb.unset_env(env::TEST_TIERS);
    let (alice, bob) = agents(&sb);
    bob.write("crates/board/core/src/inbox/limits.rs", &format!("fn inbox_limits() -> Limits {{\n    Limits {{\n{}    }}\n}}\n", limits(12)));
    alice.write("crates/board/server/src/serve.rs", &format!("fn server_limits() -> Limits {{\n    Limits {{\n{}    }}\n}}\n", limits(12)));
    alice.commit("limits");
    assert!(dups(&sb, "alice").is_empty() && dups(&sb, "bob").is_empty());
}

// ---------------------------------------------------------------- 3. identical edits, and the policy

#[test]
fn an_identical_edit_in_a_parsed_file_says_so_in_the_ww() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    let new = "def connect(cfg):\n    return cfg[\"port\"]\n\n\ndef connect_url(cfg):\n    return \"tcp://\" + cfg[\"host\"] + \":\" + str(cfg[\"port\"])\n";
    bob.edit("app.py", APP, new);
    let told = alice.edit("app.py", APP, new).context + &poke(&alice);
    assert_match(&told, r"app\.py: bob .*\[ww\]");
    assert_match(&told, r"Your new lines are identical to their lines L\d+(-\d+)?; one of you can drop them\.");
    assert_match(&told, r"also defines `connect_url` with the same signature in their uncommitted work, in the same file.*\[duplicate\]");
}

#[test]
fn different_edits_of_the_same_lines_are_a_ww_without_the_sentence() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    bob.edit("README.md", "See the guide.", "See the guide, then run the tests with the fast flag.\nAsk in the channel if a test fails twice.");
    let told = alice.edit("README.md", "See the guide.", "See the guide, then run the tests with the slow flag.\nAsk in the channel if a test fails once.").context + &poke(&alice);
    assert_match(&told, r"README\.md: bob .*\[ww\]");
    assert!(!told.contains("identical"), "{told}");
    assert!(dups(&sb, "alice").is_empty());
}

#[test]
fn the_policy_moves_duplicates_to_another_tier() {
    let sb = sandbox();
    mascc_conformance::anomaly_kit::local_policy(&sb, &json!({"version": 1, "signals": {"delivery": {"duplicate": "silent"}}}));
    let (alice, bob) = agents(&sb);
    add_to_access(&bob, GRANT_ID);
    let told = add_to_access(&alice, GRANT_ID) + &poke(&alice);
    assert!(!told.contains("[duplicate]"), "{told}");
    assert!(!alice.commit("grant id").context.contains("[duplicate]"));
    assert_eq!(dups(&sb, "alice").len(), 1, "recorded");
    let shown = sb.mascc(&argv![cmd::STATUS, "--warnings", "--verbose"], sb.wt("a"));
    assert_match(&shown.stdout, r"\(silent\) - \[high\] crates/board/core/src/access\.rs: bob .* also defines `grant_id`");
}
