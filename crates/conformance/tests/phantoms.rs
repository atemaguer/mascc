//! Conformance: phantoms. A Grep or Glob an agent made is re-evaluated at the snapshot base and
//! the target; a file that now matches, or no longer matches, is a phantom finding of `check`.

use std::fs;

use mascc_conformance::anomaly_kit::{check_report, glob, grep, integrate, only, Finding};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "def foo(a):\n    return a\n"),
    ("src/util.py", "from app import foo\n\nprint(foo(1))\n"),
    ("docs/notes.md", "foo is documented here\n"),
    ("web/a.ts", "export const Foo = 1;\n"),
];

fn setup() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES))
}

/// The report of alice's work.
fn report(sb: &Sandbox, args: &[&str]) -> Value {
    check_report(sb, sb.wt("a"), args)["transactions"][0].clone()
}

fn phantoms(rep: &Value) -> Vec<Finding> {
    only(rep["findings"].as_array().unwrap(), finding::PHANTOM, None)
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

fn msg(f: &Value) -> &str {
    f["message"].as_str().unwrap()
}

// TS: 'a new file matching my search lands on main → phantom (medium when I have writes)'
#[test]
fn a_new_file_matching_my_search_lands_on_main_is_a_phantom() {
    let sb = setup();
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    grep(&alice, json!({"pattern": "foo\\(", "path": sb.wt("a").join("src").s()}));
    alice.edit("src/app.py", "return a", "return a + 0");
    sb.write_file(sb.wt("b"), "src/new_caller.py", "from app import foo\nfoo(2)\n");
    integrate(&sb, sb.wt("b"), "b");
    let rep = report(&sb, &[]);
    let list = phantoms(&rep);
    let ph = list.first().unwrap_or_else(|| panic!("{}", serde_json::to_string_pretty(&rep["findings"]).unwrap()));
    assert_eq!(ph["severity"], "medium");
    assert_eq!(ph["path"], "src/new_caller.py");
    assert!(re(r"your search Grep `foo\\\(` in src now also matches src/new_caller\.py in main").is_match(msg(ph)), "{}", msg(ph));
    assert_eq!(ph["other"]["commits"].as_array().map(Vec::len), Some(1));
    assert_eq!(rep["coverage"]["predicatesEvaluated"], 1);
}

// TS: 'a removed match is a phantom too; unrelated changes and matches outside the path are not'
#[test]
fn a_removed_match_is_a_phantom_too_unrelated_changes_and_matches_outside_the_path_are_not() {
    let sb = setup();
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    grep(&alice, json!({"pattern": "foo", "path": sb.wt("a").join("src").s()}));
    fs::remove_file(sb.wt("b").join("src/util.py")).unwrap();
    sb.write_file(sb.wt("b"), "docs/more.md", "foo again\n"); // outside src/
    integrate(&sb, sb.wt("b"), "b");
    let list = phantoms(&report(&sb, &[]));
    let ph = list.first().expect("a phantom");
    assert!(re(r"no longer matches src/util\.py").is_match(msg(ph)), "{}", msg(ph));
    assert!(!re("docs").is_match(msg(ph)), "{}", msg(ph));
    assert_eq!(ph["severity"], "low", "no writes: lower stakes");
}

// TS: 'my own new files are not phantoms'
#[test]
fn my_own_new_files_are_not_phantoms() {
    let sb = setup();
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    grep(&alice, json!({"pattern": "foo"}));
    alice.write("src/mine.py", "foo()\n");
    sb.write_file(sb.wt("b"), "README.md", "# no match here\n");
    integrate(&sb, sb.wt("b"), "b");
    assert_eq!(phantoms(&report(&sb, &[])).len(), 0);
}

// TS: 'glob/type filters, -i, and brace globs are honoured'
#[test]
fn glob_type_filters_i_and_brace_globs_are_honoured() {
    let sb = setup();
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    grep(&alice, json!({"pattern": "foo", "type": "py"}));
    grep(&alice, json!({"pattern": "foo", "glob": "*.{ts,tsx}", "-i": true}));
    sb.write_file(sb.wt("b"), "docs/x.md", "foo\n"); // type py excludes it
    sb.write_file(sb.wt("b"), "web/b.tsx", "export const FOO = 2;\n"); // case-insensitive brace glob matches it
    integrate(&sb, sb.wt("b"), "b");
    let list = phantoms(&report(&sb, &[]));
    assert_eq!(list.len(), 1);
    assert!(re(r"glob \*\.\{ts,tsx\}.*now also matches web/b\.tsx").is_match(msg(&list[0])), "{}", msg(&list[0]));
}

// TS: 'Glob predicates; multiline Grep is reported as not re-checkable'
#[test]
fn glob_predicates_multiline_grep_is_reported_as_not_re_checkable() {
    let sb = setup();
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    glob(&alice, "**/*.py");
    grep(&alice, json!({"pattern": "def foo\\(.*\\n", "multiline": true}));
    sb.write_file(sb.wt("b"), "tools/gen.py", "x = 1\n");
    integrate(&sb, sb.wt("b"), "b");
    let rep = report(&sb, &[]);
    let list = phantoms(&rep);
    let ph = list.first().expect("a phantom");
    assert!(re(r"Glob `\*\*/\*\.py` now also matches tools/gen\.py").is_match(msg(ph)), "{}", msg(ph));
    assert_eq!(rep["coverage"]["predicatesUnevaluable"], 1);
    assert!(re("1 search not re-checkable").is_match(&sb.mascc(cmd::CHECK, sb.wt("a")).stdout));
}

// TS: "--live: a peer's uncommitted new file matching my search"
#[test]
fn live_a_peers_uncommitted_new_file_matching_my_search() {
    let sb = setup();
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    grep(&alice, json!({"pattern": "foo", "path": sb.wt("a").join("src").s()}));
    bob.write("src/peer.py", "foo(3)\n");
    assert_eq!(phantoms(&report(&sb, &[])).len(), 0);
    let list = phantoms(&report(&sb, &["--live"]));
    let ph = list.first().expect("a live phantom");
    assert_eq!(ph["live"], true);
    assert!(re(r"now also matches src/peer\.py in wt-b \(b\)'s uncommitted work").is_match(msg(ph)), "{}", msg(ph));
}
