//! Conformance: the path rules and the validation of a policy file, through `mascc policy test --json`, `policy show
//! --json` and `policy validate`: glob semantics, which rule decides (the last match wins; on_conflict and lease_ttl
//! fall back to the policy), defaults, and every validation error (named by file and JSON path). policy.rs has
//! presets, rules, layering, renamed keys and the commands end to end.
//!
//! Each test has its own sandbox (no workspaces), so the tests run in parallel and in any order.

use std::fs;
use std::path::PathBuf;

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

struct P {
    sb: Sandbox,
}

impl P {
    fn new() -> P {
        P { sb: Sandbox::with(RepoOptions::new().workspaces(&[])) }
    }

    fn repo_policy(&self) -> PathBuf {
        self.sb.main.join(".mascc").join("policy.json")
    }

    /// Write the repo policy: a JSON value as `JSON.stringify` writes it.
    fn write_policy(&self, policy: &Value) {
        let f = self.repo_policy();
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, to_json(policy)).unwrap();
    }

    /// `policy test --json` of these paths (relative to the workspace root).
    fn rule_test(&self, paths: &[&str]) -> Vec<Value> {
        let v = self.sb.json(&argv![cmd::POLICY, "test", paths], &self.sb.main);
        v.as_array().expect("an array").clone()
    }

    /// A glob as the only path rule (deny): which paths it matches.
    fn matches(&self, glob: &str, yes: &[&str], no: &[&str]) {
        self.write_policy(&json!({"version": 1, "path_rules": [{"paths": [glob], "on_conflict": "deny"}]}));
        let all: Vec<&str> = yes.iter().chain(no).copied().collect();
        let r = self.rule_test(&all);
        for (i, p) in yes.iter().enumerate() {
            assert_eq!(r[i]["ruleIndex"], json!(0), "{glob} should match {p}");
        }
        for (i, p) in no.iter().enumerate() {
            assert_eq!(r[yes.len() + i]["ruleIndex"], Value::Null, "{glob} should not match {p}");
        }
    }

    /// `policy validate` of this repo policy: '' when valid, else the error with the file's path taken off.
    fn err(&self, policy: &Value) -> String {
        self.write_policy(policy);
        let r = self.sb.mascc(&argv![cmd::POLICY, "validate"], &self.sb.main);
        if r.code == 0 {
            return String::new();
        }
        assert_eq!(r.code, 2, "{}", r.stderr);
        let prefix = format!("{}: ", self.repo_policy().s());
        assert!(r.stderr.starts_with(&prefix), "the error names the file: {}", r.stderr);
        r.stderr[prefix.len()..].trim_end().to_string()
    }

    /// The effective policy with this repo policy.
    fn show(&self, policy: &Value) -> Value {
        self.write_policy(policy);
        self.sb.json(&argv![cmd::POLICY, "show"], &self.sb.main)
    }
}

fn assert_match(text: &str, re: &str) {
    assert!(Regex::new(re).unwrap().is_match(text), "{text:?} does not match /{re}/");
}

fn assert_match_msg(text: &str, re: &str, msg: &str) {
    assert!(Regex::new(re).unwrap().is_match(text), "{msg}: {text:?} does not match /{re}/");
}

// ---------------------------------------------------------------- conformance: path rule globs (policy test)

// TS: '* stays within one segment'
#[test]
fn star_stays_within_one_segment() {
    let p = P::new();
    p.matches("src/*.ts", &["src/a.ts", "src/.ts"], &["src/a/b.ts", "src/a.tsx", "lib/src/a.ts", "src/a.ts/x"]);
    p.matches("src/*/x.ts", &["src/a/x.ts"], &["src/x.ts", "src/a/b/x.ts"]);
}

// TS: '** matches any number of segments, including zero'
#[test]
fn double_star_matches_any_number_of_segments_including_zero() {
    let p = P::new();
    p.matches("migrations/**", &["migrations/001.sql", "migrations/a/b/c.sql"], &["migrations", "migrationsx/a", "db/migrations/a"]);
    p.matches("src/**/test.ts", &["src/test.ts", "src/a/test.ts", "src/a/b/test.ts"], &["src/atest.ts", "test.ts", "src/a/test.tsx"]);
    p.matches("**/fixtures/*.json", &["fixtures/a.json", "x/y/fixtures/a.json"], &["fixtures/a/b.json", "xfixtures/a.json"]);
    p.matches("**", &["a", "a/b/c"], &[]);
}

// TS: '? matches exactly one non-slash character'
#[test]
fn question_mark_matches_exactly_one_non_slash_character() {
    let p = P::new();
    p.matches("v?.txt", &["v1.txt", "va.txt"], &["v.txt", "v12.txt", "v/.txt"]);
    p.matches("a/?", &["a/b"], &["a/bc", "a"]);
}

// TS: 'a trailing slash means everything under the directory'
#[test]
fn a_trailing_slash_means_everything_under_the_directory() {
    let p = P::new();
    p.matches("docs/", &["docs/a.md", "docs/x/y.md"], &["docs", "docsx/a.md", "sub/docs/a.md"]);
    p.matches("src/gen/", &["src/gen/a.ts"], &["src/genx/a.ts", "gen/a.ts"]);
}

// TS: 'a pattern without a slash matches the basename at any depth'
#[test]
fn a_pattern_without_a_slash_matches_the_basename_at_any_depth() {
    let p = P::new();
    p.matches("*.sql", &["x.sql", "db/x.sql", "a/b/c/x.sql"], &["x.sql.bak", "db/x.sqlite", "x.sql/y"]);
    p.matches("Makefile", &["Makefile", "sub/Makefile"], &["Makefile.am", "xMakefile", "sub/Makefile/x"]);
}

// TS: 'patterns with a slash are anchored to the workspace root'
#[test]
fn patterns_with_a_slash_are_anchored_to_the_workspace_root() {
    let p = P::new();
    p.matches("src/app.py", &["src/app.py"], &["lib/src/app.py", "src/app.pyc", "xsrc/app.py"]);
    p.matches("/top.txt", &["top.txt"], &["a/top.txt"]);
}

// TS: 'regex metacharacters are literal; a backslash is refused'
#[test]
fn regex_metacharacters_are_literal_a_backslash_is_refused() {
    let p = P::new();
    p.matches("a.b", &["a.b"], &["axb"]);
    p.matches("f(1)+[x]{2}$^|.ts", &["f(1)+[x]{2}$^|.ts"], &["f1x.ts", "f(1)+x{2}.ts"]);
    assert_match(&p.err(&json!({"version": 1, "path_rules": [{"paths": ["back\\slash"]}]})), r"path_rules\[0\]\.paths\[0\]: use forward slashes");
}

// ---------------------------------------------------------------- conformance: which path rule decides (policy test)

// TS: 'the last matching rule wins; on_conflict and lease_ttl fall back to the policy'
#[test]
fn the_last_matching_rule_wins_on_conflict_and_lease_ttl_fall_back_to_the_policy() {
    let p = P::new();
    p.write_policy(&json!({
        "version": 1, "default_action": "ask", "lease": {"ttl": "2m"},
        "path_rules": [
            {"paths": ["src/**"], "on_conflict": "deny", "lease_ttl": "1h"},
            {"paths": ["src/gen/**", "*.snap"], "on_conflict": "record"},
            {"paths": ["src/gen/keep.ts"]},
        ],
    }));
    let r = p.rule_test(&["src/a.ts", "src/gen/x.ts", "src/x.snap", "test/y.snap", "src/gen/keep.ts", "README.md", "./src/a.ts"]);
    let got: Vec<Value> = r.iter().map(|x| json!([x["path"], x["action"], x["leaseTtlMs"], x["ruleIndex"]])).collect();
    assert_eq!(
        stable(&Value::Array(got)),
        stable(&json!([
            ["src/a.ts", "deny", 3_600_000, 0],
            ["src/gen/x.ts", "record", 120_000, 1],
            ["src/x.snap", "record", 120_000, 1],
            ["test/y.snap", "record", 120_000, 1],
            ["src/gen/keep.ts", "ask", 120_000, 2],
            ["README.md", "ask", 120_000, null],
            ["src/a.ts", "deny", 3_600_000, 0],
        ]))
    );
}

// TS: 'defaults: no rule, warn, a 30-minute lease; a minimal file keeps the defaults of unset fields'
#[test]
fn defaults_no_rule_warn_a_30_minute_lease_a_minimal_file_keeps_the_defaults_of_unset_fields() {
    let p = P::new();
    let _ = fs::remove_file(p.repo_policy());
    let got: Vec<Value> = p.rule_test(&["x"]).iter().map(|x| json!([x["action"], x["leaseTtlMs"], x["ruleIndex"]])).collect();
    assert_eq!(stable(&Value::Array(got)), stable(&json!([["warn", 1_800_000, null]])));
    let s = p.show(&json!({"version": 1, "warn": {"max_per_delivery": 7}}));
    assert_eq!(stable(&s["warn"]), stable(&json!({"enabled": true, "max_per_delivery": 7, "relevance": "auto", "uncommitted": true, "other_users": "all", "commands": "auto", "idle_after_ms": 7_200_000, "dormant_after_ms": 86_400_000, "reads_fade_after_ms": 7_200_000})));
    assert_eq!(s["source"], p.repo_policy().s());
    assert_eq!(s["default_action"], "warn");
}

// ---------------------------------------------------------------- conformance: policy validation

// TS: 'errors name the file and the JSON path'
#[test]
fn errors_name_the_file_and_the_json_path() {
    let p = P::new();
    assert_eq!(
        p.err(&json!({"version": 1, "path_rules": [{"paths": ["a"]}, {"paths": ["b"], "on_conflict": "denyy"}]})),
        "path_rules[1].on_conflict: expected one of record, warn, deny, ask, got \"denyy\""
    );
    assert_eq!(p.err(&json!({"version": 1, "warn": {"relevance": "file"}})), "warn.relevance: expected one of auto, symbol, lines, names, got \"file\"");
    assert_match(&p.err(&json!({"version": 1, "warn": {"enabled": "yes"}})), r"^warn\.enabled: expected true or false");
    assert_match(&p.err(&json!({"version": 1, "warn": {"uncommitted": "on"}})), r"^warn\.uncommitted: expected true or false");
    assert_match(&p.err(&json!({"version": 1, "default_action": 3})), r"^default_action: expected one of");
    assert_match(&p.err(&json!({"version": 1, "target": ""})), r"^target: expected a branch name");
    assert_match(&p.err(&json!({"version": 1, "target": 7})), r"^target:");
    assert_match(&p.err(&json!({"version": 1, "lease": {"ttl": "30 minutes"}})), r"^lease\.ttl: expected a duration");
    assert_match(&p.err(&json!({"version": 1, "lease": {"ttl": 30}})), r"^lease\.ttl: expected a duration string");
    assert_eq!(p.err(&json!({"version": 1, "lease": {"ttl_ms": 30}})), "lease.ttl_ms: unknown key (expected one of: ttl, unreachable, abandon_attached_after)");
    assert_match(&p.err(&json!({"version": 1, "path_rules": [{"paths": ["a"], "lease_ttl": "0m"}]})), r"^path_rules\[0\]\.lease_ttl: expected a duration");
    assert_match(&p.err(&json!({"version": 1, "path_rules": {}})), r"^path_rules: expected an array");
    assert_match(&p.err(&json!({"version": 1, "path_rules": ["a"]})), r"^path_rules\[0\]: expected an object");
    assert_match(&p.err(&json!({"version": 1, "path_rules": [{"on_conflict": "deny"}]})), r"^path_rules\[0\]\.paths: missing");
    assert_match(&p.err(&json!({"version": 1, "path_rules": [{"paths": []}]})), r"^path_rules\[0\]\.paths: expected a non-empty array");
    assert_match(&p.err(&json!({"version": 1, "path_rules": [{"paths": "a/**"}]})), r"^path_rules\[0\]\.paths: expected a non-empty array");
    assert_match(&p.err(&json!({"version": 1, "path_rules": [{"paths": ["a", 3]}]})), r"^path_rules\[0\]\.paths\[1\]: expected a non-empty glob");
    assert_match(&p.err(&json!({"version": 1, "path_rules": [{"paths": ["!a"]}]})), r"^path_rules\[0\]\.paths\[0\]: negated patterns are not supported");
    assert_match(&p.err(&json!({"version": 1, "path_rules": [{"paths": ["a\\b"]}]})), r"^path_rules\[0\]\.paths\[0\]: use forward slashes");
}

// TS: 'version is required and must be 1; the file holds an object'
#[test]
fn version_is_required_and_must_be_1_the_file_holds_an_object() {
    let p = P::new();
    assert_match(&p.err(&json!({})), r"^version: missing");
    assert_match(&p.err(&json!({"version": 2})), r"^version: unsupported version 2");
    assert_match(&p.err(&json!({"version": "1"})), r#"^version: unsupported version "1""#);
    assert_eq!(p.err(&json!([])), "expected an object, got an array");
    assert_match(&p.err(&Value::Null), r"^expected an object, got null");
}

// TS: 'warn.max_per_delivery is an integer from 1 to 20'
#[test]
fn warn_max_per_delivery_is_an_integer_from_1_to_20() {
    let p = P::new();
    for ok in [1, 5, 20] {
        assert_eq!(p.show(&json!({"version": 1, "warn": {"max_per_delivery": ok}}))["warn"]["max_per_delivery"], json!(ok));
    }
    for bad in [json!(0), json!(21), json!(2.5), json!(-1), json!("5"), Value::Null] {
        assert_match_msg(
            &p.err(&json!({"version": 1, "warn": {"max_per_delivery": bad}})),
            r"^warn\.max_per_delivery: expected an integer from 1 to 20",
            &bad.to_string(),
        );
    }
}

// TS: 'landing.stale_reads is "symbol" (default), "symbol-strict" or "lines"'
#[test]
fn landing_stale_reads_is_symbol_default_symbol_strict_or_lines() {
    let p = P::new();
    assert_eq!(p.show(&json!({"version": 1}))["landing"]["stale_reads"], "symbol");
    for ok in ["symbol", "symbol-strict", "lines"] {
        assert_eq!(p.show(&json!({"version": 1, "landing": {"stale_reads": ok}}))["landing"]["stale_reads"], ok);
    }
    for bad in [json!("symbols"), json!("file"), json!(true), Value::Null] {
        assert_match(
            &p.err(&json!({"version": 1, "landing": {"stale_reads": bad}})),
            r"^landing\.stale_reads: expected one of symbol, symbol-strict, lines, got ",
        );
    }
}

// TS: 'landing.scope is "whole", "selective" or "maximal" (default)'
#[test]
fn landing_scope_is_whole_selective_or_maximal_default() {
    let p = P::new();
    assert_eq!(p.show(&json!({"version": 1}))["landing"]["scope"], "maximal");
    for ok in ["whole", "selective", "maximal"] {
        assert_eq!(p.show(&json!({"version": 1, "landing": {"scope": ok}}))["landing"]["scope"], ok);
    }
    assert_match(
        &p.err(&json!({"version": 1, "landing": {"scope": "prefix"}})),
        r#"^landing\.scope: expected one of whole, selective, maximal, got "prefix""#,
    );
}

// TS: 'landing.contention'
#[test]
fn landing_contention() {
    let p = P::new();
    assert_eq!(
        stable(&p.show(&json!({"version": 1}))["landing"]["contention"]),
        stable(&json!({"max_wait_ms": 600_000, "starvation_after": 0, "reservation_grace_ms": 300_000}))
    );
    assert_eq!(
        stable(
            &p.show(&json!({"version": 1, "landing": {"contention": {"max_wait": "2m", "starvation_after": 3, "reservation_grace": "30s"}}}))
                ["landing"]["contention"]
        ),
        stable(&json!({"max_wait_ms": 120_000, "starvation_after": 3, "reservation_grace_ms": 30_000}))
    );
    assert_match(
        &p.err(&json!({"version": 1, "rules": {"dirty_read": ["error", {"contention": "wait"}]}})),
        r#"^rules\.dirty_read\[1\]\.contention: expected one of stall, reject, got "wait""#,
    );
    assert_match(
        &p.err(&json!({"version": 1, "landing": {"contention": {"starvation_after": -1}}})),
        r"^landing\.contention\.starvation_after: expected a whole number ≥ 0",
    );
    assert_match(&p.err(&json!({"version": 1, "landing": {"contention": {"extra": 1}}})), r"landing\.contention");
}

// TS: 'landing.reads is "snapshot", "read-committed" or "read-set" (default)'
#[test]
fn landing_reads_is_snapshot_read_committed_or_read_set_default() {
    let p = P::new();
    assert_eq!(p.show(&json!({"version": 1}))["landing"]["reads"], "read-set");
    for ok in ["snapshot", "read-committed", "read-set"] {
        assert_eq!(p.show(&json!({"version": 1, "landing": {"reads": ok}}))["landing"]["reads"], ok);
    }
    for bad in [json!("per_read"), json!("all"), json!(true), Value::Null] {
        assert_match(
            &p.err(&json!({"version": 1, "landing": {"reads": bad}})),
            r"^landing\.reads: expected one of snapshot, read-committed, read-set, got ",
        );
    }
}

// TS: 'landing.ww is "symbol" (default) or "lines"'
#[test]
fn landing_ww_is_symbol_default_or_lines() {
    let p = P::new();
    assert_eq!(p.show(&json!({"version": 1}))["landing"]["ww"], "symbol");
    for ok in ["symbol", "lines"] {
        assert_eq!(p.show(&json!({"version": 1, "landing": {"ww": ok}}))["landing"]["ww"], ok);
    }
    for bad in [json!("symbols"), json!("file"), json!(true), Value::Null] {
        assert_match(&p.err(&json!({"version": 1, "landing": {"ww": bad}})), r"^landing\.ww: expected one of symbol, lines, got ");
    }
}

/// The default of `workspaces.trace_ignore`.
const TRACE_IGNORE: [&str; 11] = ["**/__pycache__/", "*.pyc", "**/.pytest_cache/", "**/.mypy_cache/", "**/.ruff_cache/", "**/.tox/", "**/.venv/", "**/venv/", "**/node_modules/", "**/.cache/", "target/"];

// TS: 'workspaces'
#[test]
fn workspaces() {
    let p = P::new();
    assert_eq!(
        stable(&p.show(&json!({"version": 1}))["workspaces"]),
        stable(&json!({"root": null, "branch_prefix": "mascc/", "foreign_base": "reject", "shared": "warn", "allow_reads": [], "allow_writes": [], "publish_interval_ms": 1000, "trace_ignore": TRACE_IGNORE}))
    );
    assert_eq!(p.show(&json!({"version": 1, "workspaces": {"shared": "steer"}}))["workspaces"]["shared"], "steer");
    assert_match(&p.err(&json!({"version": 1, "workspaces": {"shared": "move"}})), r"^workspaces\.shared: expected one of warn, steer");
    assert_eq!(
        stable(&p.show(&json!({"version": 1, "workspaces": {"root": "../wts", "branch_prefix": "agents/", "foreign_base": "allow"}}))["workspaces"]),
        stable(&json!({"root": "../wts", "branch_prefix": "agents/", "foreign_base": "allow", "shared": "warn", "allow_reads": [], "allow_writes": [], "publish_interval_ms": 1000, "trace_ignore": TRACE_IGNORE}))
    );
    // workspaces.trace_ignore: globs of files whose traced accesses are not recorded (spec/hooks.md §11).
    assert_eq!(p.show(&json!({"version": 1, "workspaces": {"trace_ignore": ["build/"]}}))["workspaces"]["trace_ignore"], json!(["build/"]));
    assert_eq!(p.show(&json!({"version": 1, "workspaces": {"kinds": {"clone": {"trace_ignore": []}}}}))["workspaces"]["kinds"]["clone"]["trace_ignore"], json!([]));
    assert_match(&p.err(&json!({"version": 1, "workspaces": {"trace_ignore": "build/"}})), r"^workspaces\.trace_ignore: expected an array of globs");
    // workspaces.allow_reads: globs of files outside the workspace whose reads are not isolation violations.
    assert_eq!(p.show(&json!({"version": 1, "workspaces": {"allow_reads": ["/PLAN.md", ".briefs/**"]}}))["workspaces"]["allow_reads"], json!(["/PLAN.md", ".briefs/**"]));
    assert_match(&p.err(&json!({"version": 1, "workspaces": {"allow_reads": "PLAN.md"}})), r"^workspaces\.allow_reads: expected an array of globs");
    assert_match(&p.err(&json!({"version": 1, "workspaces": {"allow_reads": ["!x"]}})), r"^workspaces\.allow_reads\[0\]: negated patterns are not supported");
    // workspaces.allow_writes: the same, for writes.
    assert_eq!(p.show(&json!({"version": 1, "workspaces": {"allow_writes": ["/private/notes/**"]}}))["workspaces"]["allow_writes"], json!(["/private/notes/**"]));
    assert_match(&p.err(&json!({"version": 1, "workspaces": {"allow_writes": "notes"}})), r"^workspaces\.allow_writes: expected an array of globs");
    assert_match(&p.err(&json!({"version": 1, "workspaces": {"foreign_base": "warn"}})), r"^workspaces\.foreign_base: expected one of reject, allow");
    assert_match(&p.err(&json!({"version": 1, "workspaces": {"branch_prefix": "a b"}})), r"^workspaces\.branch_prefix: ");
    assert_match(&p.err(&json!({"version": 1, "workspaces": {"dir": "x"}})), r"^workspaces\.dir: unknown key");
    // workspaces.publish_interval: how often a clone publishes its state at most; 0 at every write.
    for (given, ms) in [(json!("2s"), 2000), (json!("250ms"), 250), (json!("0"), 0), (json!(0), 0)] {
        assert_eq!(p.show(&json!({"version": 1, "workspaces": {"publish_interval": given}}))["workspaces"]["publish_interval_ms"], ms, "{given}");
    }
    assert_eq!(p.show(&json!({"version": 1, "workspaces": {"kinds": {"clone": {"publish_interval": "3s"}}}}))["workspaces"]["kinds"]["clone"]["publish_interval_ms"], 3000);
    assert_match(&p.err(&json!({"version": 1, "workspaces": {"publish_interval": "soon"}})), r"^workspaces\.publish_interval: expected a duration");
}

// TS: 'unknown keys anywhere are errors'
#[test]
fn unknown_keys_anywhere_are_errors() {
    let p = P::new();
    assert_match(
        &p.err(&json!({"version": 1, "defualt_action": "deny"})),
        r"^defualt_action: unknown key \(expected one of: version, target",
    );
    assert_match(&p.err(&json!({"version": 1, "warn": {"enable": true}})), r"^warn\.enable: unknown key");
    assert_eq!(
        p.err(&json!({"version": 1, "path_rules": [{"paths": ["a"]}, {"paths": ["b"], "on_confilct": "deny"}]})),
        "path_rules[1].on_confilct: unknown key (expected one of: paths, on_conflict, lease_ttl)"
    );
}

// TS: 'a rule is a level or [level, { options }]'
#[test]
fn a_rule_is_a_level_or_level_options() {
    let p = P::new();
    assert_match(
        &p.err(&json!({"version": 1, "rules": {"ww": ["error", {}, 3]}})),
        r#"^rules\.ww: expected "error", "warn", "off", or \[level, \{ options \}\]"#,
    );
}

// TS: '$comment (a string or an array of strings) is allowed and ignored'
#[test]
fn comment_a_string_or_an_array_of_strings_is_allowed_and_ignored() {
    let p = P::new();
    let s = p.show(&json!({
        "$comment": ["line 1", "line 2"], "version": 1, "warn": {"$comment": "n"},
        "path_rules": [{"$comment": "why", "paths": ["a"]}], "rules": {"$comment": "r", "ww": "error"},
    }));
    assert_eq!(stable(&s["path_rules"]), stable(&json!([{"paths": ["a"]}])));
    assert_eq!(stable(&json!([s["rules"]["ww"]["level"], s["rules"]["ww"]["source"]])), stable(&json!(["error", "rules"])));
    assert_eq!(stable(&s["warn"]), stable(&json!({"enabled": true, "max_per_delivery": 5, "relevance": "auto", "uncommitted": true, "other_users": "all", "commands": "auto", "idle_after_ms": 7_200_000, "dormant_after_ms": 86_400_000, "reads_fade_after_ms": 7_200_000})));
    assert_eq!(p.err(&json!({"$comment": "one line", "version": 1})), "");
    assert_match(&p.err(&json!({"$comment": 5, "version": 1})), r"^\$comment: expected a string or an array of strings");
    assert_match(&p.err(&json!({"$comment": ["a", 1], "version": 1})), r"\$comment");
}

// TS: 'the init examples are valid: three path rules in the repo one, none in the local one'
#[test]
fn the_init_examples_are_valid_three_path_rules_in_the_repo_one_none_in_the_local_one() {
    let p = P::new();
    let sb = &p.sb;
    let _ = fs::remove_file(p.repo_policy());
    let local = sb.store_path().parent().unwrap().join("policy.json");
    let _ = fs::remove_file(&local);
    assert_eq!(sb.mascc(&argv![cmd::POLICY, "init", "--local"], &sb.main).code, 0);
    assert_eq!(sb.mascc(&argv![cmd::POLICY, "validate"], &sb.main).stdout, "ok\n");
    assert_eq!(sb.json(&argv![cmd::POLICY, "show"], &sb.main)["path_rules"].as_array().unwrap().len(), 0);
    assert_eq!(sb.mascc(&argv![cmd::POLICY, "init"], &sb.main).code, 0);
    assert_eq!(sb.mascc(&argv![cmd::POLICY, "validate"], &sb.main).stdout, "ok\n");
    assert_eq!(sb.json(&argv![cmd::POLICY, "show"], &sb.main)["path_rules"].as_array().unwrap().len(), 3);
    let _ = fs::remove_file(&local);
}
