//! Conformance: symbol-level validation in `check`. Write skew (a new use of something main
//! changed: its signature, or what it returns), in both directions (I use what main changed; I changed what main newly
//! uses), symbol-aware ww severity, and symbol-aware stale-read severity (landing.stale_reads).

use mascc_conformance::anomaly_kit::{findings, integrate, local_policy, only, read_lines, Finding};
use mascc_conformance::scenario::commit_all;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const APP: &str = "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n\n\ndef bar():\n    return foo(1) + foo(2)\n";
const FILES: &[(&str, &str)] = &[
    ("src/app.py", APP),
    ("src/util.py", "from app import foo\n\n\ndef triple(x):\n    return foo(x) * 3\n"),
    ("web/api.ts", "export function fetchUser(id: number): Promise<User> {\n  return http.get(`/u/${id}`);\n}\n"),
    ("web/page.ts", "import { fetchUser } from \"./api\";\n\nexport const page = 1;\n"),
];

const NONE: &[&str] = &[];

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

fn sandbox_with(files: &[(String, String)]) -> Sandbox {
    Sandbox::with(RepoOptions::new().files(files))
}

fn files_with(extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = FILES.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    for (k, v) in extra {
        match out.iter_mut().find(|(rel, _)| rel == k) {
            Some(e) => e.1 = v.to_string(),
            None => out.push((k.to_string(), v.to_string())),
        }
    }
    out
}

fn sandbox() -> Sandbox {
    sandbox_with(&files_with(&[]))
}

fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    (ClaudeAgent::new(sb, "alice", sb.wt("a")), ClaudeAgent::new(sb, "bob", sb.wt("b")))
}

fn ws(list: &[Finding]) -> Vec<Finding> {
    only(list, finding::WRITE_SKEW, None)
}

fn pretty(list: &[Finding]) -> String {
    serde_json::to_string_pretty(&Value::Array(list.to_vec())).unwrap()
}

fn msg(f: &Value) -> &str {
    f["message"].as_str().unwrap()
}

fn sorted_symbols(f: &Value) -> Vec<String> {
    let mut s: Vec<String> = f["symbols"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
    s.sort();
    s
}

// ---------------------------------------------------------------- write skew

// TS: 'a new call to a function whose signature main changed, in another file → high write_skew'
#[test]
fn a_new_call_to_a_function_whose_signature_main_changed_in_another_file_high_write_skew() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit(
        "src/util.py",
        "def triple(x):\n    return foo(x) * 3\n",
        "def triple(x):\n    return foo(x) * 3\n\n\ndef sextuple(x):\n    return foo(foo(x)) * 3\n",
    );
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    integrate(&sb, sb.wt("b"), "b");
    let all = findings(&sb, sb.wt("a"), NONE);
    let list = ws(&all);
    let w = list.first().unwrap_or_else(|| panic!("{}", pretty(&all)));
    assert_eq!(w["severity"], "high");
    assert_eq!(w["path"], "src/util.py");
    assert_eq!(w["precision"], "symbol");
    assert_eq!(w["symbols"], json!(["foo (signature)"]));
    assert_eq!(w["lines"], json!([6, 9]));
    assert!(
        re(r"your change uses foo, but main changed foo's signature \(`def foo\(a\)` → `def foo\(a, factor\)`\) in src/app\.py").is_match(msg(w)),
        "{}",
        msg(w)
    );
    assert_eq!(only(&all, finding::WW, None).len(), 0, "write sets are disjoint: FCW alone would let this through");
}

// TS: 'a body-only change to the function is not write skew'
#[test]
fn a_body_only_change_to_the_function_is_not_write_skew() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 3 + 0");
    bob.edit("src/app.py", "return a * RATE", "return a * RATE  # faster");
    integrate(&sb, sb.wt("b"), "b");
    assert_eq!(ws(&findings(&sb, sb.wt("a"), NONE)).len(), 0);
}

// TS: 'changed module constants, and removed/renamed functions, count as signature changes'
#[test]
fn changed_module_constants_and_removed_renamed_functions_count_as_signature_changes() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit(
        "src/app.py",
        "def bar():\n    return foo(1) + foo(2)\n",
        "def bar():\n    return foo(1) + foo(2)\n\n\ndef baz():\n    return bar() * RATE\n",
    );
    bob.edit("src/app.py", "RATE = 3", "RATE = 4");
    bob.edit("src/app.py", "def bar():\n    return foo(1) + foo(2)", "def bar2():\n    return foo(1) + foo(2)");
    integrate(&sb, sb.wt("b"), "b");
    let list = ws(&findings(&sb, sb.wt("a"), NONE));
    let mut firsts: Vec<String> = list.iter().map(|f| f["symbols"][0].as_str().unwrap().to_string()).collect();
    firsts.sort();
    assert_eq!(firsts, vec!["RATE (signature)", "bar (signature)"]);
    let bar = list.iter().find(|f| f["symbols"][0] == "bar (signature)").unwrap();
    assert!(re("removed or renamed bar").is_match(msg(bar)), "{}", msg(bar));
}

// TS: 'a symbol the work itself redefined is not write skew (it is reconciling it)'
#[test]
fn a_symbol_the_work_itself_redefined_is_not_write_skew() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit("src/app.py", "def foo(a):", "def foo(a, k=1):");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x, k=2) * 3");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    integrate(&sb, sb.wt("b"), "b");
    let all = findings(&sb, sb.wt("a"), NONE);
    assert_eq!(ws(&all).len(), 0);
    assert_eq!(
        only(&all, finding::WW, None).first().map(|f| f["severity"].clone()),
        Some(json!("high")),
        "both changed the signature line: a ww conflict instead"
    );
}

// TS: "--live: a peer's uncommitted signature change vs my new call site (TypeScript)"
#[test]
fn live_a_peers_uncommitted_signature_change_vs_my_new_call_site_typescript() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit("web/page.ts", "export const page = 1;", "export const page = 1;\nexport const load = (id: number) => fetchUser(id);");
    bob.edit("web/api.ts", "fetchUser(id: number)", "fetchUser(id: string)");
    assert_eq!(ws(&findings(&sb, sb.wt("a"), NONE)).len(), 0, "nothing committed yet");
    let list = ws(&findings(&sb, sb.wt("a"), &["--live"]));
    let w = list.first().expect("a live write skew");
    assert_eq!(w["live"], true);
    assert_eq!(w["path"], "web/page.ts");
    assert_eq!(w["symbols"], json!(["fetchUser (signature)"]));
    assert!(re(r"wt-b \(b\), uncommitted, changed fetchUser's signature").is_match(msg(w)), "{}", msg(w));
}

// ---------------------------------------------------------------- write skew on a changed return value

/// foo returns a number mascc can see (`a * RATE` is arithmetic on names: its shape is unknown, and unknown never counts).
fn num() -> Vec<(String, String)> {
    let app = APP.replace("return a * RATE", "return a * 3");
    files_with(&[("src/app.py", &app)])
}

// TS: 'TypeScript: main changed the declared return type; my new call uses the value → high write_skew (returns), not a signature finding'
#[test]
fn typescript_main_changed_the_declared_return_type_my_new_call_uses_the_value_high_write_skew_returns() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit("web/page.ts", "export const page = 1;", "export const page = 1;\nexport const load = (id: number) => fetchUser(id);");
    bob.edit("web/api.ts", "fetchUser(id: number): Promise<User>", "fetchUser(id: number): Promise<User[]>");
    integrate(&sb, sb.wt("b"), "b");
    let list = ws(&findings(&sb, sb.wt("a"), NONE));
    assert_eq!(list.len(), 1, "{}", pretty(&list));
    assert_eq!(list[0]["severity"], "high");
    assert_eq!(list[0]["symbols"], json!(["fetchUser (returns)"]));
    assert_eq!(list[0]["lines"], json!([4, 4]));
    assert!(
        re(r"^web/page\.ts L4: your change uses the value fetchUser returns, but main changed what fetchUser returns in web/api\.ts")
            .is_match(msg(&list[0])),
        "{}",
        msg(&list[0])
    );
}

// TS: 'TypeScript: a call that takes the value apart, or ignores it, is not judged'
#[test]
fn typescript_a_call_that_takes_the_value_apart_or_ignores_it_is_not_judged() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit(
        "web/page.ts",
        "export const page = 1;",
        "export const page = 1;\nexport const load = (id: number) => fetchUser(id).then((u) => u);\nexport function warm(id: number) {\n  fetchUser(id);\n}",
    );
    bob.edit("web/api.ts", "fetchUser(id: number): Promise<User>", "fetchUser(id: number): Promise<User[]>");
    integrate(&sb, sb.wt("b"), "b");
    assert_eq!(ws(&findings(&sb, sb.wt("a"), NONE)), Vec::<Value>::new());
}

// TS: 'Python: a return of unknown shape (a call taken apart) is not a change; a number to a pair is'
#[test]
fn python_a_return_of_unknown_shape_is_not_a_change_a_number_to_a_pair_is() {
    for (to, want) in [("return helper(a)[0]", 0), ("return (a * 3, a)", 1)] {
        let sb = sandbox_with(&num());
        let (alice, bob) = agents(&sb);
        alice.edit(
            "src/util.py",
            "def triple(x):\n    return foo(x) * 3\n",
            "def triple(x):\n    return foo(x) * 3\n\n\ndef sextuple(x):\n    return foo(x) * 6\n",
        );
        bob.edit("src/app.py", "return a * 3", to);
        integrate(&sb, sb.wt("b"), "b");
        let list = ws(&findings(&sb, sb.wt("a"), NONE));
        assert_eq!(list.len(), want, "{}", pretty(&list));
        if want > 0 {
            assert!(
                re(r"src/util\.py L9: your change uses the value foo returns, but main changed what foo returns \(now a pair\) in src/app\.py")
                    .is_match(msg(&list[0])),
                "{}",
                msg(&list[0])
            );
        }
    }
}

// TS: "--live: a peer's uncommitted return change vs my new call"
#[test]
fn live_a_peers_uncommitted_return_change_vs_my_new_call() {
    let sb = sandbox_with(&num());
    let (alice, bob) = agents(&sb);
    alice.edit(
        "src/util.py",
        "def triple(x):\n    return foo(x) * 3\n",
        "def triple(x):\n    return foo(x) * 3\n\n\ndef sextuple(x):\n    return foo(x) * 6\n",
    );
    bob.edit("src/app.py", "return a * 3", "return {\"value\": a * 3}");
    let list = ws(&findings(&sb, sb.wt("a"), &["--live"]));
    let w = list.first().expect("a live write skew");
    assert_eq!(w["live"], true);
    assert_eq!(w["symbols"], json!(["foo (returns)"]));
    assert!(re(r"wt-b \(b\), uncommitted, changed what foo returns \(now a dict\)").is_match(msg(w)), "{}", msg(w));
}

// ---------------------------------------------------------------- reverse write skew

// TS: 'I changed a signature; main meanwhile added a new caller my snapshot never had → high write_skew'
#[test]
fn i_changed_a_signature_main_meanwhile_added_a_new_caller_my_snapshot_never_had_high_write_skew() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    // Under automation.sync auto (the default), mascc would bring main in at alice's next tool call. This test reads
    // the findings before any sync.
    local_policy(&sb, &policy_json(&[(policy::SYNC, json!("advise"))]));
    // bob adds a new caller of foo and lands first
    bob.edit(
        "src/util.py",
        "def triple(x):\n    return foo(x) * 3\n",
        "def triple(x):\n    return foo(x) * 3\n\n\ndef quad(x):\n    return foo(x) * 4\n",
    );
    integrate(&sb, sb.wt("b"), "b");
    // alice changes foo's signature and updates the callers she can see (bar, triple), not quad
    alice.edit("src/app.py", "def foo(a):", "def foo(a, k):");
    alice.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1, 1) + foo(2, 1)");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x, 1) * 3");
    let list = ws(&findings(&sb, sb.wt("a"), NONE));
    let rev = list.iter().find(|f| f["path"] == "src/app.py").unwrap_or_else(|| panic!("{}", pretty(&list)));
    assert_eq!(rev["severity"], "high");
    assert_eq!(rev["symbols"], json!(["foo (signature)"]));
    assert!(
        re(r"you changed foo's signature .* but main added code using foo in src/util\.py L\d+-\d+ that your snapshot didn't have").is_match(msg(rev)),
        "{}",
        msg(rev)
    );
}

// TS: '--live: a peer is adding a caller of a function whose signature I am changing'
#[test]
fn live_a_peer_is_adding_a_caller_of_a_function_whose_signature_i_am_changing() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    bob.edit(
        "src/util.py",
        "def triple(x):\n    return foo(x) * 3\n",
        "def triple(x):\n    return foo(x) * 3\n\n\ndef quad(x):\n    return foo(x) * 4\n",
    );
    alice.edit("src/app.py", "def foo(a):", "def foo(a, k):");
    assert_eq!(ws(&findings(&sb, sb.wt("a"), NONE)).len(), 0);
    let live: Vec<Value> =
        ws(&findings(&sb, sb.wt("a"), &["--live"])).into_iter().filter(|f| f["live"] == true && f["path"] == "src/app.py").collect();
    assert_eq!(live.len(), 1);
    assert!(re(r"wt-b \(b\), uncommitted, added code using foo in src/util\.py").is_match(msg(&live[0])), "{}", msg(&live[0]));
}

// ---------------------------------------------------------------- symbol-aware conflicts

// TS: 'disjoint lines inside the same function are upgraded to medium and name the function'
#[test]
fn disjoint_lines_inside_the_same_function_are_upgraded_to_medium_and_name_the_function() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit("src/app.py", "def foo(a):", "def foo(a):  # alice");
    bob.edit("src/app.py", "return a * RATE", "return a * RATE * 1");
    integrate(&sb, sb.wt("b"), "b");
    let all = findings(&sb, sb.wt("a"), NONE);
    let ww = &only(&all, finding::WW, None)[0];
    assert_eq!(ww["severity"], "medium");
    assert!(re("both inside foo").is_match(msg(ww)), "{}", msg(ww));
    assert_eq!(sorted_symbols(ww), vec!["foo (body)", "foo (signature)"]);
}

// TS: 'disjoint lines in different functions stay low'
#[test]
fn disjoint_lines_in_different_functions_stay_low() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.edit("src/app.py", "return a * RATE", "return a * RATE  # a");
    bob.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(3)");
    integrate(&sb, sb.wt("b"), "b");
    assert_eq!(only(&findings(&sb, sb.wt("a"), NONE), finding::WW, None)[0]["severity"], "low");
}

// TS: 'stale reads name the changed symbol and facet'
#[test]
fn stale_reads_name_the_changed_symbol_and_facet() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    bob.edit("src/app.py", "return a * RATE", "return a * RATE * 2");
    integrate(&sb, sb.wt("b"), "b");
    let list = only(&findings(&sb, sb.wt("a"), NONE), finding::STALE_READ, None);
    let s = list.first().expect("a stale read");
    assert_eq!(s["symbols"], json!(["foo (body)"]));
    assert!(re("— your change uses foo, whose body changed").is_match(msg(s)), "{}", msg(s));
}

// ---- symbol-aware stale-read severity (landing.stale_reads: "symbol")

fn stale_app(sb: &Sandbox) -> Value {
    let s = only(&findings(sb, sb.wt("a"), NONE), finding::STALE_READ, Some("src/app.py"));
    assert_eq!(s.len(), 1, "{}", pretty(&s));
    s[0].clone()
}

// TS: 'medium: my changed lines call a function whose body main changed; high under symbol-strict'
#[test]
fn stale_read_severity_medium_my_changed_lines_call_a_function_whose_body_main_changed_high_under_symbol_strict() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py");
    // A call of app's bar: imported from app.
    alice.edit("src/util.py", "from app import foo", "from app import foo, bar");
    alice.edit("src/util.py", "return foo(x) * 3", "return bar() * x");
    bob.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(3)");
    integrate(&sb, sb.wt("b"), "b");
    let s = stale_app(&sb);
    assert_eq!(s["severity"], "medium", "its interface is unchanged: behaviour is for the checks");
    assert_eq!(s["precision"], "symbol");
    assert_eq!(s["symbols"], json!(["bar (body)"]));
    assert_eq!(s["otherLines"], json!([9, 9]));
    assert!(re("— your change uses bar, whose body changed").is_match(msg(&s)), "{}", msg(&s));
    local_policy(&sb, &policy_json(&[(policy::STALE_READS, json!("symbol-strict"))]));
    let strict = stale_app(&sb);
    assert_eq!(strict["severity"], "high");
    assert!(re("— your change uses bar$").is_match(msg(&strict)), "{}", msg(&strict));
}

// TS: "medium: I read the changed function's lines, but my change does not use it"
#[test]
fn stale_read_severity_medium_i_read_the_changed_functions_lines_but_my_change_does_not_use_it() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    read_lines(&alice, "src/app.py", 8, 2); // bar, L8-9
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    bob.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(3)");
    integrate(&sb, sb.wt("b"), "b");
    let s = stale_app(&sb);
    assert_eq!(s["severity"], "medium");
    assert_eq!(json!([s["lines"], s["otherLines"]]), json!([[8, 9], [9, 9]]));
    assert!(re("you read bar, but your change doesn't use it$").is_match(msg(&s)), "{}", msg(&s));
}

// TS: 'low: a whole-file read, and main changed only a function my change does not use'
#[test]
fn stale_read_severity_low_a_whole_file_read_and_main_changed_only_a_function_my_change_does_not_use() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4"); // uses foo, not bar
    bob.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(3)");
    integrate(&sb, sb.wt("b"), "b");
    let s = stale_app(&sb);
    assert_eq!(s["severity"], "low");
    assert_eq!(s["symbols"], json!(["bar (body)"]));
    assert!(re("only in bar, which your change doesn't use$").is_match(msg(&s)), "{}", msg(&s));
}

// TS: "low: main appended a new function (the benchmark's caller shape)"
#[test]
fn stale_read_severity_low_main_appended_a_new_function() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    bob.edit("src/app.py", "return foo(1) + foo(2)\n", "return foo(1) + foo(2)\n\n\ndef baz():\n    return foo(5)\n");
    integrate(&sb, sb.wt("b"), "b");
    let s = stale_app(&sb);
    assert_eq!(s["severity"], "low");
    assert_eq!(s["symbols"], json!(["baz (new)"]));
}

// TS: 'fallback: a change outside every definition (an import) keeps line-level severity'
#[test]
fn stale_read_severity_fallback_a_change_outside_every_definition_keeps_line_level_severity() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    bob.edit("src/app.py", "RATE = 3\n", "import os\nRATE = 3\n");
    integrate(&sb, sb.wt("b"), "b");
    let s = stale_app(&sb);
    assert_eq!(s["severity"], "high", "whole-file read + writes, as before");
    assert_eq!(s["precision"], "lines");
}

// TS: 'fallback: a language without a parser keeps line-level severity'. Since 2026-11-26 (the text
// rule): a file without a parser is judged by its names, not its lines alone. A changed value the work does not refer
// to is reported (medium), not blocking; a key the work still names, renamed on main, blocks.
#[test]
fn stale_read_severity_fallback_a_language_without_a_parser_is_judged_by_its_names() {
    let sb = sandbox_with(&files_with(&[("conf/app.toml", "rate = 3\nname = \"x\"\n")]));
    let (alice, bob) = agents(&sb);
    alice.read("conf/app.toml");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    bob.edit("conf/app.toml", "rate = 3", "rate = 4");
    integrate(&sb, sb.wt("b"), "b");
    let list = only(&findings(&sb, sb.wt("a"), NONE), finding::STALE_READ, Some("conf/app.toml"));
    let s = &list[0];
    assert_eq!(s["severity"], "medium");
    assert_eq!(s["precision"], "names");
    // The key renamed while the work's code still names it: high.
    let sb = sandbox_with(&files_with(&[("conf/app.toml", "base_rate = 3\nname = \"x\"\n")]));
    let (alice, bob) = agents(&sb);
    alice.read("conf/app.toml");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * CONF[\"base_rate\"]");
    bob.edit("conf/app.toml", "base_rate = 3", "start_rate = 3");
    integrate(&sb, sb.wt("b"), "b");
    let list = only(&findings(&sb, sb.wt("a"), NONE), finding::STALE_READ, Some("conf/app.toml"));
    let s = &list[0];
    assert_eq!(s["severity"], "high", "{s}");
    assert!(s["message"].as_str().unwrap().contains("your change refers to `base_rate` (src/util.py:"), "{s}");
}

// TS: 'a rebase that absorbs a signature change I never read is high until I fix my use after re-reading'
#[test]
fn stale_read_severity_a_rebase_that_absorbs_a_signature_change_i_never_read_is_high_until_i_fix_my_use_after_re_reading() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py"); // sees def foo(a)
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 3\n\n\ndef twice(x):\n    return foo(foo(x))");
    commit_all(sb.wt("a"), "alice: twice");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor):");
    integrate(&sb, sb.wt("b"), "b");
    git(sb.wt("a"), &["rebase", "-q", "main"]); // her base now has bob's signature; nothing is concurrent any more
    let all = findings(&sb, sb.wt("a"), NONE);
    assert_eq!(ws(&all).len(), 0, "the rebase hid the write skew from the base → target check");
    let list = only(&all, finding::STALE_READ, Some("src/app.py"));
    let s = list.first().unwrap_or_else(|| panic!("{}", pretty(&all)));
    assert_eq!(s["severity"], "high");
    assert!(re(r"before your snapshot was synced .*foo \(signature").is_match(msg(s)), "{}", msg(s));
    alice.read("src/app.py"); // re-reading alone doesn't fix the call written before it
    let all = findings(&sb, sb.wt("a"), NONE);
    assert_eq!(only(&all, finding::STALE_READ, Some("src/app.py")).iter().filter(|f| f["severity"] == "high").count(), 1);
    alice.edit("src/util.py", "return foo(foo(x))", "return foo(foo(x, 2), 2)"); // the fix, after the re-read
    let all = findings(&sb, sb.wt("a"), NONE);
    assert_eq!(only(&all, finding::STALE_READ, Some("src/app.py")).len(), 0, "{}", pretty(&all));
}

// TS: 'a rebase that absorbs only a body change I use is not flagged'
#[test]
fn stale_read_severity_a_rebase_that_absorbs_only_a_body_change_i_use_is_not_flagged() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    commit_all(sb.wt("a"), "alice");
    bob.edit("src/app.py", "return a * RATE", "return a * RATE * 2");
    integrate(&sb, sb.wt("b"), "b");
    git(sb.wt("a"), &["rebase", "-q", "main"]);
    assert_eq!(only(&findings(&sb, sb.wt("a"), NONE), finding::STALE_READ, Some("src/app.py")).len(), 0);
}

// TS: 'landing.stale_reads: "lines" restores line-level severity'
#[test]
fn stale_read_severity_landing_stale_reads_lines_restores_line_level_severity() {
    let sb = sandbox();
    let (alice, bob) = agents(&sb);
    local_policy(&sb, &policy_json(&[(policy::STALE_READS, json!("lines"))]));
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * 3", "return foo(x) * 4");
    bob.edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(3)");
    integrate(&sb, sb.wt("b"), "b");
    let s = stale_app(&sb);
    assert_eq!(s["severity"], "high");
    assert_eq!(s["precision"], "lines");
}

// Seen in use: the outgoing check on a branch that deletes ~900 files spent 20+ minutes on one candidate (one search of
// the tree per deleted definition). Definitions whose names nothing outside the deletion spells cost nothing more, and
// past a time budget (MASCC_BREAKS_BUDGET_MS) the check stops and says "not checked: too large" as a warning, never by
// blocking. A deleted function main still calls is still a break.
#[test]
fn a_large_deletion_is_checked_quickly_and_past_its_budget_warns_instead_of_hanging() {
    let n = 300;
    let mut files: Vec<(String, String)> = (0..n)
        .map(|i| {
            let body: String = (0..8).map(|j| format!("export function f{i}_{j}(a: number): number {{\n  return a + {j};\n}}\n\n")).collect();
            (format!("web/old/m{i}.ts"), format!("import {{ f{}_0 }} from './m{}';\n\n{body}", (i + 1) % n, (i + 1) % n))
        })
        .collect();
    files.push(("web/keep.ts".into(), "export const keep = 1;\n".into()));
    files.push(("README.md".into(), "# demo\n".into()));
    let run = |budget: Option<&str>, caller: bool| {
        let sb = Sandbox::with(RepoOptions::new().files(&files).workspaces(&["a"]));
        if let Some(b) = budget {
            sb.set_env("MASCC_BREAKS_BUDGET_MS", b);
        }
        sb.write_file(&sb.main, "README.md", "# demo\n\nmore\n");
        if caller {
            sb.write_file(&sb.main, "web/keep.ts", "import { f7_3 } from './old/m7';\n\nexport const keep = f7_3(1);\n");
        }
        commit_all(&sb.main, "main moves on");
        git(sb.wt("a"), &["rm", "-q", "-r", "web/old"]);
        commit_all(sb.wt("a"), "delete the old web");
        let t0 = std::time::Instant::now();
        let out = sb.mascc(&argv![cmd::LAND], sb.wt("a"));
        (out, t0.elapsed())
    };
    let (out, took) = run(None, false);
    assert_eq!(out.code, land::exit::LANDED, "{}{}", out.stdout, out.stderr);
    assert!(took < std::time::Duration::from_secs(60), "{n} deleted files took {took:?}");
    let (out, _) = run(Some("0"), false);
    assert_eq!(out.code, land::exit::LANDED, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("not checked: too large"), "{}", out.stdout);
    let (out, _) = run(None, true);
    assert_eq!(out.code, land::exit::REJECTED, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("f7_3"), "{}", out.stdout);
}
