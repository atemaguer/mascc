//! Conformance: what the policy's isolation settings change, through `land`, `check` and `history`.
//! - The isolation preset and `rules`: write skew rejected (serializable, the default) or reported at "warn" (snapshot).
//! - landing.scope: "selective": a blocked branch lands the checkpoints no blocking finding implicates.
//! - landing.reads: "read-committed": each read validated from the base it was made at; a warning about a peer's
//!   uncommitted change is a read (dirty_read); and `history --reads read-committed`.

use mascc_conformance::anomaly_kit::{findings, land_ok, local_policy, only, Finding};
use mascc_conformance::scenario::{commit_all, land, LandResult, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Map, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n\n\ndef bar():\n    return foo(1) + foo(2)\n"),
    ("src/util.py", "from app import foo\n\n\ndef triple(x):\n    return foo(x) * 3\n"),
];

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap()
}

fn arr(v: &[Value]) -> Value {
    Value::Array(v.to_vec())
}

// ---------------------------------------------------------------- isolation presets

const SKEW_FILES: &[(&str, &str)] = &[
    ("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n"),
    ("src/util.py", "from app import foo\n\n\ndef triple(x):\n    return foo(x) * 3\n"),
];

fn manual() -> Value {
    policy_json(&[(policy::BOUNDARIES, json!("manual")), (policy::LANDING_MODE, json!("manual")), (policy::SYNC, json!("off"))])
}

struct Skew {
    sb: Sandbox,
    alice: LandResult,
    check: Vec<Finding>,
    /// `mascc land --dry-run` as text, before alice's landing (only with [`skew_shown`]).
    shown: String,
}

/// bob changes foo's signature (and its call in util) and lands; alice adds a new call of foo, the old way, in a new file.
fn skew(extra: Value) -> Skew {
    skew_with(extra, false)
}

/// [`skew`], with what `mascc land --dry-run` prints for alice before she lands.
fn skew_shown(extra: Value) -> Skew {
    skew_with(extra, true)
}

fn skew_with(extra: Value, show: bool) -> Skew {
    let mut p = manual();
    if let (Value::Object(o), Value::Object(x)) = (&mut p, extra) {
        o.extend(x);
    }
    let sb = Sandbox::with(RepoOptions::new().files(SKEW_FILES).policy(p));
    let mut shown = String::new();
    let (alice_r, check) = {
        let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
        let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
        alice.write("src/more.py", "from app import foo\n\n\ndef sextuple(x):\n    return foo(foo(x)) * 3\n");
        commit_all(sb.wt("a"), "alice: sextuple");
        bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
        bob.edit("src/util.py", "return foo(x) * 3", "return foo(x, 1) * 3");
        commit_all(sb.wt("b"), "bob: foo takes a factor");
        land_ok(&sb, sb.wt("b"), &["--target", "main"]);
        let check = findings(&sb, sb.wt("a"), &["--target", "main"]);
        if show {
            shown = sb.mascc(&["land", "--dry-run", "--target", "main"], sb.wt("a")).stdout;
        }
        (land(&sb, sb.wt("a"), &["--target", "main"]), check)
    };
    Skew { sb, alice: alice_r, check, shown }
}

// TS: 'serializable (the default) rejects the write skew; snapshot reports it at "warn" and lands'
#[test]
fn isolation_presets_serializable_rejects_the_write_skew_snapshot_reports_it_at_warn_and_lands() {
    let ser = skew(json!({}));
    assert_eq!(ser.alice.result, land::REJECTED, "{}", pretty(&ser.alice.raw));
    assert!(
        !ser.alice.blocking.is_empty() && ser.alice.blocking.iter().all(|f| f["level"] == "error"),
        "{}",
        to_json(&arr(&ser.alice.blocking))
    );
    drop(ser.sb);
    let si = skew_shown(json!({"isolation": "snapshot"}));
    assert_eq!(si.alice.result, land::LANDED, "{}", pretty(&si.alice.raw));
    // `land` names the findings at "warn", one line each, after their count.
    let n: usize = re(r#"no blocking findings \((\d+) at "warn"\)"#).captures(&si.shown).map(|c| c[1].parse().unwrap()).unwrap_or(0);
    assert!(n > 0, "{}", si.shown);
    let after: Vec<&str> = si.shown.lines().skip_while(|l| !l.contains("no blocking findings")).skip(1).take(n).collect();
    assert!(after.iter().all(|l| l.starts_with("    ") && re(r"\[\w+\]$").is_match(l)), "{}", si.shown);
    assert!(after.iter().any(|l| l.contains("src/more.py") && l.contains("[write_skew]")), "{}", si.shown);
    let ws: Vec<&Value> = si.check.iter().filter(|f| f["kind"] == finding::WRITE_SKEW && f["direction"] == "incoming").collect();
    assert!(!ws.is_empty(), "{}", pretty(&arr(&si.check)));
    assert!(ws.iter().all(|f| f["level"] == "warn"), "reported, not blocking");
}

// TS: 'a rules entry overrides the preset; a rule at "off" is not reported'
#[test]
fn isolation_presets_a_rules_entry_overrides_the_preset_a_rule_at_off_is_not_reported() {
    let strict = skew(json!({"isolation": "snapshot", "rules": {"write_skew": "error"}, "landing": {"reads": policy::READS_SNAPSHOT}}));
    assert_eq!(strict.alice.result, land::REJECTED, "{}", pretty(&strict.alice.raw));
    assert!(strict.alice.blocking.iter().any(|f| f["kind"] == finding::WRITE_SKEW), "{}", to_json(&arr(&strict.alice.blocking)));
    drop(strict.sb);
    let off = skew(json!({"isolation": "snapshot", "rules": {"write_skew": "off"}}));
    assert_eq!(off.alice.result, land::LANDED);
    assert!(!off.check.iter().any(|f| f["kind"] == finding::WRITE_SKEW), "{}", pretty(&arr(&off.check)));
}

// ---------------------------------------------------------------- landing.scope selective

const SEL_FILES: &[(&str, &str)] = &[
    ("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n"),
    ("src/util.py", "from app import foo\n"),
    ("README.md", "# demo\n"),
];

fn start(scope: Value) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(SEL_FILES));
    local_policy(&sb, &json!({"landing": scope}));
    sb
}

/// bob changes RATE and lands; alice's branch: c1 (README), then c2 (RATE, the same line: a ww conflict).
fn conflict(sb: &Sandbox) {
    let alice = ClaudeAgent::new(sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(sb, "bob", sb.wt("b"));
    alice.edit("README.md", "# demo", "# demo, by alice");
    commit_all(sb.wt("a"), "c1 readme");
    alice.edit("src/app.py", "RATE = 3", "RATE = 5");
    commit_all(sb.wt("a"), "c2 rate");
    bob.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(sb.wt("b"), "bob rate");
    land_ok(sb, sb.wt("b"), NO_ARGS);
}

fn subjects(held: &Value) -> Vec<Value> {
    held.as_array().unwrap().iter().map(|h| h["subject"].clone()).collect()
}

// TS: 'whole: the conflict rejects the whole branch'
#[test]
fn landing_scope_selective_whole_the_conflict_rejects_the_whole_branch() {
    let sb = start(json!({"scope": "whole"}));
    conflict(&sb);
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!((res.code, res.result.as_str()), (land::exit::REJECTED, land::REJECTED));
}

// TS: 'selective: the checkpoint the ww finding implicates is held; the rest lands'
#[test]
fn landing_scope_selective_selective_the_checkpoint_the_ww_finding_implicates_is_held_the_rest_lands() {
    let sb = start(json!({"scope": "selective"}));
    conflict(&sb);
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.code, land::exit::PARTIAL, "partially landed");
    assert_eq!(res.result, land::PARTIAL);
    let r = &res.raw["results"][0];
    assert_eq!(r["landedCheckpoints"].as_array().unwrap().len(), 1);
    assert_eq!(subjects(&r["held"]), vec![json!("c2 rate")]);
    assert!(re(r"^ww src/app\.py").is_match(r["held"][0]["why"].as_str().unwrap()));
    assert_eq!(sb.read_file(&sb.main, "README.md"), "# demo, by alice\n", "c1 is on main");
    assert!(re("RATE = 4").is_match(&sb.read_file(&sb.main, "src/app.py")), "bob's RATE stays; c2 didn't land");
    assert!(re("PARTIAL|REJECTED").is_match(&sb.mascc(cmd::LAND, sb.wt("a")).stdout));

    // the work stays open; a rebase would drop c1 (its patch is on main), leaving c2 to recover
    let out = git(sb.wt("a"), &["cherry", "-v", "main", "HEAD"]);
    let cherry: Vec<&str> = out.split('\n').collect();
    assert!(cherry.iter().any(|l| re(r"^- .* c1 readme$").is_match(l)), "{}", cherry.join("\n"));
    assert!(cherry.iter().any(|l| re(r"^\+ .* c2 rate$").is_match(l)), "{}", cherry.join("\n"));
}

// TS: 'a later checkpoint that uses what a held one defines is held too'
#[test]
fn landing_scope_selective_a_later_checkpoint_that_uses_what_a_held_one_defines_is_held_too() {
    let sb = start(json!({"scope": "selective"}));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    alice.edit("README.md", "# demo", "# demo, by alice");
    commit_all(sb.wt("a"), "c1 readme");
    alice.edit("src/app.py", "RATE = 3", "RATE = 5\n\n\ndef helper():\n    return RATE");
    commit_all(sb.wt("a"), "c2 rate and helper");
    alice.edit("src/util.py", "from app import foo\n", "from app import foo, helper\n\nX = helper()\n");
    commit_all(sb.wt("a"), "c3 uses helper");
    bob.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(sb.wt("b"), "bob rate");
    land_ok(&sb, sb.wt("b"), NO_ARGS);
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::PARTIAL);
    let held = &res.raw["results"][0]["held"];
    assert_eq!(subjects(held), vec![json!("c2 rate and helper"), json!("c3 uses helper")]);
    assert!(re(r"^depends on held [0-9a-f]{7} \(uses helper\)$").is_match(held[1]["why"].as_str().unwrap()));
}

// TS: 'a textual conflict holds the checkpoints touching the conflicted file (validation off)'
#[test]
fn landing_scope_selective_a_textual_conflict_holds_the_checkpoints_touching_the_conflicted_file() {
    let sb = start(json!({"scope": "selective", "validate": false}));
    conflict(&sb);
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::PARTIAL);
    let held: Vec<Value> =
        res.raw["results"][0]["held"].as_array().unwrap().iter().map(|h| json!([h["subject"], h["why"]])).collect();
    assert_eq!(held, vec![json!(["c2 rate", "textual conflict in src/app.py"])]);
}

// TS: 'nothing to keep: rejected as a whole'
#[test]
fn landing_scope_selective_nothing_to_keep_rejected_as_a_whole() {
    let sb = start(json!({"scope": "selective"}));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    alice.edit("src/app.py", "RATE = 3", "RATE = 5");
    commit_all(sb.wt("a"), "c1 rate");
    alice.edit("src/app.py", "return a * RATE", "return a * RATE * 2");
    commit_all(sb.wt("a"), "c2 foo"); // same file as the held one: held too
    bob.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(sb.wt("b"), "bob rate");
    land_ok(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::REJECTED);
}

// ---------------------------------------------------------------- landing.reads read-committed

/// The local policy for the landing.reads scenarios. They change foo's signature without updating every call on main,
/// to test how reads are validated; write_skew's outgoing direction (the second lander) would stop those landings
/// first, so only the incoming direction is on. `dirty_reads` sets the dirty_read rule's contention option.
fn reads_policy(sb: &Sandbox, landing: Value, dirty_reads: Option<&str>, extra: Option<Value>) {
    let mut rules = Map::new();
    rules.insert("write_skew".into(), json!(["error", {"direction": "incoming"}]));
    if let Some(d) = dirty_reads {
        rules.insert("dirty_read".into(), json!(["error", {"contention": d}]));
    }
    let mut p = Map::new();
    p.insert("landing".into(), landing);
    p.insert("rules".into(), Value::Object(rules));
    if let Some(Value::Object(x)) = extra {
        p.extend(x);
    }
    local_policy(sb, &Value::Object(p));
}

fn warn_on() -> Value {
    json!({"warn": {"enabled": true}})
}

fn team(files: &[(&str, &str)], workspaces: Option<&[&str]>) -> Sandbox {
    let mut o = RepoOptions::new().files(files);
    if let Some(w) = workspaces {
        o = o.workspaces(w);
    }
    Sandbox::with(o)
}

// TS: 'a rebase that absorbs a body change my change uses: missed by snapshot mode, medium read-committed (high when strict), cleared by a re-read'
#[test]
fn landing_reads_read_committed_a_rebase_that_absorbs_a_body_change_my_change_uses() {
    let sb = team(FILES, None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    commit_all(sb.wt("a"), "alice");
    bob.edit("src/app.py", "return a * RATE", "return a * RATE * 2");
    commit_all(sb.wt("b"), "bob");
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    git(sb.wt("a"), &["rebase", "-q", "main"]); // alice's base now has bob's change to foo, which she never read

    assert_eq!(
        only(&findings(&sb, sb.wt("a"), NO_ARGS), finding::STALE_READ, Some("src/app.py")).len(),
        0,
        "snapshot mode: signature changes only across a refresh"
    );
    reads_policy(&sb, json!({"reads": "read-committed"}), None, None);
    let list = only(&findings(&sb, sb.wt("a"), NO_ARGS), finding::STALE_READ, Some("src/app.py"));
    let s = list.first().expect("a stale_read");
    assert_eq!(s["severity"], "medium");
    assert_eq!(s["symbols"], json!(["foo (body)"]));
    assert!(
        re(r"you read it at [0-9a-f]{7} \(before a sync\); main has since changed .* — your change uses foo, whose body changed")
            .is_match(s["message"].as_str().unwrap()),
        "{}",
        s["message"]
    );
    reads_policy(&sb, json!({"reads": "read-committed", "stale_reads": "symbol-strict"}), None, None);
    assert_eq!(only(&findings(&sb, sb.wt("a"), NO_ARGS), finding::STALE_READ, Some("src/app.py"))[0]["severity"], "high");
    reads_policy(&sb, json!({"reads": "read-committed"}), None, None);

    alice.read("src/app.py"); // the current version supersedes the old read
    assert_eq!(only(&findings(&sb, sb.wt("a"), NO_ARGS), finding::STALE_READ, Some("src/app.py")).len(), 0);
}

// TS: 'a re-read made for a later task does not clear an earlier stale use'
#[test]
fn landing_reads_read_committed_a_re_read_made_for_a_later_task_does_not_clear_an_earlier_stale_use() {
    let sb = team(FILES, None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    reads_policy(&sb, json!({"reads": "read-committed"}), None, None);
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 3\n\n\ndef twice(x):\n    return foo(foo(x))"); // task 1: old arity
    commit_all(sb.wt("a"), "alice: task 1");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    commit_all(sb.wt("b"), "bob");
    land_ok(&sb, sb.wt("b"), NO_ARGS);
    git(sb.wt("a"), &["rebase", "-q", "main"]);
    alice.read("src/app.py"); // task 2 reads the new foo, for its own purposes…
    alice.edit("src/util.py", "from app import foo\n", "from app import foo  # task 2\n"); // …and edits the file elsewhere
    commit_all(sb.wt("a"), "alice: task 2");
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED);
    assert!(
        res.blocking.iter().any(|f| f["kind"] == finding::STALE_READ && f["path"] == "src/app.py" && f["severity"] == "high"),
        "{}",
        pretty(&arr(&res.blocking))
    );
}

// TS: 'reads at the snapshot base are judged as before'
#[test]
fn landing_reads_read_committed_reads_at_the_snapshot_base_are_judged_as_before() {
    let sb = team(FILES, None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    reads_policy(&sb, json!({"reads": "read-committed"}), None, None);
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    bob.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(3)"); // bar: not used by alice
    commit_all(sb.wt("b"), "bob");
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    let list = only(&findings(&sb, sb.wt("a"), NO_ARGS), finding::STALE_READ, Some("src/app.py"));
    let s = list.first().expect("a stale_read");
    assert_eq!(s["severity"], "low");
    assert!(re("at your snapshot").is_match(s["message"].as_str().unwrap()));
}

// TS: "a warning about a peer's uncommitted signature change is a read: landing first is a dirty read"
#[test]
fn landing_reads_read_committed_a_warning_about_a_peers_uncommitted_signature_change_is_a_read() {
    let sb = team(FILES, None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    reads_policy(&sb, json!({"reads": "read-committed"}), Some("reject"), Some(warn_on()));
    alice.start();
    bob.start();
    alice.read("src/app.py");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):"); // uncommitted: alice is told
    // alice acts on the warning: her new call passes two arguments, which main's foo doesn't take
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 3\n\n\ndef twice(x):\n    return foo(foo(x, 2), 2)");
    commit_all(sb.wt("a"), "alice");

    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::REJECTED);
    let dl = only(&res.blocking, finding::DIRTY_READ, None);
    let d = dl.first().unwrap_or_else(|| panic!("{}", pretty(&arr(&res.blocking))));
    assert_eq!(d["symbols"], json!(["foo (signature)"]));
    assert!(
        re(r"is still uncommitted and isn't on the target; .*land after txn #\d+").is_match(d["message"].as_str().unwrap()),
        "{}",
        d["message"]
    );

    // once bob lands, the target has the version alice was told about
    commit_all(sb.wt("b"), "bob");
    land_ok(&sb, sb.wt("b"), NO_ARGS);
    git(sb.wt("a"), &["rebase", "-q", "main"]);
    alice.read("src/app.py");
    assert_eq!(only(&findings(&sb, sb.wt("a"), NO_ARGS), finding::DIRTY_READ, None).len(), 0);
    land_ok(&sb, sb.wt("a"), NO_ARGS);
}

// Told that a peer renamed h2 to h2_v2, the work kept calling h2.h2(x), the name the target still has; that rests on
// nothing the target lacks. A dirty read is a use of the peer's form.
// TS: "a dirty read is a use of the peer's form: the old name of a rename, or a call that fits the target's parameters, is not one"
#[test]
fn landing_reads_read_committed_a_dirty_read_is_a_use_of_the_peers_form() {
    const H: &[(&str, &str)] = &[
        ("pkg/__init__.py", ""),
        ("pkg/h2.py", "def h2(x):\n    return x + 2\n"),
        ("pkg/m5.py", "from pkg import h2\n\n\ndef m5(x):\n    return x\n"),
    ];
    let rename = ("def h2(x):", "def h2_v2(x):");
    let scale = ("def h2(x):", "def h2(x, scale):");
    for (peer, mine, dirty) in [
        (rename, "h2.h2(x)", false),    // the target's name
        (rename, "h2.h2_v2(x)", true),  // the peer's name
        (scale, "h2.h2(x)", false),     // fits the target's parameters
        (scale, "h2.h2(x, 2)", true),   // only the peer's parameters accept it
    ] {
        let sb = team(H, None);
        let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
        let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
        reads_policy(&sb, json!({"reads": "read-committed"}), Some("reject"), Some(warn_on()));
        alice.start();
        bob.start();
        alice.read("pkg/h2.py");
        bob.edit("pkg/h2.py", peer.0, peer.1); // uncommitted: alice is told
        alice.edit("pkg/m5.py", "    return x\n", &format!("    return {mine}\n"));
        commit_all(sb.wt("a"), "alice");
        let res = land(&sb, sb.wt("a"), NO_ARGS);
        let d = only(&res.blocking, finding::DIRTY_READ, None);
        if dirty {
            assert_eq!(res.result, land::REJECTED, "{mine}: {}", pretty(&res.raw));
            assert_eq!(d.len(), 1, "{mine}: {}", pretty(&arr(&res.blocking)));
            assert_eq!(d[0]["symbols"], json!(["h2 (signature)"]));
            assert!(
                re(r"^pkg/h2\.py: you were told about txn #\d+'s change to the signature of h2, which is still uncommitted")
                    .is_match(d[0]["message"].as_str().unwrap()),
                "{}",
                d[0]["message"]
            );
        } else {
            assert_eq!(res.result, land::LANDED, "{mine}: {}", pretty(&res.raw));
        }
    }
}

// The bench's miss (gate-rs-claude, warn+check seed 2): told that a peer renamed h2 to h2_v2 before writing any code,
// the work wrote new calls of h2.h2(x) anyway, did not bring main in, and landed after the rename had: main broke.
// The warning was a read of the version that landed, and the incoming write skew skipped every signature change the
// work had been told about. Being told doesn't make a use of the old name fit the new signature.
#[test]
fn landing_reads_read_committed_being_told_about_a_rename_does_not_pass_a_use_of_the_old_name() {
    const H: &[(&str, &str)] = &[
        ("pkg/__init__.py", ""),
        ("pkg/h2.py", "def h2(x):\n    return x + 2\n"),
        ("pkg/m5.py", "from pkg import h2\n\n\ndef m5(x):\n    return x\n"),
    ];
    let rename = ("def h2(x):", "def h2_v2(x):");
    let scale = ("def h2(x):", "def h2(x, scale):");
    for (peer, mine, broken) in [
        (rename, "h2.h2(x)", true),     // the old name of a rename
        (scale, "h2.h2(x)", true),      // a call only the old parameters accept
        (scale, "h2.h2(x, 2)", false),  // written for the new parameters, as she was told
        (rename, "h2.h2_v2(x)", false), // the new name
    ] {
        let sb = team(H, None);
        let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
        let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
        reads_policy(&sb, json!({"reads": "read-committed"}), Some("reject"), Some(warn_on()));
        alice.start();
        bob.start();
        alice.read("pkg/h2.py");
        bob.edit("pkg/h2.py", peer.0, peer.1); // uncommitted: alice is told, before she writes anything
        alice.read("pkg/m5.py");
        alice.edit("pkg/m5.py", "    return x\n", &format!("    return {mine}\n"));
        commit_all(sb.wt("a"), "alice");
        commit_all(sb.wt("b"), "bob");
        land_ok(&sb, sb.wt("b"), NO_ARGS);
        let res = land(&sb, sb.wt("a"), NO_ARGS);
        if !broken {
            assert_eq!(res.result, land::LANDED, "{}, {mine}: {}", peer.1, pretty(&res.raw));
            continue;
        }
        assert_eq!(res.result, land::REJECTED, "{}, {mine}: {}", peer.1, pretty(&res.raw));
        let w = only(&res.blocking, finding::WRITE_SKEW, Some("pkg/m5.py"));
        assert_eq!(w.len(), 1, "{}, {mine}: {}", peer.1, pretty(&arr(&res.blocking)));
        assert_eq!(w[0]["direction"], "incoming");
        assert_eq!(w[0]["symbols"], json!(["h2 (signature)"]));
    }
}

// TS: 'a warning only conveys what the sender had written by then: a later signature change is not a dirty read'
#[test]
fn landing_reads_read_committed_a_warning_only_conveys_what_the_sender_had_written_by_then() {
    let sb = team(FILES, None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    reads_policy(&sb, json!({"reads": "read-committed"}), None, Some(warn_on()));
    alice.start();
    bob.start();
    alice.read("src/app.py");
    bob.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(3)"); // bar's body: alice is told
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 3\n\n\ndef twice(x):\n    return foo(foo(x))"); // delivered here
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):"); // after the warning: alice never hears of it
    commit_all(sb.wt("a"), "alice");
    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", pretty(&arr(&res.blocking)));
}

// TS: 'snapshot mode ignores warnings'
#[test]
fn landing_reads_read_committed_snapshot_mode_ignores_warnings() {
    let sb = team(FILES, None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    reads_policy(&sb, json!({"reads": policy::READS_SNAPSHOT}), None, Some(warn_on()));
    alice.read("src/app.py");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x, 2) * 3");
    commit_all(sb.wt("a"), "alice");
    land_ok(&sb, sb.wt("a"), NO_ARGS);
}

// ---------------------------------------------------------------- history --reads read-committed

fn history(sb: &Sandbox, args: &[&str]) -> Value {
    sb.json(&argv![cmd::HISTORY, "--granularity", "range", "--committed", args], &sb.main)
}

// TS: "a read the reader's change does not depend on forms no anti-dependency"
#[test]
fn history_reads_read_committed_a_read_the_readers_change_does_not_depend_on_forms_no_anti_dependency() {
    let sb = team(FILES, None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    // alice reads app.py at the base; bob changes bar (app.py) and triple (util.py) and lands; alice rebases, reads
    // bob's util.py and edits triple. rw alice→bob (her app.py read is older than bob's), wr bob→alice (util.py).
    alice.read("src/app.py");
    bob.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(3)");
    bob.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 5");
    commit_all(sb.wt("b"), "bob");
    land_ok(&sb, sb.wt("b"), NO_ARGS);
    git(sb.wt("a"), &["rebase", "-q", "main"]);
    alice.read("src/util.py");
    alice.edit("src/util.py", "return foo(x) * 5", "return foo(x) * 6");
    commit_all(sb.wt("a"), "alice");
    land_ok(&sb, sb.wt("a"), NO_ARGS);

    assert_eq!(history(&sb, &[])["verdict"], "below-snapshot-isolation", "every read counts: a G-single (alice read two snapshots)");
    let rc = history(&sb, &["--reads", "read-committed"]);
    assert_eq!(rc["reads"], "read-committed");
    // alice's change uses foo and triple; in app.py bob changed only bar (and her rebase merged bob's change anyway)
    assert_eq!(rc["verdict"], "serializable");
}

// TS: "a re-read after a rebase saw the writer's landed change, even though the merged version differs from its own"
#[test]
fn history_reads_read_committed_a_re_read_after_a_rebase_saw_the_writers_landed_change() {
    let sb = team(FILES, Some(&["a", "b", "c"]));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    let carol = ClaudeAgent::new(&sb, "carol", sb.wt("c"));
    alice.read("src/app.py"); // at the base
    bob.edit("src/app.py", "return a * RATE", "return a * RATE * 2"); // foo, which alice will use
    commit_all(sb.wt("b"), "bob");
    carol.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(5)"); // so main's app.py is neither bob's nor carol's version
    commit_all(sb.wt("c"), "carol");
    land_ok(&sb, sb.wt("b"), NO_ARGS);
    land_ok(&sb, sb.wt("c"), NO_ARGS);
    git(sb.wt("a"), &["rebase", "-q", "main"]);
    alice.read("src/app.py"); // the merged version: saw bob's change
    alice.edit("src/app.py", "RATE = 3", "RATE = foo(3)"); // uses foo, which bob changed
    commit_all(sb.wt("a"), "alice");
    land_ok(&sb, sb.wt("a"), NO_ARGS);
    assert!(
        history(&sb, &[])["counts"]["G-single"].as_i64().unwrap() >= 1,
        "all-reads mode: version identity misses that alice's re-read saw bob"
    );
    let rc = history(&sb, &["--reads", "read-committed"]);
    assert_eq!(rc["counts"]["G-single"], 0, "{}", pretty(&rc));
}

// TS: 'a snapshot refresh is a read of the new base: no anti-dependency on work the rebase merged in'
#[test]
fn history_reads_read_committed_a_snapshot_refresh_is_a_read_of_the_new_base() {
    let sb = team(FILES, None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    alice.read("src/app.py"); // RATE = 3
    bob.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(sb.wt("b"), "bob");
    land_ok(&sb, sb.wt("b"), NO_ARGS);
    git(sb.wt("a"), &["rebase", "-q", "main"]); // alice's tree now has bob's RATE, merged by git, not read through a tool
    alice.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + RATE"); // uses RATE
    commit_all(sb.wt("a"), "alice");
    land_ok(&sb, sb.wt("a"), NO_ARGS);
    assert!(
        history(&sb, &[])["counts"]["G-single"].as_i64().unwrap() >= 1,
        "with every read, the pre-rebase read and the overlapping write form a G-single"
    );
    assert_eq!(history(&sb, &["--reads", "read-committed"])["verdict"], "serializable");
}

// TS: 'a write that changed nothing overwrote nothing'
#[test]
fn history_reads_read_committed_a_write_that_changed_nothing_overwrote_nothing() {
    let sb = team(FILES, None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * RATE");
    alice.edit("src/app.py", "RATE = 3", "RATE = 3");
    bob.edit("src/app.py", "RATE = 3", "RATE = 4");
    commit_all(sb.wt("b"), "bob");
    land_ok(&sb, sb.wt("b"), NO_ARGS);
    commit_all(sb.wt("a"), "alice");
    sb.mascc(&argv![cmd::LAND, "--force"], sb.wt("a"));
    let h = history(&sb, &[]);
    assert_eq!(h["counts"]["G-single"], 0, "{}", pretty(&h));
}

// TS: 'a committed dependency on a warning from work that committed later is a dirty read (G-SIa)'
#[test]
fn history_reads_read_committed_a_committed_dependency_on_a_warning_from_work_that_committed_later_is_a_dirty_read() {
    let sb = team(FILES, None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    reads_policy(&sb, json!({"reads": policy::READS_SNAPSHOT}), None, Some(warn_on())); // snapshot gate: lets the dirty read land
    alice.read("src/app.py");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x, 2) * 3");
    commit_all(sb.wt("a"), "alice");
    land_ok(&sb, sb.wt("a"), NO_ARGS);
    commit_all(sb.wt("b"), "bob");
    git(sb.wt("b"), &["rebase", "-q", "main"]);
    sb.mascc(&argv![cmd::LAND, "--force"], sb.wt("b"));
    let rc = history(&sb, &["--reads", "read-committed"]);
    assert_eq!(rc["dirtyReads"], 1);
    assert_eq!(rc["verdict"], "below-snapshot-isolation");
    assert_eq!(history(&sb, &[])["dirtyReads"], 0, "all-reads mode ignores warnings");
}
