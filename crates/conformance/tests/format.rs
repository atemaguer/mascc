//! Conformance: `mascc check` as a linter: exit codes (0 / 1 / 2), text diagnostics (`file:line:col  severity  message
//! [kind]`, the fix hint below), --json, --format json and --format sarif.

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const APP: &str = "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n";

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

/// alice and bob change the same line; bob's change reaches main first: alice has a high ww finding.
fn conflicting() -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/app.py", APP)]));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    alice.read("src/app.py");
    alice.edit("src/app.py", "def foo(a):", "def double(a):");
    ClaudeAgent::new(&sb, "bob", sb.wt("b")).edit("src/app.py", "def foo(a):", "def foo(a, factor=2):");
    git(sb.wt("b"), &["add", "-A"]);
    git(sb.wt("b"), &["commit", "-q", "-m", "bob"]);
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    sb
}

// describe: 'conformance: check exit codes and formats'

// TS: '0 with no blocking finding'
#[test]
fn zero_with_no_blocking_finding() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/app.py", APP)]));
    ClaudeAgent::new(&sb, "alice", sb.wt("a")).edit("src/app.py", "return a * 2", "return a * 3");
    let out = sb.mascc(cmd::CHECK, sb.wt("a"));
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(re("no conflicts under snapshot isolation").is_match(&out.stdout), "{}", out.stdout);
    let j = sb.mascc(&argv![cmd::CHECK, "--json"], sb.wt("a"));
    assert_eq!(j.code, 0);
    let parsed: Value = serde_json::from_str(&j.stdout).unwrap();
    assert_eq!(parsed["blocking"], 0);
}

/// Every work's block ends with its verdict (an agent reads the last lines): findings that don't block say so too.
#[test]
fn findings_none_of_which_block_end_the_block_with_that_verdict() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/app.py", APP)]));
    ClaudeAgent::new(&sb, "alice", sb.wt("a")).edit("src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(3)");
    ClaudeAgent::new(&sb, "bob", sb.wt("b")).edit("src/app.py", "return a * 2", "return a * 3");
    git(sb.wt("b"), &["add", "-A"]);
    git(sb.wt("b"), &["commit", "-q", "-m", "bob"]);
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    let out = sb.mascc(cmd::CHECK, sb.wt("a"));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(re(r"(?m)^  src/app\.py:\S+  low  .*\[ww\]$").is_match(&out.stdout), "{}", out.stdout);
    let last = out.stdout.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default();
    assert!(re(r"^  \d+ findings?, none blocking \(landing would not be rejected for them\)$").is_match(last), "{}", out.stdout);
}

// TS: '1 with a blocking finding: text, --json, --format json and --format sarif; 0 with validation off'
#[test]
fn one_with_a_blocking_finding_text_json_format_json_and_format_sarif_zero_with_validation_off() {
    let sb = conflicting();
    let text = sb.mascc(cmd::CHECK, sb.wt("a"));
    assert_eq!(text.code, 1, "{}", text.stderr);
    assert!(re(r"(?m)^ {2}src/app\.py:1:1 {2}high {2}you changed L1 and main changed L1.* {2}\[ww\]$").is_match(&text.stdout), "{}", text.stdout);
    assert!(
        re(r"(?m)^ {6}fix: bring the integration branch into your workspace \(git merge --autostash main\)").is_match(&text.stdout),
        "{}",
        text.stdout
    );
    assert!(re(r"\d+ blocking findings? \(landing would be rejected\)").is_match(&text.stdout), "{}", text.stdout);

    let j = sb.mascc(&argv![cmd::CHECK, "--json"], sb.wt("a"));
    assert_eq!(j.code, 1);
    let parsed: Value = serde_json::from_str(&j.stdout).unwrap();
    assert!(parsed["blocking"].as_i64().unwrap() >= 1);
    assert!(findings_of(&parsed).iter().any(|f| f["kind"] == finding::WW));
    // The same output, but for the store revision it was computed at: the run before advanced it.
    let sans_revision = |s: &str| re(r#""(revision|asOf)": \d+"#).replace_all(s, "\"$1\": 0").into_owned();
    assert_eq!(sans_revision(&sb.mascc(&argv![cmd::CHECK, "--format", "json"], sb.wt("a")).stdout), sans_revision(&j.stdout));

    let sarif = sb.mascc(&argv![cmd::CHECK, "--format", "sarif"], sb.wt("a"));
    assert_eq!(sarif.code, 1);
    let log: Value = serde_json::from_str(&sarif.stdout).unwrap();
    assert_eq!(log["version"], "2.1.0");
    let ww = log["runs"][0]["results"].as_array().unwrap().iter().find(|x| x["ruleId"] == finding::WW).cloned();
    let ww = ww.expect("a ww result");
    assert_eq!(ww["level"], "error");
    assert_eq!(ww["properties"]["blocking"], true);

    // --exit-code is still accepted, and changes nothing.
    assert_eq!(sb.mascc(&argv![cmd::CHECK], sb.wt("a")).code, 1);
    // With validation off (landing.validate: false), nothing blocks.
    write_local_policy(&sb, &json!({"landing": {"validate": false}}));
    let off = sb.mascc(cmd::CHECK, sb.wt("a"));
    assert_eq!(off.code, 0, "{}{}", off.stdout, off.stderr);
    assert!(re(r"\[ww\]").is_match(&off.stdout), "{}", off.stdout);
}

// TS: '2 on wrong usage; --help is 0'
#[test]
fn two_on_wrong_usage_help_is_zero() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/app.py", APP)]));
    let cases: &[&[&str]] = &[&["--bogus"], &["--format", "xml"], &["--json", "--format", "sarif"], &["--min-severity", "low"], &["--txn", "999"]];
    for args in cases {
        assert_eq!(sb.mascc(&argv![cmd::CHECK, *args], sb.wt("a")).code, 2, "{}", args.join(" "));
    }
    assert_eq!(sb.mascc(&argv![cmd::CHECK, "--help"], sb.wt("a")).code, 0);
}

// describe: 'conformance: where a diagnostic points, what blocks, and SARIF's rules (was test/check-format.test.ts)'

/// alice changes foo's signature in wt-a (and updates its calls), while a second session works in her workspace and she
/// runs an opaque shell command; bob's new call of the old foo reaches main: an outgoing and an incoming write_skew,
/// a whole-work isolation_violation (medium) and an opaque exec (info).
fn scene() -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&[
        ("src/app.py", APP),
        ("src/m.py", "from app import foo\n\n\ndef m():\n    return 1\n"),
        ("README.md", "# d\n"),
    ]));
    let alice = ClaudeAgent::new(&sb, "alice-session", sb.wt("a"));
    let carl = ClaudeAgent::new(&sb, "carl-session", sb.wt("a"));
    alice.read("src/app.py");
    alice.edit("src/app.py", "def foo(a):\n    return a * 2", "def foo(a, b):\n    return a * b");
    alice.edit("src/app.py", "foo(1) + foo(2)", "foo(1, 1) + foo(2, 1)");
    carl.read("README.md");
    alice.bash("python gen.py", String::new);
    ClaudeAgent::new(&sb, "bob-session", sb.wt("b")).edit("src/m.py", "    return 1", "    x = 1\n    return foo(x)");
    git(sb.wt("b"), &["add", "-A"]);
    git(sb.wt("b"), &["commit", "-q", "-m", "bob"]);
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    sb
}

// TS: 'an outgoing write_skew is at its first call; a whole-work finding at ".", line 1; SARIF has one rule per kind'
#[test]
fn an_outgoing_write_skew_is_at_its_first_call_a_whole_work_finding_at_dot_line_1_sarif_has_one_rule_per_kind() {
    let sb = scene();
    let text = sb.mascc(cmd::CHECK, sb.wt("a"));
    assert_eq!(text.code, 1, "{}", text.stderr);
    assert!(
        re(r"(?m)^ {2}src/app\.py:6:1 {2}high {2}main has a call of foo that your change breaks .*src/m\.py:6 does not pass b.* {2}\[write_skew\]\n {6}fix: update src/m\.py:6 in your work")
            .is_match(&text.stdout),
        "{}",
        text.stdout
    );
    assert!(re(r"(?m)^ {2}src/app\.py:1:1 {2}high {2}you changed foo's signature .* {2}\[write_skew\]$").is_match(&text.stdout), "{}", text.stdout);
    assert!(
        re(r"(?m)^ {2}\.:1:1 {2}medium {2}sessions alice-se and carl-ses worked concurrently in workspace wt-a.* {2}\[isolation_violation\]$")
            .is_match(&text.stdout),
        "{}",
        text.stdout
    );

    let log: Value = serde_json::from_str(&sb.mascc(&argv![cmd::CHECK, "--format", "sarif"], sb.wt("a")).stdout).unwrap();
    let runs = log["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run["tool"]["driver"]["name"], "mascc");
    let rules = run["tool"]["driver"]["rules"].as_array().unwrap();
    let ids: Vec<String> = rules.iter().map(|r| r["id"].as_str().unwrap().to_string()).collect();
    let mut uniq = ids.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(ids, uniq, "one rule per kind, sorted");
    for kind in [finding::WRITE_SKEW, finding::ISOLATION_VIOLATION] {
        assert!(ids.iter().any(|i| i == kind), "{}", ids.join(","));
    }
    for r in rules {
        assert!(re(r"docs/concepts\.md#findings$").is_match(r["helpUri"].as_str().unwrap()), "{}", r["helpUri"]);
    }
    let results = run["results"].as_array().unwrap();
    for r in results {
        assert_eq!(ids[r["ruleIndex"].as_u64().unwrap() as usize], r["ruleId"].as_str().unwrap());
    }
    let at: Vec<Value> = results
        .iter()
        .filter(|r| r["ruleId"] != finding::OPAQUE)
        .map(|r| {
            let loc = &r["locations"][0]["physicalLocation"];
            json!([r["ruleId"], r["level"], loc["artifactLocation"]["uri"], loc["region"]])
        })
        .collect();
    assert_eq!(
        at,
        vec![
            json!([finding::WRITE_SKEW, "error", "src/app.py", {"startLine": 6, "startColumn": 1}]),
            json!([finding::WRITE_SKEW, "error", "src/app.py", {"startLine": 1, "startColumn": 1, "endLine": 2}]),
            json!([finding::ISOLATION_VIOLATION, "warning", ".", {"startLine": 1, "startColumn": 1}]),
        ]
    );
}

// TS: 'what blocks: a rule at "error" from its min_severity; never an opaque or info finding; nothing with validation off'
#[test]
fn what_blocks_a_rule_at_error_from_its_min_severity_never_an_opaque_or_info_finding_nothing_with_validation_off() {
    let sb = scene();
    let blocking = || sb.json_codes(cmd::CHECK, sb.wt("a"), &[0, 1])["blocking"].as_i64().unwrap();
    let base = blocking();
    assert!(base >= 1);
    write_local_policy(&sb, &json!({"rules": {"isolation_violation": ["error", {"min_severity": "medium"}]}}));
    assert_eq!(blocking(), base + 1, "a medium finding blocks from min_severity medium");
    write_local_policy(&sb, &json!({"rules": {"opaque": ["error", {"min_severity": "low"}]}}));
    assert_eq!(blocking(), base, "opaque (info) never blocks");
    assert!(findings_of(&sb.json_codes(cmd::CHECK, sb.wt("a"), &[0, 1]))
        .iter()
        .any(|f| f["kind"] == finding::OPAQUE && f["severity"] == "info"));
    write_local_policy(&sb, &json!({"landing": {"validate": false}}));
    assert_eq!(blocking(), 0);
}
