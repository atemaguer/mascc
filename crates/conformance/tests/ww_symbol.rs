//! Conformance: symbol-aware ww (landing.ww: symbol, the default). Concurrent additions of
//! distinct new definitions at the same place are a low ww, and `mascc land` merges them (main's addition first); the
//! same name added twice, an addition next to an edit, or an added top-level statement stay high; landing.ww: lines
//! keeps the line judgement.

use std::fs;
use std::path::Path;

use mascc_conformance::scenario::{check, commit_all, land, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const MOD: &str = "def foo(x):\n    return x * 2\n\n\ndef bar(x):\n    return foo(x) + 1\n";
const FILES: &[(&str, &str)] = &[("pkg/mod.py", MOD), ("README.md", "# demo\n")];

fn write(sb: &Sandbox, session: &str, wt: &Path, content: &str) {
    ClaudeAgent::new(sb, session, wt).write("pkg/mod.py", content);
}

fn append(sb: &Sandbox, session: &str, wt: &Path, text: &str) {
    let before = fs::read_to_string(wt.join("pkg/mod.py")).unwrap();
    write(sb, session, wt, &format!("{before}{text}"));
}

fn func(name: &str) -> String {
    format!("\n\ndef {name}(x):\n    return bar(x) - 1\n")
}

fn ww(sb: &Sandbox, cwd: &Path, args: &[&str]) -> Vec<Value> {
    check(sb, cwd, args).into_iter().filter(|f| f["kind"] == finding::WW).collect()
}

/// alice appends `ours` in wt-a, bob `theirs` in wt-b; bob lands first; alice commits.
fn race(sb: &Sandbox, ours: &str, theirs: impl FnOnce(&Path)) {
    append(sb, "alice", &sb.wt("a"), ours);
    theirs(&sb.wt("b"));
    commit_all(sb.wt("b"), "bob");
    assert_eq!(land(sb, sb.wt("b"), NO_ARGS).result, land::LANDED);
    commit_all(sb.wt("a"), "alice");
}

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES))
}

// TS: 'two appends of differently named functions: low ww, and land keeps both'
#[test]
fn two_appends_of_differently_named_functions_low_ww_and_land_keeps_both() {
    let sb = sandbox();
    race(&sb, &func("alpha"), |b| append(&sb, "bob", b, &func("beta")));
    let list = ww(&sb, &sb.wt("a"), NO_ARGS);
    let f = list.first().expect("a ww finding");
    assert_eq!(f["severity"], "low");
    assert_eq!(f["precision"], "symbol");
    assert_eq!(f["symbols"], json!(["alpha (new)", "beta (new)"]));
    assert!(Regex::new("both added new definitions at the same place").unwrap().is_match(f["message"].as_str().unwrap()));

    let res = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(res.result, land::LANDED, "{}", res.reason.clone().unwrap_or_default());
    assert_eq!(res.raw["results"][0]["resolved"], json!(["pkg/mod.py"]));
    assert_eq!(
        sb.read_file(&sb.main, "pkg/mod.py"),
        format!("{MOD}{}{}", func("beta"), func("alpha")),
        "main's addition first, then the branch's"
    );
    assert_eq!(git(&sb.main, &["status", "--porcelain"]), "");
}

// TS: 'landing.ww: lines keeps the old judgement: high ww, rejected'
#[test]
fn landing_ww_lines_keeps_the_old_judgement_high_ww_rejected() {
    let sb = sandbox();
    fs::write(sb.store_path().parent().unwrap().join("policy.json"), to_json(&json!({"version": 1, "landing": {"ww": "lines"}}))).unwrap();
    race(&sb, &func("alpha"), |b| append(&sb, "bob", b, &func("beta")));
    assert_eq!(ww(&sb, &sb.wt("a"), NO_ARGS)[0]["severity"], "high");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::REJECTED);
}

// TS: 'both adding the same name is a real conflict: high'
#[test]
fn both_adding_the_same_name_is_a_real_conflict_high() {
    let sb = sandbox();
    race(&sb, &func("helper"), |b| append(&sb, "bob", b, "\n\ndef helper(x):\n    return x\n"));
    assert_eq!(ww(&sb, &sb.wt("a"), NO_ARGS)[0]["severity"], "high");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::REJECTED);
}

// TS: 'an addition next to an edit of existing code stays high'
#[test]
fn an_addition_next_to_an_edit_of_existing_code_stays_high() {
    let sb = sandbox();
    race(&sb, &func("alpha"), |b| write(&sb, "bob", b, &MOD.replacen("foo(x) + 1", "foo(x) + 2", 1)));
    assert_eq!(ww(&sb, &sb.wt("a"), NO_ARGS)[0]["severity"], "high");
}

// TS: 'an addition with a top-level statement (not only definitions) stays high'
#[test]
fn an_addition_with_a_top_level_statement_stays_high() {
    // A new top-level name (`REGISTRY = ...`) counts as a definition; a bare call is a statement whose order may matter.
    let sb = sandbox();
    race(&sb, &func("alpha"), |b| append(&sb, "bob", b, &format!("{}\nregister(beta)\n", func("beta"))));
    assert_eq!(ww(&sb, &sb.wt("a"), NO_ARGS)[0]["severity"], "high");
}

// TS: '--live: uncommitted appends of different functions are a low ww'
#[test]
fn live_uncommitted_appends_of_different_functions_are_a_low_ww() {
    let sb = sandbox();
    append(&sb, "alice", &sb.wt("a"), &func("alpha"));
    append(&sb, "bob", &sb.wt("b"), &func("beta"));
    let live: Vec<Value> = ww(&sb, &sb.wt("a"), &["--live"]).into_iter().filter(|f| f["live"] == true).collect();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0]["severity"], "low");
    assert!(Regex::new("wt-b.*both added new definitions").unwrap().is_match(live[0]["message"].as_str().unwrap()));
}
