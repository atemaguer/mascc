//! Parity with the recorded outputs of the shell parser: analyze_shell and lex on every string of the recorded
//! shell and automation tests, argv arrays, and parse_search_output (frozen fixtures, tests/common).

mod common;

use common::{fixture, Check};
use mascc_stig_lang::livesymbols::inserted_text;
use mascc_stig_lang::shell::{analyze_shell, lex, parse_search_output, Command};
use serde_json::json;

#[test]
fn shell_parity() {
    let want = fixture("shell");
    let mut check = Check::new("shell");
    for x in want["lines"].as_array().unwrap() {
        let line = x["line"].as_str().unwrap();
        check.eq(|| format!("analyzeShell {line:?}"), &serde_json::to_value(analyze_shell(Command::Line(line))).unwrap(), &x["analysis"]);
        check.eq(|| format!("lex {line:?}"), &serde_json::to_value(lex(line)).unwrap(), &x["lex"]);
    }
    for x in want["arrays"].as_array().unwrap() {
        let argv: Vec<&str> = x["argv"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        check.eq(|| format!("analyzeShell {argv:?}"), &serde_json::to_value(analyze_shell(Command::Argv(&argv))).unwrap(), &x["analysis"]);
    }
    for x in want["searchOutput"].as_array().unwrap() {
        let s = x["stdout"].as_str().unwrap();
        check.eq(|| format!("parseSearchOutput {s:?}"), &serde_json::to_value(parse_search_output(s, None)).unwrap(), &x["plain"]);
        check.eq(|| format!("parseSearchOutput single {s:?}"), &serde_json::to_value(parse_search_output(s, Some("only.py"))).unwrap(), &x["single"]);
    }
    check.finish();
}

#[test]
fn inserted_text_parity() {
    let want = fixture("inserted");
    let mut check = Check::new("insertedText");
    for x in want.as_array().unwrap() {
        let got = inserted_text(x["tool"].as_str(), x["input"].as_str());
        check.eq(|| format!("insertedText {x}"), &json!(got), &x["text"]);
    }
    check.finish();
}
