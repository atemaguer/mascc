//! Conformance: maximal landable sets (landing.scope: "maximal", the default). The landing check
//! lands the largest closed, valid set of checkpoints whose candidate passes the checks. Dependence is decided by git
//! (does it apply without the held ones?) and by the read-set rule (does it use an interface only a held one has?), not
//! by shared files or names, so more of a blocked branch lands than under "selective" (isolation has selective on its own).

use std::path::Path;

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n"),
    ("src/util.py", "from app import foo\n"),
    ("README.md", "# demo\n"),
];

fn commit(wt: &Path, msg: &str, body: &[&str]) {
    git(wt, &["add", "-A"]);
    let mut args = vec!["commit", "-q", "-m", msg];
    for b in body {
        args.extend(["-m", b]);
    }
    git(wt, &args);
}

fn policy(sb: &Sandbox, landing: Value, rules: Option<Value>) {
    let mut p = json!({ "landing": landing });
    if let Some(r) = rules {
        p["rules"] = r;
    }
    local_policy(sb, &p);
}

/// One result of `land --json`.
struct Land {
    result: String,
    reason: String,
    held: Vec<Value>,
}

fn land(sb: &Sandbox, cwd: &Path) -> (i32, Land) {
    let out = sb.mascc(&argv![cmd::LAND, "--json"], cwd);
    assert!(
        [land::exit::LANDED, land::exit::REJECTED, land::exit::DEFERRED, land::exit::PARTIAL].contains(&out.code),
        "exit {}: {}",
        out.code,
        out.stderr
    );
    let j: Value = serde_json::from_str(&out.stdout).unwrap_or_else(|_| panic!("no JSON: {}", out.stdout));
    let r = &j["results"][0];
    (
        out.code,
        Land {
            result: r["result"].as_str().unwrap_or_default().to_string(),
            reason: r["reason"].as_str().unwrap_or_default().to_string(),
            held: r["held"].as_array().cloned().unwrap_or_default(),
        },
    )
}

fn subjects(r: &Land) -> Vec<String> {
    r.held.iter().map(|h| h["subject"].as_str().unwrap_or_default().to_string()).collect()
}

fn why(r: &Land, i: usize) -> String {
    r.held[i]["why"].as_str().unwrap_or_default().to_string()
}

fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    (ClaudeAgent::new(sb, "alice", sb.wt("a")), ClaudeAgent::new(sb, "bob", sb.wt("b")))
}

/// bob changes RATE and lands: whichever of alice's checkpoints also changes RATE is a ww conflict.
fn bob_changes_rate(sb: &Sandbox) {
    agents(sb).1.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit(&sb.wt("b"), "bob rate", &[]);
    assert_eq!(land(sb, &sb.wt("b")).1.result, land::LANDED);
}

fn matches(re: &str, text: &str) -> bool {
    Regex::new(re).unwrap().is_match(text)
}

// TS: 'a checkpoint in the same file as a held one, on other lines, lands (selective holds it)'
#[test]
fn a_checkpoint_in_the_same_file_as_a_held_one_on_other_lines_lands_selective_holds_it() {
    for scope in ["selective", "maximal"] {
        let sb = Sandbox::with(RepoOptions::new().files(FILES));
        policy(&sb, json!({ "scope": scope }), None);
        let (alice, _) = agents(&sb);
        alice.edit("src/app.py", "RATE = 3", "RATE = 5");
        commit(&sb.wt("a"), "c1 rate", &[]);
        alice.edit("src/app.py", "return a * RATE\n", "return a * RATE\n\n\ndef bar(b):\n    return b + 1\n");
        commit(&sb.wt("a"), "c2 bar", &[]);
        bob_changes_rate(&sb);
        let (code, res) = land(&sb, &sb.wt("a"));
        if scope == "selective" {
            assert_eq!(code, land::exit::REJECTED, "selective: c2 shares app.py with c1, so both are held and nothing lands");
        } else {
            assert_eq!(code, land::exit::PARTIAL, "{}", res.reason);
            assert_eq!(subjects(&res), ["c1 rate"]);
            assert!(matches(r"RATE = 4[\s\S]*def bar\(b\)", &sb.read_file(&sb.main, "src/app.py")), "bob's RATE and alice's bar");
        }
    }
}

// TS: 'a checkpoint using a signature only a held checkpoint has is held, named by the line'
#[test]
fn a_checkpoint_using_a_signature_only_a_held_checkpoint_has_is_held_named_by_the_line() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "scope": "maximal" }), None);
    let (alice, _) = agents(&sb);
    alice.write("docs/notes.md", "notes\n");
    commit(&sb.wt("a"), "c0 notes", &[]);
    alice.edit("src/app.py", "RATE = 3\n\n\ndef foo(a):", "RATE = 5\n\n\ndef foo(a, factor):");
    commit(&sb.wt("a"), "c1 rate + foo signature", &[]);
    alice.edit("src/util.py", "from app import foo\n", "from app import foo\n\n\ndef twice(x):\n    return foo(x, 2)\n");
    commit(&sb.wt("a"), "c2 caller", &[]);
    bob_changes_rate(&sb);
    let (code, res) = land(&sb, &sb.wt("a"));
    assert_eq!(code, land::exit::PARTIAL, "{}", res.reason);
    assert_eq!(subjects(&res), ["c1 rate + foo signature", "c2 caller"]);
    let w = why(&res, 1);
    assert!(matches(r"`return foo\(x, 2\)` \(src/util\.py\) uses foo as `def foo\(a, factor\)`", &w), "{w}");
    assert!(sb.main.join("docs/notes.md").exists(), "c0 landed");
}

// TS: 'a caller of a function whose body (not signature) a held checkpoint changed lands (selective holds it)'
#[test]
fn a_caller_of_a_function_whose_body_not_signature_a_held_checkpoint_changed_lands_selective_holds_it() {
    for scope in ["selective", "maximal"] {
        let sb = Sandbox::with(RepoOptions::new().files(FILES));
        policy(&sb, json!({ "scope": scope }), None);
        let (alice, _) = agents(&sb);
        alice.edit("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE", "RATE = 5\n\n\ndef foo(a):\n    return a * RATE + 1");
        commit(&sb.wt("a"), "c1 rate + foo body", &[]);
        alice.edit("src/util.py", "from app import foo\n", "from app import foo\n\n\ndef twice(x):\n    return foo(x) * 2\n");
        commit(&sb.wt("a"), "c2 caller", &[]);
        bob_changes_rate(&sb);
        let (code, res) = land(&sb, &sb.wt("a"));
        if scope == "selective" {
            assert_eq!(code, land::exit::REJECTED, "selective: c2 uses foo, which c1 modifies");
        } else {
            assert_eq!(code, land::exit::PARTIAL, "{}", res.reason);
            assert_eq!(subjects(&res), ["c1 rate + foo body"]);
        }
    }
}

// TS: 'group inference: a kept checkpoint that fails the checks without its held successor is held with it'
#[test]
fn group_inference_a_kept_checkpoint_that_fails_the_checks_without_its_held_successor_is_held_with_it() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    // Only the check sees that c1 needs c2 (c2 doesn't change c1's lines, nor anything c1 uses).
    policy(&sb, json!({ "scope": "maximal", "checks": ["! grep -q TODO README.md || test -f DONE"] }), None);
    let (alice, _) = agents(&sb);
    alice.write("docs/notes.md", "notes\n");
    commit(&sb.wt("a"), "c0 notes", &[]);
    alice.edit("README.md", "# demo", "# demo TODO");
    commit(&sb.wt("a"), "c1 readme todo", &[]);
    alice.write("DONE", "done\n");
    alice.edit("src/app.py", "RATE = 3", "RATE = 5");
    commit(&sb.wt("a"), "c2 rate + done", &[]);
    bob_changes_rate(&sb);
    let (code, res) = land(&sb, &sb.wt("a"));
    assert_eq!(code, land::exit::PARTIAL, "{}", res.reason);
    assert_eq!(subjects(&res), ["c1 readme todo", "c2 rate + done"]);
    let w = why(&res, 0);
    assert!(matches(r"check failed: ! grep -q TODO README\.md .*grouped with it \(inferred\)", &w), "{w}");
    assert_eq!(sb.read_file(&sb.main, "README.md"), "# demo\n");
    assert!(sb.main.join("docs/notes.md").exists());
}

// TS: 'a declared group (Mascc-Group trailer) is held as a whole'
#[test]
fn a_declared_group_mascc_group_trailer_is_held_as_a_whole() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "scope": "maximal" }), None);
    let (alice, _) = agents(&sb);
    alice.write("docs/notes.md", "notes\n");
    commit(&sb.wt("a"), "c0 notes", &[]);
    alice.edit("README.md", "# demo", "# demo, by alice");
    commit(&sb.wt("a"), "c1 readme", &["Mascc-Group: rate-change"]);
    alice.edit("src/app.py", "RATE = 3", "RATE = 5");
    commit(&sb.wt("a"), "c2 rate", &["Mascc-Group: rate-change"]);
    bob_changes_rate(&sb);
    let (code, res) = land(&sb, &sb.wt("a"));
    assert_eq!(code, land::exit::PARTIAL, "{}", res.reason);
    assert_eq!(subjects(&res), ["c1 readme", "c2 rate"]);
    let w = why(&res, 0);
    assert!(matches(r"in group rate-change, with a held checkpoint", &w), "{w}");
}

// TS: 'with the read-set rule: a signature change over a caller another agent landed is held (interface-write rule)'
#[test]
fn with_the_read_set_rule_a_signature_change_over_a_caller_another_agent_landed_is_held_interface_write_rule() {
    // Found by the sweep: on a cherry-picked candidate the dual rule saw no concurrent work, and per checkpoint it didn't
    // run at all, so the signature change landed and broke main.
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    // write_skew's outgoing direction would hold c2 first (from the findings); this test is about the read-set rule per checkpoint.
    policy(&sb, json!({ "scope": "maximal", "reads": "read-set" }), Some(json!({ "write_skew": ["error", { "direction": "incoming" }] })));
    let (alice, bob) = agents(&sb);
    bob.edit("src/app.py", "RATE = 3", "RATE = 4");
    bob.edit("src/util.py", "from app import foo\n", "from app import foo\n\n\ndef twice(x):\n    return foo(foo(x))\n");
    commit(&sb.wt("b"), "bob: rate, and a caller of foo", &[]);
    assert_eq!(land(&sb, &sb.wt("b")).1.result, land::LANDED);
    // alice, from the old snapshot:
    alice.write("docs/notes.md", "notes\n");
    commit(&sb.wt("a"), "c0 notes", &[]);
    alice.edit("src/app.py", "RATE = 3", "RATE = 5");
    commit(&sb.wt("a"), "c1 rate", &[]);
    alice.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    commit(&sb.wt("a"), "c2 foo signature", &[]);
    let (code, res) = land(&sb, &sb.wt("a"));
    assert_eq!(code, land::exit::PARTIAL, "{}", res.reason);
    assert_eq!(subjects(&res), ["c1 rate", "c2 foo signature"]);
    let w = why(&res, 1);
    assert!(
        matches(r"changes foo to `def foo\(a, factor\)`, but `return foo\(foo\(x\)\)` \(src/util\.py\), landed concurrently, uses `def foo\(a\)`", &w),
        "{w}"
    );
    assert!(matches(r"def foo\(a\):", &sb.read_file(&sb.main, "src/app.py")), "main keeps the signature its callers use");
}

// TS: 'a textual conflict holds only the checkpoints that do not apply'
#[test]
fn a_textual_conflict_holds_only_the_checkpoints_that_do_not_apply() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "scope": "maximal", "validate": false }), None);
    let (alice, _) = agents(&sb);
    alice.edit("src/app.py", "RATE = 3", "RATE = 5");
    commit(&sb.wt("a"), "c1 rate", &[]);
    alice.write("docs/notes.md", "notes\n");
    commit(&sb.wt("a"), "c2 notes", &[]);
    bob_changes_rate(&sb);
    let (code, res) = land(&sb, &sb.wt("a"));
    assert_eq!(code, land::exit::PARTIAL, "{}", res.reason);
    assert_eq!(subjects(&res), ["c1 rate"]);
    let w = why(&res, 0);
    assert!(matches(r"doesn't apply to the target", &w), "{w}");
}

/// bob changes README.md's heading and lands: whichever of alice's checkpoints also changes it is a ww conflict.
fn bob_changes_readme(sb: &Sandbox) {
    agents(sb).1.edit("README.md", "# demo", "# demo, by bob");
    commit(&sb.wt("b"), "bob readme", &[]);
    assert_eq!(land(sb, &sb.wt("b")).1.result, land::LANDED);
}

// Seen in use: one checkpoint removed a function, a later one updated its caller, and the later one was held (a
// write-write overlap elsewhere). The landed subset broke main where the whole branch was fine. A checkpoint that a
// held later checkpoint completes (it changes the lines that use what the earlier one removed or changed) is held
// with it; the rest still lands.
#[test]
fn a_checkpoint_a_held_later_checkpoint_completes_is_held_with_it() {
    for scope in ["selective", "maximal"] {
        let sb = Sandbox::with(RepoOptions::new().files(FILES));
        policy(&sb, json!({ "scope": scope }), None);
        let (alice, _) = agents(&sb);
        alice.write("docs/notes.md", "notes\n");
        commit(&sb.wt("a"), "c0 notes", &[]);
        alice.edit("src/app.py", "\n\ndef foo(a):\n    return a * RATE\n", "");
        commit(&sb.wt("a"), "c1 remove foo", &[]);
        alice.write("src/util.py", "X = 1\n");
        alice.edit("README.md", "# demo", "# demo, by alice");
        commit(&sb.wt("a"), "c2 drop the import + readme", &[]);
        bob_changes_readme(&sb);
        let (code, res) = land(&sb, &sb.wt("a"));
        assert_eq!(code, land::exit::PARTIAL, "{scope}: {}", res.reason);
        assert_eq!(subjects(&res), ["c1 remove foo", "c2 drop the import + readme"], "{scope}");
        let w = why(&res, 0);
        assert!(matches(r"^completed by held [0-9a-f]{7} \(it changes the uses of foo\)$", &w), "{scope}: {w}");
        assert!(sb.main.join("docs/notes.md").exists(), "{scope}");
        assert!(sb.read_file(&sb.main, "src/app.py").contains("def foo"), "{scope}: main keeps foo while its caller does");
    }
}

// A delivery branch seen in use: the landed checkpoints relied on the held ones in a way no rule sees (a file a script
// needs), so the subset failed the landing's check where the whole branch passes. The landing says so and offers the
// whole branch (wholeBranch: what holds it back), instead of a plain rejection for a failing check.
#[test]
fn a_subset_that_fails_its_check_where_the_whole_branch_passes_offers_the_whole_branch() {
    // The overlap that holds c0 is on lines both changed: merged with main, the whole branch conflicts there, and the
    // branch as it is passes the check.
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "scope": "maximal", "checks": ["test ! -f run.sh || test -f lib/helper.sh"] }), None);
    let (alice, _) = agents(&sb);
    alice.write("lib/helper.sh", "echo help\n");
    alice.edit("README.md", "# demo", "# demo, by alice");
    commit(&sb.wt("a"), "c0 helper + readme", &[]);
    alice.write("run.sh", ". lib/helper.sh\n");
    commit(&sb.wt("a"), "c1 run.sh", &[]);
    bob_changes_readme(&sb);
    let out = sb.mascc(&argv![cmd::LAND, "--json"], sb.wt("a"));
    assert_eq!(out.code, land::exit::REJECTED, "{}", out.stdout);
    let j: Value = serde_json::from_str(&out.stdout).unwrap();
    let r = &j["results"][0];
    let reason = r["reason"].as_str().unwrap_or_default();
    assert!(matches(r"^the 1 checkpoint that could land without the held one fails on main: check failed: .*; the whole branch passes it, as the branch has it \(merged with main, it conflicts in README\.md\): land it whole", reason), "{reason}");
    assert!(matches(r"the whole branch passes it", r["summary"].as_str().unwrap()), "{}", r["summary"]);
    assert_eq!(r["wholeBranch"]["passes"], json!(true), "{}", r);
    let held: Vec<&str> = r["wholeBranch"]["heldBy"].as_array().unwrap().iter().map(|h| h["subject"].as_str().unwrap()).collect();
    assert_eq!(held, ["c0 helper + readme"], "{}", r);
    assert!(!sb.main.join("run.sh").exists(), "nothing landed");
}
