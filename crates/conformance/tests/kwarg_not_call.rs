//! Conformance: a keyword argument, an object key or an attribute named like a function the work removes is no call of
//! it. Replays the landing of mascc/drop-compat (2026-12-08), rejected with write_skew "sdk/python/tests/
//! test_board_live.py: main has 11 calls of kind that your change breaks (you removed kind)": the work removed
//! `def kind(name)` from the test file, and the "calls" were `b.items.post(ch, 'hello', kind='note')`. A real call of
//! the removed function still breaks.

use std::fs;

use mascc_conformance::scenario::{commit_all, land, LandResult, NO_ARGS};
use mascc_conformance::*;
use serde_json::json;

const PY: &str = "def state(name):\n    return name.upper()\n\n\ndef kind(name):\n    return name.lower()\n\n\ndef post(ch, text, kind=None):\n    return (ch, text, kind)\n\n\ndef test_post():\n    assert post(1, 'hi', kind='note')\n";
const TS: &str = "export function state(name: string): string {\n  return name.toUpperCase();\n}\n\nexport function kind(name: string): string {\n  return name.toLowerCase();\n}\n\nexport function post(o: { text: string; kind?: string }): string {\n  return o.text;\n}\n\nexport const first = post({ text: 'hi', kind: 'note' });\n";

fn team(path: &str, text: &str) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&[(path, text), ("README.md", "# demo\n")]).workspaces(&["a"]));
    let policy = json!({
        "version": 1, "landing": {"scope": "whole"}, "automation": {"boundaries": "manual", "landing": "manual", "sync": "advise"},
    });
    fs::write(sb.store_path().parent().unwrap().join("policy.json"), to_json(&policy)).unwrap();
    sb
}

/// Main adds `more` to the file; work a removes the definition of `kind` from it; work a lands.
fn remove_kind(path: &str, text: &str, def: &str, more: &str) -> LandResult {
    let sb = team(path, text);
    sb.write_file(&sb.main, path, &format!("{text}{more}"));
    commit_all(&sb.main, "main: more uses");
    let wt = sb.wt("a");
    assert!(text.contains(def));
    fs::write(wt.join(path), text.replace(def, "")).unwrap();
    commit_all(&wt, "remove kind");
    land(&sb, &wt, NO_ARGS)
}

fn pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).unwrap()
}

const PY_DEF: &str = "def kind(name):\n    return name.lower()\n\n\n";
const TS_DEF: &str = "export function kind(name: string): string {\n  return name.toLowerCase();\n}\n\n";

#[test]
fn a_python_keyword_argument_or_attribute_named_like_a_removed_function_is_no_call_of_it() {
    let more = "\n\nclass B:\n    kind = 'x'\n\n\ndef test_more():\n    b = B()\n    assert post(2, 'a', kind='ask')\n    assert post(3, 'b', kind=b.kind)\n    assert b.kind == 'x'\n";
    let res = remove_kind("tests/test_live.py", PY, PY_DEF, more);
    assert_eq!(res.result, land::LANDED, "{}", pretty(&res.raw));
}

#[test]
fn a_python_call_of_the_removed_function_still_breaks() {
    let more = "\n\ndef test_more():\n    assert post(2, 'a', kind=kind('ASK'))\n";
    let res = remove_kind("tests/test_live.py", PY, PY_DEF, more);
    assert_eq!(res.result, land::REJECTED, "{}", pretty(&res.raw));
    assert!(
        res.blocking.iter().any(|f| f["kind"] == json!("write_skew") && f["message"].as_str().unwrap_or("").contains("a call of kind")),
        "{}",
        to_json(&json!(res.blocking))
    );
}

#[test]
fn a_typescript_object_key_or_property_named_like_a_removed_function_is_no_call_of_it() {
    let more = "\nexport const second = post({ text: 'a', kind: 'ask' });\nconst o = { kind: 'x' };\nexport const third = post({ text: 'b', kind: o.kind });\n";
    let res = remove_kind("src/live.ts", TS, TS_DEF, more);
    assert_eq!(res.result, land::LANDED, "{}", pretty(&res.raw));
}

#[test]
fn a_typescript_call_of_the_removed_function_still_breaks() {
    let more = "\nexport const second = post({ text: 'a', kind: kind('ASK') });\n";
    let res = remove_kind("src/live.ts", TS, TS_DEF, more);
    assert_eq!(res.result, land::REJECTED, "{}", pretty(&res.raw));
    assert!(
        res.blocking.iter().any(|f| f["kind"] == json!("write_skew") && f["message"].as_str().unwrap_or("").contains("a call of kind")),
        "{}",
        to_json(&json!(res.blocking))
    );
}
