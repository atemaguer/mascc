//! Conformance: the policy as `mascc policy` shows, tests and validates it. `policy show --json` is the effective
//! policy (defaults, the repo file .mascc/policy.json, the local file in the state directory layered on top, the
//! isolation preset and the rules); `policy test` says which path rule applies to a file; `policy validate` rejects a
//! file, naming the file and the JSON path.
//!
//! Each test has its own sandbox (the tests don't depend on each other's state), so they run in parallel and in
//! any order.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Map, Value};

fn repo_policy(sb: &Sandbox) -> PathBuf {
    repo_policy_in(&sb.main)
}

fn repo_policy_in(root: &Path) -> PathBuf {
    root.join(".mascc").join("policy.json")
}

/// Write a policy file: a JSON value as `JSON.stringify` writes it.
fn write_policy(file: &Path, policy: &Value) {
    write_policy_text(file, &to_json(policy));
}

fn write_policy_text(file: &Path, text: &str) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

/// The local policy file: policy.json next to the store, in the state directory.
fn local_policy(sb: &Sandbox) -> PathBuf {
    sb.store_path().parent().unwrap().join("policy.json")
}

/// `policy validate` of this repo policy: '' when valid, else the error with the file's path taken off.
fn validate_err(sb: &Sandbox, policy: &Value) -> String {
    let file = repo_policy(sb);
    write_policy(&file, policy);
    let r = sb.mascc(&argv![cmd::POLICY, "validate"], &sb.main);
    if r.code == 0 {
        assert_eq!(r.stdout, "ok\n");
        return String::new();
    }
    assert_eq!(r.code, 2, "{}", r.stderr);
    assert_eq!(r.stdout, "");
    let prefix = format!("{}: ", file.s());
    assert!(r.stderr.starts_with(&prefix), "the error names the file: {}", r.stderr);
    r.stderr[prefix.len()..].trim_end().to_string()
}

/// The effective policy (`policy show --json`) as it is.
fn show(sb: &Sandbox) -> Value {
    sb.json(&argv![cmd::POLICY, "show"], &sb.main)
}

/// The effective policy with this repo policy.
fn show_with(sb: &Sandbox, policy: &Value) -> Value {
    write_policy(&repo_policy(sb), policy);
    show(sb)
}

/// Each rule's level, by id.
fn levels(p: &Value) -> Value {
    let mut m = Map::new();
    for (id, r) in p["rules"].as_object().expect("rules") {
        m.insert(id.clone(), r["level"].clone());
    }
    Value::Object(m)
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

fn assert_match(text: &str, pattern: &str) {
    assert!(re(pattern).is_match(text), "{text:?} does not match /{pattern}/");
}

fn assert_eq_json(got: &Value, want: &Value) {
    assert_eq!(stable(got), stable(want));
}

/// The level of every rule but the two outside the presets (isolation_violation at error, opaque at warn).
fn with_own(levels: Value) -> Value {
    let mut m = levels.as_object().unwrap().clone();
    m.insert("isolation_violation".into(), json!("error"));
    m.insert("opaque".into(), json!("warn"));
    Value::Object(m)
}

const OWN: &[&str] = &["isolation_violation", "opaque"];

// ---------------------------------------------------------------- conformance: policy validate, the current names

fn names_sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().no_setup().workspaces(&[]))
}

#[test]
fn the_current_keys_and_values_load_and_the_defaults_use_them() {
    let sb = names_sandbox();
    assert_eq!(
        validate_err(&sb, &json!({"version": 1, "warn": {"enabled": false}, "default_action": "warn", "landing": {"scope": "whole", "warn": false}})),
        ""
    );
    let p = show(&sb);
    assert_eq_json(
        &json!([p["warn"]["enabled"], p["default_action"], p["landing"]["scope"], p["landing"]["warn"]]),
        &json!([false, "warn", "whole", false]),
    );
    assert_eq!(
        validate_err(
            &sb,
            &json!({"version": 1, "warn": {"uncommitted": false}, "landing": {"reads": "read-set"}, "automation": {"sync": "advise"}})
        ),
        ""
    );
    let p = show(&sb);
    assert_eq_json(
        &json!([p["warn"]["uncommitted"], p["landing"]["reads"], p["landing"]["reads_source"], p["automation"]["sync"]]),
        &json!([false, "read-set", "policy", "advise"]),
    );
    fs::remove_file(repo_policy(&sb)).unwrap();
    let d = show(&sb);
    assert_eq_json(&json!([d["warn"]["uncommitted"], d["landing"]["reads"], d["automation"]["sync"]]), &json!([true, "read-set", "auto"]));
}

// ---------------------------------------------------------------- conformance: policy show (presets, rules, layering, automation)

fn show_sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().workspaces(&[]))
}

// TS: 'defaults: isolation serializable; every rule at error from severity high (opaque at warn); reads read-set; dirty reads stall'
#[test]
fn defaults_isolation_serializable_every_rule_at_error_from_severity_high_reads_read_set_dirty_reads_stall() {
    let sb = show_sandbox();
    let _ = fs::remove_file(repo_policy(&sb));
    let p = show(&sb);
    assert_eq!(p["isolation"], "serializable");
    assert_eq!(p["landing"]["reads"], "read-set");
    assert_eq!(p["landing"]["validate"], true);
    assert_eq_json(
        &levels(&p),
        &with_own(json!({"ww": "error", "stale_read": "error", "dirty_read": "error", "write_skew": "error", "read_version_mismatch": "error", "phantom": "error"})),
    );
    for (id, r) in p["rules"].as_object().unwrap() {
        assert_eq!(r["options"]["min_severity"], "high", "{id}");
    }
    assert_eq!(p["rules"]["dirty_read"]["options"]["contention"], "stall");
    assert_eq!(p["rules"]["write_skew"]["options"]["direction"], "both");
}

// TS: 'presets: each preset\'s effective levels and what it checks; rules override per rule; landing.reads wins'
#[test]
fn presets_each_presets_effective_levels_and_what_it_checks_rules_override_per_rule_landing_reads_wins() {
    let sb = show_sandbox();
    let ser = show_with(&sb, &json!({"version": 1, "isolation": "serializable"}));
    assert_eq_json(
        &levels(&ser),
        &with_own(json!({"ww": "error", "stale_read": "error", "dirty_read": "error", "write_skew": "error", "read_version_mismatch": "error", "phantom": "error"})),
    );
    assert_eq!(ser["landing"]["reads"], "read-set");
    let si = show_with(&sb, &json!({"version": 1, "isolation": "snapshot"}));
    assert_eq_json(
        &levels(&si),
        &with_own(json!({"ww": "error", "stale_read": "warn", "dirty_read": "error", "write_skew": "warn", "read_version_mismatch": "warn", "phantom": "warn"})),
    );
    assert_eq!(si["landing"]["reads"], "snapshot", "snapshot validates against the snapshot");
    let rc = show_with(&sb, &json!({"version": 1, "isolation": "read-committed"}));
    assert_eq_json(
        &levels(&rc),
        &with_own(json!({"ww": "error", "stale_read": "warn", "dirty_read": "error", "write_skew": "warn", "read_version_mismatch": "warn", "phantom": "warn"})),
    );
    assert_eq!(rc["landing"]["reads"], "read-committed", "reads validated against the latest committed version");
    for p in [&ser, &si, &rc] {
        assert!(p["rules"]
            .as_object()
            .unwrap()
            .iter()
            .all(|(id, r)| r["source"] == if OWN.contains(&id.as_str()) { "default" } else { "preset" }));
    }

    // A rules entry overrides the preset for that rule only; its options merge with the defaults.
    let o = show_with(
        &sb,
        &json!({"version": 1, "isolation": "snapshot", "rules": {"write_skew": ["error", {"direction": "outgoing"}], "isolation_violation": "warn"}}),
    );
    assert_eq_json(
        &json!([o["rules"]["write_skew"]["level"], o["rules"]["write_skew"]["options"], o["rules"]["write_skew"]["source"]]),
        &json!(["error", {"min_severity": "high", "direction": "outgoing"}, "rules"]),
    );
    assert_eq!(o["rules"]["isolation_violation"]["level"], "warn");
    assert_eq_json(&json!([o["rules"]["stale_read"]["level"], o["rules"]["stale_read"]["source"]]), &json!(["warn", "preset"]));

    // An explicit landing.reads wins over the preset's.
    let r = show_with(&sb, &json!({"version": 1, "isolation": "serializable", "landing": {"reads": "snapshot"}}));
    assert_eq_json(&json!([r["landing"]["reads"], r["landing"]["reads_source"]]), &json!(["snapshot", "policy"]));
    // The local policy can change the preset of the repo policy; the repo's explicit reads stays.
    write_policy(&local_policy(&sb), &json!({"version": 1, "isolation": "read-committed"}));
    let layered = show_with(&sb, &json!({"version": 1, "landing": {"reads": "read-set"}}));
    assert_eq_json(
        &json!([layered["isolation"], layered["landing"]["reads"], layered["rules"]["stale_read"]["level"]]),
        &json!(["read-committed", "read-set", "warn"]),
    );
    fs::remove_file(local_policy(&sb)).unwrap();
}

// TS: 'rules: levels and options as written; unknown rules and options are errors'
#[test]
fn rules_levels_and_options_as_written_unknown_rules_and_options_are_errors() {
    let sb = show_sandbox();
    let p = show_with(
        &sb,
        &json!({"version": 1, "rules": {"ww": "warn", "dirty_read": ["error", {"contention": "reject"}], "write_skew": ["error", {"direction": "incoming", "min_severity": "medium"}], "phantom": ["off"]}}),
    );
    assert_eq_json(
        &levels(&p),
        &with_own(json!({"ww": "warn", "stale_read": "error", "dirty_read": "error", "write_skew": "error", "read_version_mismatch": "error", "phantom": "off"})),
    );
    assert_eq!(p["rules"]["dirty_read"]["options"]["contention"], "reject");
    assert_eq_json(
        &json!([p["rules"]["write_skew"]["options"]["direction"], p["rules"]["write_skew"]["options"]["min_severity"]]),
        &json!(["incoming", "medium"]),
    );
    assert_eq!(validate_err(&sb, &json!({"version": 1, "rules": {"ww": "fatal"}})), "rules.ww: expected one of error, warn, off, got \"fatal\"");
    assert_eq!(
        validate_err(&sb, &json!({"version": 1, "rules": {"ww": ["error", {"direction": "both"}]}})),
        "rules.ww[1].direction: unknown key (expected one of: min_severity)"
    );
    assert_match(
        &validate_err(&sb, &json!({"version": 1, "rules": {"lost_update": "error"}})),
        r"^rules\.lost_update: unknown key \(expected one of: ww, stale_read, dirty_read, write_skew, read_version_mismatch, phantom, isolation_violation, opaque",
    );
    assert_match(
        &validate_err(&sb, &json!({"version": 1, "isolation": "repeatable-read"})),
        r"^isolation: expected one of read-committed, snapshot, serializable",
    );
}

// TS: 'layering: the local policy overrides scalars and warn fields, and its path rules are appended (and win)'
#[test]
fn layering_the_local_policy_overrides_scalars_and_warn_fields_and_its_path_rules_are_appended_and_win() {
    let sb = show_sandbox();
    write_policy(
        &local_policy(&sb),
        &json!({"version": 1, "target": "develop", "warn": {"max_per_delivery": 10}, "lease": {"ttl": "2h"}, "path_rules": [{"paths": ["migrations/dev/**"], "on_conflict": "record"}]}),
    );
    let p = show_with(
        &sb,
        &json!({
            "version": 1, "target": "main", "warn": {"enabled": true, "relevance": "lines", "max_per_delivery": 3}, "default_action": "warn", "lease": {"ttl": "30m"},
            "path_rules": [{"paths": ["migrations/**"], "on_conflict": "deny", "lease_ttl": "1h"}],
        }),
    );
    assert_eq!(p["target"], "develop");
    assert_eq_json(&p["warn"], &json!({"enabled": true, "max_per_delivery": 10, "relevance": "lines", "uncommitted": true, "other_users": "all", "commands": "auto", "idle_after_ms": 7_200_000, "dormant_after_ms": 86_400_000, "reads_fade_after_ms": 7_200_000}));
    assert_eq!(p["default_action"], "warn");
    assert_eq!(p["lease"]["ttl_ms"], json!(2 * 3_600_000));
    assert_eq!(p["path_rules"].as_array().unwrap().len(), 2);
    assert_eq!(p["source"], format!("{} + {}", repo_policy(&sb).s(), local_policy(&sb).s()));
    let t = sb.json(&argv![cmd::POLICY, "test", "migrations/001.sql", "migrations/dev/x.sql", "src/a.ts"], &sb.main);
    let got: Vec<Value> = t.as_array().unwrap().iter().map(|x| json!([x["path"], x["action"], x["ruleIndex"], x["leaseTtlMs"]])).collect();
    assert_eq_json(
        &Value::Array(got),
        &json!([
            ["migrations/001.sql", "deny", 0, 3_600_000], ["migrations/dev/x.sql", "record", 1, 7_200_000], ["src/a.ts", "warn", null, 7_200_000],
        ]),
    );
    // An invalid local file fails even when the repo file is fine.
    write_policy(&local_policy(&sb), &json!({"version": 1, "default_action": "nope"}));
    let bad = sb.mascc(&argv![cmd::POLICY, "validate"], &sb.main);
    assert_eq!(bad.code, 2);
    assert!(bad.stderr.contains(local_policy(&sb).s()) && bad.stderr.contains("default_action"), "{}", bad.stderr);
    fs::remove_file(local_policy(&sb)).unwrap();
}

// TS: 'automation: defaults (assisted boundaries, landing when the session is done, sync auto), and validation'
#[test]
fn automation_defaults_assisted_boundaries_landing_when_the_session_is_done_sync_auto_and_validation() {
    let sb = show_sandbox();
    let _ = fs::remove_file(repo_policy(&sb));
    assert_eq_json(
        &show(&sb)["automation"],
        &json!({"boundaries": "assisted", "landing": "on-done", "ready_check": "validate", "green": null, "hold_ms": 0, "sync": "auto", "lander": "agent"}),
    );
    let a = show_with(&sb, &json!({"version": 1, "automation": {"boundaries": "autonomous", "landing": "auto", "hold": "2m", "green": ["make ci"]}}))
        ["automation"]
        .clone();
    assert_eq_json(&json!([a["boundaries"], a["landing"], a["hold_ms"], a["green"]]), &json!(["autonomous", "auto", 120_000, ["make ci"]]));
    assert_eq!(show_with(&sb, &json!({"version": 1, "automation": {"hold": "0s"}}))["automation"]["hold_ms"], json!(0));
    assert_eq!(show_with(&sb, &json!({"version": 1, "automation": {"landing": "on-done"}}))["automation"]["landing"], "on-done");
    assert_eq!(show_with(&sb, &json!({"version": 1, "automation": {"ready_check": "full"}}))["automation"]["ready_check"], "full");
    let e = |automation: Value| validate_err(&sb, &json!({"version": 1, "automation": automation}));
    assert_match(&e(json!({"boundaries": "always"})), r"^automation\.boundaries: expected one of manual, assisted, autonomous");
    assert_match(&e(json!({"landing": "yes"})), r"^automation\.landing: expected one of manual, auto, on-done, on-turn");
    assert_match(&e(json!({"ready_check": "tests"})), r"^automation\.ready_check: expected one of validate, full");
    assert_match(&e(json!({"lander": "mascc"})), r"^automation\.lander: expected one of agent, harness");
    assert_match(&e(json!({"green": ["("]})), r"^automation\.green\[0\]: invalid regular expression");
    assert_match(&e(json!({"green": "npm test"})), r"^automation\.green: expected an array");
    assert_match(&e(json!({"when": 1})), r"^automation\.when: unknown key");
}

// ---------------------------------------------------------------- conformance: policy show, test, init, validate

// TS: 'end to end: defaults, init, show, test, the local policy, errors, usage'
#[test]
fn end_to_end_defaults_init_show_test_the_local_policy_errors_usage() {
    let sb = Sandbox::with(
        RepoOptions::new().no_setup().workspaces(&["a"]).files(&[("migrations/001.sql", "x"), ("src/app.ts", "y"), ("README.md", "#")]),
    );
    let run = |args: &[&str], cwd: &Path| sb.mascc(&argv![cmd::POLICY, args], cwd);
    let main = sb.main.clone();
    let wt_a = sb.wt("a");
    // Defaults; works without `mascc setup`.
    let out = run(&[], &main);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_match(&out.stdout, r"source: +built-in defaults");
    assert_match(&out.stdout, r"default action: warn");
    assert_match(&out.stdout, r"lease ttl: +30m");
    assert_match(&out.stdout, r"ready check: +validate \(validation and merge; checks run only in `mascc land`\)");
    assert_match(&out.stdout, r"path rules: +\(none\)");
    assert_match(
        &out.stdout,
        r"landing check:\n  validate: +yes \(the rules below decide what blocks\)\n  strategy: +merge, timeout 10m\n  scope: +maximal\n",
    );
    assert_match(
        &out.stdout,
        r"  contention: +max wait 10m\n  validation: +reads read-set \(from isolation serializable\), write-write conflicts symbol\n",
    );
    assert_match(&out.stdout, r"isolation: +serializable ");
    assert_match(&out.stdout, r"\n  ww +error  min_severity high  \(from isolation serializable\)\n");
    assert_match(&out.stdout, r"\n  isolation_violation +error  min_severity high  \(default\)\n");
    assert!(!re(r"setup:|checks:").is_match(&out.stdout), "empty setup and checks are left out");
    assert_eq!(run(&["validate"], &main).stdout, "ok\n");
    let d = sb.json(&argv![cmd::POLICY, "show"], &sb.main);
    assert_eq!(d["source"], Value::Null);
    assert_eq_json(&d["warn"], &json!({"enabled": true, "max_per_delivery": 5, "relevance": "auto", "uncommitted": true, "other_users": "all", "commands": "auto", "idle_after_ms": 7_200_000, "dormant_after_ms": 86_400_000, "reads_fade_after_ms": 7_200_000}));
    assert_eq!(d["default_action"], "warn");
    assert_eq!(d["lease"]["ttl_ms"], json!(30 * 60_000));
    assert!(d.get("target").is_none(), "no target: {}", d["target"]);

    // init writes a valid example and refuses to overwrite.
    let out = run(&["init"], &main);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let file = repo_policy(&sb);
    assert!(file.exists());
    let out = run(&["init"], &main);
    assert_eq!(out.code, 1);
    assert_match(&out.stderr, r"already exists");
    assert_eq!(run(&["validate"], &main).code, 0);

    let out = run(&["show"], &main);
    assert_match(&out.stdout, &format!("source: +{}", regex::escape(file.s())));
    assert_match(&out.stdout, r"\[0\] migrations/\*\*, schema/\*\*  →  deny, ttl 1h");
    assert_match(&out.stdout, r"\[1\] package-lock\.json, \*\.lock  →  ask, ttl 30m \(default\)");
    let pol = sb.json(&argv![cmd::POLICY, "show"], &sb.main);
    assert_eq!(pol["path_rules"].as_array().unwrap().len(), 3);
    assert_eq!(pol["lease"]["ttl_ms"], json!(1_800_000));

    // test: relative, absolute, and from a subdirectory.
    let abs = sb.main.join("src/app.ts");
    let out = run(&["test", "migrations/001.sql", abs.s(), "sub/yarn.lock"], &main);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let lines: Vec<&str> = out.stdout.trim_end().split('\n').collect();
    assert_eq!(lines.len(), 3);
    assert_match(lines[0], r"^deny +migrations/001\.sql +path rule 0 \[migrations/\*\*, schema/\*\*\] +ttl 1h$");
    assert_match(lines[1], r"^warn +src/app\.ts +default +ttl 30m$");
    assert_match(lines[2], r"^ask +sub/yarn\.lock +path rule 1 ");
    let out = run(&["test", "001.sql"], &main.join("migrations"));
    assert_match(&out.stdout, r"^deny +migrations/001\.sql ");
    let out = run(&["test", "--json", "docs/x.md"], &main);
    assert_eq_json(
        &serde_json::from_str(&out.stdout).unwrap(),
        &json!([{"arg": "docs/x.md", "path": "docs/x.md", "action": "record", "ruleIndex": 2, "paths": ["docs/"], "leaseTtlMs": 1_800_000}]),
    );
    let out = run(&["test", "/elsewhere/file"], &main);
    assert_eq!(out.code, 1);
    assert_match(&out.stdout, r"outside the workspace");

    // The repo policy is per workspace (wt-a has no .mascc/ yet); --local is shared by all workspaces.
    assert_match(&run(&[], &wt_a).stdout, r"built-in defaults");
    // --local must not enable recording as a side effect: it requires `mascc setup` first.
    let out = run(&["init", "--local"], &wt_a);
    assert_eq!(out.code, 1);
    assert_match(&out.stderr, r"run `mascc setup`");
    assert!(sb.try_store_path().is_err(), "no state directory yet");
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--no-hooks"], &wt_a).code, 0);
    let out = run(&["init", "--local"], &wt_a);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let local_file = local_policy(&sb);
    assert!(local_file.exists());
    assert_eq!(run(&["init", "--local"], &main).code, 1);
    write_policy(&local_file, &json!({"version": 1, "path_rules": [{"paths": ["migrations/001.sql"], "on_conflict": "record"}]}));
    let out = run(&["test", "migrations/001.sql", "migrations/002.sql"], &main);
    assert_match(&out.stdout, r"(?m)^record +migrations/001\.sql +path rule 3 ");
    assert_match(&out.stdout, r"(?m)^deny +migrations/002\.sql +path rule 0 ");
    assert_match(&run(&[], &main).stdout, r" \+ .*\.mascc/repos/main-[0-9a-f]+/policy\.json");
    // Without a workspace's own repo policy, the local one alone applies.
    write_policy(&local_file, &json!({"version": 1, "default_action": "record"}));
    let wa = sb.json(&argv![cmd::POLICY, "show"], &wt_a);
    assert_eq_json(&json!([wa["default_action"], wa["source"]]), &json!(["record", local_file.s()]));

    // validate reports the error and exits 2; show/test fail the same way.
    write_policy(&file, &json!({"version": 1, "path_rules": [{"paths": ["a"]}, {"paths": ["b"], "on_conflict": "block"}]}));
    let out = run(&["validate"], &main);
    assert_eq!(out.code, 2);
    assert_eq!(out.stdout, "");
    assert_match(&out.stderr, r#"policy\.json: path_rules\[1\]\.on_conflict: expected one of record, warn, deny, ask, got "block""#);
    assert_eq!(run(&["show"], &main).code, 2);
    assert_eq!(run(&["test", "a"], &main).code, 2);
    // Invalid JSON names the file.
    write_policy_text(&file, "{ not json");
    assert!(run(&["validate"], &main).stderr.starts_with(&format!("{}: invalid JSON", file.s())));

    // Usage errors.
    assert_eq!(run(&["frob"], &main).code, 1);
    assert_eq!(run(&["test"], &main).code, 1);
    assert_eq!(run(&["--help"], &main).code, 0);
}

// TS: 'show lists the landing check settings that are set'
#[test]
fn show_lists_the_landing_check_settings_that_are_set() {
    let sb = Sandbox::with(RepoOptions::new().no_setup().workspaces(&[]));
    write_policy(
        &repo_policy(&sb),
        &json!({
            "version": 1,
            "landing": {"validate": false, "setup": ["npm ci"], "checks": ["npm test", "npm run lint"], "strategy": "rebase", "timeout": "20m", "scope": "whole", "reads": "read-committed", "stale_reads": "lines", "ww": "lines", "contention": {"max_wait": "5m", "starvation_after": 3}},
            "rules": {"dirty_read": ["error", {"contention": "reject"}]},
        }),
    );
    let out = sb.mascc(cmd::POLICY, &sb.main);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_match(
        &out.stdout,
        r"landing check:\n  validate: +no \(landing\.validate: false\)\n  setup: +npm ci\n  checks: +npm test; npm run lint\n  strategy: +rebase, timeout 20m\n  scope: +whole\n",
    );
    assert_match(
        &out.stdout,
        r"  contention: +max wait 5m, reserve after 3 rejections\n  validation: +reads read-committed \(landing\.reads: it wins over isolation serializable, which checks read-set\), write-write conflicts lines, stale reads lines\n",
    );
    assert_match(&out.stdout, r"\n  dirty_read +error  min_severity high, contention reject  \(from rules\)\n");

    let pol = sb.json(cmd::POLICY, &sb.main);
    assert_eq_json(&pol["landing"]["checks"], &json!(["npm test", "npm run lint"]));
    assert_eq!(pol["landing"]["timeout_ms"], json!(20 * 60_000));
    assert_eq!(pol["landing"]["contention"]["starvation_after"], json!(3));
}

// TS: 'outside a git repository: exit 1'
#[test]
fn outside_a_git_repository_exit_1() {
    let sb = Sandbox::with(RepoOptions::new().no_setup().workspaces(&[]));
    let d = tempfile::Builder::new().prefix("mascc-conf-nogit-").tempdir().unwrap();
    let out = sb.mascc(cmd::POLICY, d.path());
    assert_eq!(out.code, 1);
    assert_match(&out.stderr, r"not inside a git repository");
}

#[test]
fn invalid_policy_stops_explicit_commands_before_using_defaults() {
    let sb = Sandbox::new();
    sb.write_file(&sb.main, ".mascc/policy.json", "{ invalid");
    for args in [["policy", "validate"], ["worktree", "adopt"], ["workspace", "list"], ["branch", "show"]] {
        let r = sb.mascc(&args, &sb.main);
        assert_eq!(r.code, 2, "{args:?} {r:?}");
        assert!(r.stderr.contains("policy.json"), "{args:?} {r:?}");
    }
}
