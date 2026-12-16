//! Unit tests of the policy.

use super::*;
use crate::rules::level_of;
use serde_json::json;
use std::fs;

struct Dirs {
    _base: TempDir,
    root: PathBuf,
    common: PathBuf,
}

/// A private temporary directory, removed on drop.
pub(crate) struct TempDir(pub PathBuf);
impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        // pid + a per-process counter: unique between parallel tests (a clock is not: macOS has microseconds).
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("mascc-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d); // left by an earlier process with the same pid
        fs::create_dir_all(&d).unwrap();
        TempDir(fs::canonicalize(d).unwrap())
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The tests that touch the local policy share MASCC_HOME: one at a time.
static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn dirs(repo: Option<Value>, local: Option<Value>) -> Dirs {
    let base = TempDir::new("policy");
    let root = base.0.join("wt");
    let common = base.0.join("git");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&common).unwrap();
    std::env::set_var("MASCC_HOME", base.0.join("home"));
    let put = |file: PathBuf, v: Value| {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let text = match v {
            Value::String(s) => s,
            v => crate::json::stringify(&v),
        };
        fs::write(file, text).unwrap();
    };
    if let Some(r) = repo {
        put(root.join(".mascc/policy.json"), r);
    }
    if let Some(l) = local {
        put(local_policy_path(&common), l);
    }
    Dirs { _base: base, root, common }
}

fn matches(glob: &str, yes: &[&str], no: &[&str]) {
    let re = glob_to_regex(glob);
    for p in yes {
        assert!(re.is_match(p), "{glob} should match {p}");
    }
    for p in no {
        assert!(!re.is_match(p), "{glob} should not match {p}");
    }
}

#[test]
fn globs() {
    matches("src/*.ts", &["src/a.ts", "src/.ts"], &["src/a/b.ts", "src/a.tsx", "lib/src/a.ts", "src/a.ts/x"]);
    matches("src/*/x.ts", &["src/a/x.ts"], &["src/x.ts", "src/a/b/x.ts"]);
    matches("migrations/**", &["migrations/001.sql", "migrations/a/b/c.sql"], &["migrations", "migrationsx/a", "db/migrations/a"]);
    matches("src/**/test.ts", &["src/test.ts", "src/a/test.ts", "src/a/b/test.ts"], &["src/atest.ts", "test.ts", "src/a/test.tsx"]);
    matches("**/fixtures/*.json", &["fixtures/a.json", "x/y/fixtures/a.json"], &["fixtures/a/b.json", "xfixtures/a.json"]);
    matches("**", &["a", "a/b/c"], &[]);
    matches("v?.txt", &["v1.txt", "va.txt"], &["v.txt", "v12.txt", "v/.txt"]);
    matches("a/?", &["a/b"], &["a/bc", "a/"]);
    matches("docs/", &["docs/a.md", "docs/x/y.md"], &["docs", "docsx/a.md", "sub/docs/a.md"]);
    matches("src/gen/", &["src/gen/a.ts"], &["src/genx/a.ts", "gen/a.ts"]);
    matches("*.sql", &["x.sql", "db/x.sql", "a/b/c/x.sql"], &["x.sql.bak", "db/x.sqlite", "x.sql/y"]);
    matches("Makefile", &["Makefile", "sub/Makefile"], &["Makefile.am", "xMakefile", "sub/Makefile/x"]);
    matches("src/app.py", &["src/app.py"], &["lib/src/app.py", "src/app.pyc", "xsrc/app.py"]);
    matches("/top.txt", &["top.txt"], &["a/top.txt"]);
    matches("a.b", &["a.b"], &["axb"]);
    matches("f(1)+[x]{2}$^|.ts", &["f(1)+[x]{2}$^|.ts"], &["f1x.ts", "f(1)+x{2}.ts"]);
    matches("back\\slash", &[], &["backslash"]);
}

fn with_rules(rules: Vec<PathRule>, default_action: &'static str, ttl: i64) -> Policy {
    let mut p = default_policy();
    p.path_rules = rules;
    p.default_action = default_action;
    p.lease_ttl_ms = ttl;
    p
}

fn rule(paths: &[&str], on: Option<&'static str>, ttl: Option<&str>) -> PathRule {
    PathRule { paths: paths.iter().map(|s| s.to_string()).collect(), on_conflict: on, lease_ttl: ttl.map(String::from) }
}

#[test]
fn rule_for_last_match_wins() {
    let p = with_rules(
        vec![rule(&["src/**"], Some("deny"), Some("1h")), rule(&["src/gen/**", "*.snap"], Some("record"), None), rule(&["src/gen/keep.ts"], None, None)],
        "ask",
        120_000,
    );
    let e = |a, t, i| EffectiveRule { action: a, lease_ttl_ms: t, rule_index: i };
    assert_eq!(p.rule_for("src/a.ts"), e("deny", 3_600_000, Some(0)));
    assert_eq!(p.rule_for("src/gen/x.ts"), e("record", 120_000, Some(1)));
    assert_eq!(p.rule_for("src/x.snap"), e("record", 120_000, Some(1)));
    assert_eq!(p.rule_for("test/y.snap"), e("record", 120_000, Some(1)));
    assert_eq!(p.rule_for("src/gen/keep.ts"), e("ask", 120_000, Some(2)));
    assert_eq!(p.rule_for("README.md"), e("ask", 120_000, None));
    assert_eq!(p.rule_for("./src/a.ts").rule_index, Some(0));
    let mut q = with_rules(vec![rule(&["a"], Some("deny"), None)], "warn", 1);
    assert_eq!(q.rule_for("a").action, "deny");
    q.path_rules.push(rule(&["a"], Some("record"), None));
    assert_eq!(q.rule_for("a").action, "record");
}

#[test]
fn loading_and_layering() {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let d = dirs(None, None);
    let p = load_policy(Some(&d.root), &d.common).unwrap();
    assert_eq!(p, default_policy());
    assert_eq!(load_policy(None, &d.common).unwrap(), default_policy());

    let d = dirs(Some(json!({"version": 1, "warn": {"max_per_delivery": 7}})), None);
    let p = load_policy(Some(&d.root), &d.common).unwrap();
    assert_eq!(p.warn, WarnPolicy { enabled: true, max_per_delivery: 7, relevance: "auto", uncommitted: true, other_users: "all", commands: "auto", idle_after_ms: Some(DEFAULT_IDLE_AFTER_MS), dormant_after_ms: Some(DEFAULT_DORMANT_AFTER_MS), reads_fade_after_ms: Some(DEFAULT_READS_FADE_AFTER_MS) });
    assert_eq!(p.source.as_deref(), Some(d.root.join(".mascc/policy.json").to_str().unwrap()));

    let repo = json!({"version": 1, "target": "main", "warn": {"enabled": true, "relevance": "lines", "max_per_delivery": 3}, "default_action": "warn",
        "lease": {"ttl": "30m"}, "path_rules": [{"paths": ["migrations/**"], "on_conflict": "deny", "lease_ttl": "1h"}]});
    let local = json!({"version": 1, "target": "develop", "warn": {"max_per_delivery": 10}, "lease": {"ttl": "2h"}, "path_rules": [{"paths": ["migrations/dev/**"], "on_conflict": "record"}]});
    let d = dirs(Some(repo), Some(local));
    let p = load_policy(Some(&d.root), &d.common).unwrap();
    assert_eq!(p.target.as_deref(), Some("develop"));
    assert_eq!(p.warn, WarnPolicy { enabled: true, max_per_delivery: 10, relevance: "lines", uncommitted: true, other_users: "all", commands: "auto", idle_after_ms: Some(DEFAULT_IDLE_AFTER_MS), dormant_after_ms: Some(DEFAULT_DORMANT_AFTER_MS), reads_fade_after_ms: Some(DEFAULT_READS_FADE_AFTER_MS) });
    assert_eq!(p.lease_ttl_ms, 7_200_000);
    assert_eq!(p.path_rules.len(), 2);
    assert_eq!(p.source, Some(format!("{} + {}", d.root.join(".mascc/policy.json").display(), local_policy_path(&d.common).display())));
    assert_eq!(p.rule_for("migrations/001.sql"), EffectiveRule { action: "deny", lease_ttl_ms: 3_600_000, rule_index: Some(0) });
    assert_eq!(p.rule_for("migrations/dev/x.sql"), EffectiveRule { action: "record", lease_ttl_ms: 7_200_000, rule_index: Some(1) });
    // target is the last key of the JSON form, after source
    let keys: Vec<String> = p.to_json().as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys.last().unwrap(), "target");

    let d = dirs(Some(json!("{ invalid stale workspace policy")), Some(json!({"version": 1, "landing": {"checks": ["true"]}, "path_rules": [{"paths": ["src/**"], "on_conflict": "record"}]})));
    let text = r#"{"version":1,"landing":{"setup":["echo setup"],"checks":["false"]},"path_rules":[{"paths":["src/**"],"on_conflict":"deny"}]}"#;
    let p = load_policy_from_text(Some(text), "main:.mascc/policy.json", &d.common).unwrap();
    assert_eq!(p.landing.setup, vec!["echo setup"]);
    assert_eq!(p.landing.checks, vec!["true"]);
    assert_eq!(p.rule_for("src/app.ts").action, "record");
    let e = load_policy_from_text(Some("{ invalid"), "main:.mascc/policy.json", &d.common).unwrap_err();
    assert!(e.0.starts_with("main:.mascc/policy.json: invalid JSON"), "{e}");
    assert!(load_policy(Some(&d.root), &d.common).unwrap_err().0.starts_with(d.root.join(".mascc/policy.json").to_str().unwrap()));

    let d = dirs(Some(json!({"version": 1})), Some(json!({"version": 1, "default_action": "nope"})));
    let e = load_policy(Some(&d.root), &d.common).unwrap_err();
    assert!(e.0.contains(local_policy_path(&d.common).to_str().unwrap()) && e.0.contains("default_action"));
}

fn err(raw: Value) -> String {
    match validate_policy(&raw, "p.json") {
        Err(e) => e.0,
        Ok(_) => panic!("expected an error for {raw}"),
    }
}

#[test]
fn validation_messages() {
    let cases: Vec<(Value, &str)> = vec![
        (json!({"version": 1, "path_rules": [{"paths": ["a"]}, {"paths": ["b"], "on_conflict": "denyy"}]}), "p.json: path_rules[1].on_conflict: expected one of record, warn, deny, ask, got \"denyy\""),
        (json!({"version": 1, "warn": {"relevance": "file"}}), "p.json: warn.relevance: expected one of auto, symbol, lines, names, got \"file\""),
        (json!({"version": 1, "warn": {"enabled": "yes"}}), "p.json: warn.enabled: expected true or false, got \"yes\""),
        (json!({"version": 1, "default_action": 3}), "p.json: default_action: expected one of record, warn, deny, ask, got 3"),
        (json!({"version": 1, "target": ""}), "p.json: target: expected a branch name, got \"\""),
        (json!({"version": 1, "lease": {"ttl": "30 minutes"}}), "p.json: lease.ttl: expected a duration like \"90s\", \"30m\", \"2h\" or \"1d\", got \"30 minutes\""),
        (json!({"version": 1, "lease": {"ttl": 30}}), "p.json: lease.ttl: expected a duration string like \"90s\", \"30m\", \"2h\" or \"1d\", got 30"),
        (json!({"version": 1, "lease": {"ttl_ms": 30}}), "p.json: lease.ttl_ms: unknown key (expected one of: ttl, unreachable, abandon_attached_after)"),
        (json!({"version": 1, "path_rules": {}}), "p.json: path_rules: expected an array, got an object"),
        (json!({"version": 1, "path_rules": ["a"]}), "p.json: path_rules[0]: expected an object, got \"a\""),
        (json!({"version": 1, "path_rules": [{"on_conflict": "deny"}]}), "p.json: path_rules[0].paths: missing (expected an array of globs)"),
        (json!({"version": 1, "path_rules": [{"paths": []}]}), "p.json: path_rules[0].paths: expected a non-empty array of globs, got an array"),
        (json!({"version": 1, "path_rules": [{"paths": ["a", 3]}]}), "p.json: path_rules[0].paths[1]: expected a non-empty glob string, got 3"),
        (json!({"version": 1, "path_rules": [{"paths": ["!a"]}]}), "p.json: path_rules[0].paths[0]: negated patterns are not supported (got \"!a\"); add a later rule instead"),
        (json!({"version": 1, "path_rules": [{"paths": ["a\\b"]}]}), "p.json: path_rules[0].paths[0]: use forward slashes in globs (got \"a\\\\b\")"),
        (json!({}), "p.json: version: missing (expected 1)"),
        (json!({"version": 2}), "p.json: version: unsupported version 2 (expected 1)"),
        (json!({"version": "1"}), "p.json: version: unsupported version \"1\" (expected 1)"),
        (json!([]), "p.json: expected an object, got an array"),
        (json!(null), "p.json: expected an object, got null"),
        (json!({"version": 1, "warn": {"max_per_delivery": 2.5}}), "p.json: warn.max_per_delivery: expected an integer from 1 to 20, got 2.5"),
        (json!({"version": 1, "landing": {"contention": {"starvation_after": -1}}}), "p.json: landing.contention.starvation_after: expected a whole number ≥ 0 (0 turns it off), got -1"),
        (json!({"version": 1, "rules": {"dirty_read": ["error", {"contention": "wait"}]}}), "p.json: rules.dirty_read[1].contention: expected one of stall, reject, got \"wait\""),
        (json!({"version": 1, "rules": {"ww": "fatal"}}), "p.json: rules.ww: expected one of error, warn, off, got \"fatal\""),
        (json!({"version": 1, "rules": {"ww": ["error", {"direction": "both"}]}}), "p.json: rules.ww[1].direction: unknown key (expected one of: min_severity)"),
        (json!({"version": 1, "rules": {"ww": ["error", {}, 3]}}), "p.json: rules.ww: expected \"error\", \"warn\", \"off\", or [level, { options }], got an array"),
        (json!({"version": 1, "isolation": "repeatable-read"}), "p.json: isolation: expected one of read-committed, snapshot, serializable, got \"repeatable-read\""),
        (json!({"version": 1, "workspaces": {"branch_prefix": "a b"}}), "p.json: workspaces.branch_prefix: expected a branch name prefix like \"mascc/\", got \"a b\""),
        (json!({"version": 1, "workspaces": {"allow_reads": "PLAN.md"}}), "p.json: workspaces.allow_reads: expected an array of globs, got \"PLAN.md\""),
        (json!({"version": 1, "workspaces": {"allow_reads": ["a", ""]}}), "p.json: workspaces.allow_reads[1]: expected a non-empty glob string, got \"\""),
        (json!({"version": 1, "workspaces": {"allow_reads": ["!a"]}}), "p.json: workspaces.allow_reads[0]: negated patterns are not supported (got \"!a\")"),
        (json!({"version": 1, "automation": {"green": ["("]}}), "p.json: automation.green[0]: invalid regular expression: Invalid regular expression: /(/: Unterminated group"),
        (json!({"$comment": 5, "version": 1}), "p.json: $comment: expected a string or an array of strings, got 5"),
    ];
    for (raw, want) in cases {
        assert_eq!(err(raw), want);
    }
    assert!(err(json!({"version": 1, "defualt_action": "deny"})).starts_with("p.json: defualt_action: unknown key (expected one of: version, target"));
    for bad in [json!(0), json!(21), json!(-1), json!("5"), json!(null)] {
        assert!(err(json!({"version": 1, "warn": {"max_per_delivery": bad}})).contains("warn.max_per_delivery: expected an integer from 1 to 20"));
    }
}

#[test]
fn allow_reads() {
    let mut p = default_policy();
    assert!(p.workspaces.allow_reads.is_empty() && !p.workspaces.read_allowed("/repo", "PLAN.md", Some("/repo")), "off by default");
    let l = validate_policy(&json!({"version": 1, "workspaces": {"allow_reads": ["PLAN.md", ".briefs/**", "/abs/other/notes.md"]}}), "p.json").unwrap();
    p.workspaces.allow_reads = l.workspaces.allow_reads.unwrap();
    let w = &p.workspaces;
    // Relative to the main checkout: only for reads in the main checkout.
    assert!(w.read_allowed("/repo", "PLAN.md", Some("/repo")));
    assert!(w.read_allowed("/repo", ".briefs/t1.md", Some("/repo")));
    assert!(w.read_allowed("/repo", ".briefs/", Some("/repo")), "a search of the directory");
    assert!(!w.read_allowed("/repo", "src/app.py", Some("/repo")));
    assert!(!w.read_allowed("/repo.worktrees/b", ".briefs/t1.md", Some("/repo")), "another workspace's brief is not the main checkout's");
    // Absolute: any checkout. A glob without a slash matches the file name at any depth, so PLAN.md does too.
    assert!(w.read_allowed("/abs/other", "notes.md", Some("/repo")));
    assert!(w.read_allowed("/repo.worktrees/b", "PLAN.md", Some("/repo")));
    assert!(!w.read_allowed("/abs/other", "src/notes.md", Some("/repo")));
    assert!(!w.write_allowed("/repo", "PLAN.md", Some("/repo")), "allow_reads allows no write");
    let w = WorkspacePolicy { allow_writes: vec!["/private/notes/**".into()], ..p.workspaces.clone() };
    assert!(w.write_allowed("/repo", "private/notes/t.md", Some("/repo")));
    assert!(w.read_allowed("/repo", "private/notes/t.md", Some("/repo")), "a file one may write, one may read");
    assert!(!w.write_allowed("/repo", "private/plan.md", Some("/repo")));
    assert_eq!(p.to_json()["workspaces"]["allow_reads"], json!(["PLAN.md", ".briefs/**", "/abs/other/notes.md"]));
}

#[test]
fn rules_and_comments() {
    let l = validate_policy(
        &json!({"version": 1, "rules": {"ww": "warn", "dirty_read": ["error", {"contention": "reject"}], "write_skew": ["error", {"direction": "incoming", "min_severity": "medium"}], "phantom": ["off"]}}),
        "p",
    )
    .unwrap();
    let r = l.rules.unwrap();
    assert_eq!(r.iter().map(|(k, _)| *k).collect::<Vec<_>>(), vec!["ww", "dirty_read", "write_skew", "phantom"]);
    assert_eq!(r[2].1.to_json(), json!({"level": "error", "options": {"min_severity": "medium", "direction": "incoming"}}));
    assert_eq!(r[3].1.to_json(), json!({"level": "off"}));
    let l = validate_policy(&json!({"$comment": ["a", "b"], "version": 1, "warn": {"$comment": "n"}, "path_rules": [{"$comment": "why", "paths": ["a"]}], "rules": {"$comment": "r", "ww": "error"}}), "p").unwrap();
    assert_eq!(l.path_rules, vec![rule(&["a"], None, None)]);
    let ok = validate_policy(&json!({"version": 1, "automation": {"hold": "0", "green": ["(?=x)a", "\\btest\\b"]}}), "p").unwrap();
    assert_eq!(ok.automation.hold_ms, Some(0));
}

#[test]
fn defaults_reproduce_reject_on_high() {
    let p = default_policy();
    assert_eq!(p.isolation, "serializable");
    assert_eq!(p.landing.reads, "read-set");
    let kinds: &[(&str, Option<&str>)] = &[
        ("ww", None), ("stale_read", None), ("dirty_read", None), ("write_skew", Some("incoming")), ("write_skew", Some("outgoing")),
        ("read_version_mismatch", None), ("phantom", None), ("isolation_violation", None), ("opaque", None),
    ];
    for (kind, dir) in kinds {
        for sev in Severity::ALL {
            let level = level_of(&p.rules, kind, sev, *dir);
            assert_ne!(level, "off");
            assert_eq!(level == "error", *kind != "opaque" && sev == Severity::High, "{kind} {sev:?}");
        }
    }
}

#[test]
fn presets_set_reads() {
    let mut p = default_policy();
    apply_layer(&mut p, validate_policy(&json!({"version": 1, "isolation": "snapshot"}), "p").unwrap());
    assert_eq!(p.landing.reads, "snapshot");
    apply_layer(&mut p, validate_policy(&json!({"version": 1, "landing": {"reads": "read-set"}}), "p").unwrap());
    assert_eq!((p.landing.reads, p.landing.reads_source), ("read-set", "policy"));
}

#[test]
fn durations() {
    assert_eq!(parse_duration("90s"), Some(90_000));
    assert_eq!(parse_duration("30m"), Some(1_800_000));
    assert_eq!(parse_duration("2h"), Some(7_200_000));
    assert_eq!(parse_duration("1d"), Some(86_400_000));
    assert_eq!(parse_duration(" 5m "), Some(300_000));
    for bad in ["", "0s", "1.5h", "-1m", "10", "m", "1w", "1ms", "1 h", "1H", "1h30m", "99999999999999999d"] {
        assert_eq!(parse_duration(bad), None, "{bad}");
    }
    assert_eq!(format_duration(90_000), "90s");
    assert_eq!(format_duration(5_400_000), "90m");
    assert_eq!(format_duration(3_600_000), "1h");
    assert_eq!(format_duration(86_400_000), "1d");
    assert_eq!(format_duration(1500), "1500ms");
}

#[test]
fn rule_for_is_fast() {
    let rules: Vec<PathRule> = (0..30)
        .map(|i| PathRule { paths: vec![format!("pkg{i}/**"), format!("*.gen{i}"), format!("src/mod{i}/*.ts")], on_conflict: Some(if i % 2 == 1 { "deny" } else { "ask" }), lease_ttl: None })
        .collect();
    let p = with_rules(rules, "warn", 1);
    let t0 = std::time::Instant::now();
    let mut denies = 0;
    for i in 0..1000 {
        let rel = if i % 3 == 0 { format!("pkg{}/a/b/c.ts", i % 40) } else { format!("deep/{i}/nested/file.gen{}", i % 40) };
        if p.rule_for(&rel).action == "deny" {
            denies += 1;
        }
    }
    assert!(denies > 0);
    // 1,000 lookups take about a millisecond. The bound catches a rule match that blows up (backtracking, a
    // regex built per call), not a slow machine: no load reaches 10 s (crates/README.md, "Tests and machine load").
    // A debug build of the regex crate is far slower: the bound is for optimized builds.
    if !cfg!(debug_assertions) {
        assert!(t0.elapsed().as_millis() < 10_000, "1,000 rule lookups took {:?}", t0.elapsed());
    }
}

#[test]
fn signals_levels_budget_and_subscriptions() {
    let p = default_policy();
    assert_eq!((p.signals.level("ww"), p.signals.budget), ("tier", DEFAULT_BUDGET));
    // By default the tiers decide: ww interrupts, a stale read waits for the digest, a moot warning is recorded only.
    assert_eq!((p.signals.resolve("ww", "ww"), p.signals.resolve("stale_read", "stale_read"), p.signals.resolve("ww", "moot")), ("interrupt", "digest", "silent"));
    let l = validate_policy(
        &json!({"version": 1, "signals": {"delivery": {"phantom": "digest", "checkpoint": "silent"}, "budget": 500,
            "subscriptions": [{"task": "docs-*", "paths": ["docs/"], "names": ["Install"], "kinds": ["landing"]}]}}),
        "p.json",
    )
    .unwrap();
    let mut q = default_policy();
    apply_layer(&mut q, l);
    assert_eq!((q.signals.level("phantom"), q.signals.level("checkpoint"), q.signals.level("ww"), q.signals.budget), ("digest", "silent", "tier", 500));
    // signals.tier moves a class between tiers; signals.delivery.<kind> wins over it, the profile's level loses to it.
    let l = validate_policy(&json!({"version": 1, "signals": {"tier": {"stale_read": "interrupt", "ww": "digest"}, "delivery": {"ww": "interrupt"}}}), "p.json").unwrap();
    let mut t = default_policy();
    apply_layer(&mut t, l);
    t.signals.profile_delivery.push(("stale_read", "silent"));
    assert_eq!((t.signals.resolve("stale_read", "stale_read"), t.signals.resolve("ww", "ww"), t.signals.resolve("stale_read", "uses")), ("interrupt", "interrupt", "silent"));
    assert_eq!(t.to_json()["signals"]["tier"]["stale_read"], "interrupt");
    assert_eq!(t.to_json()["signals"]["tier"]["sync"], "digest");
    // signals.arrival: on by default, off by a layer; anything but a boolean is refused.
    assert!(p.signals.arrival && p.to_json()["signals"]["arrival"] == json!(true));
    let mut a = default_policy();
    apply_layer(&mut a, validate_policy(&json!({"version": 1, "signals": {"arrival": false}}), "p.json").unwrap());
    assert!(!a.signals.arrival);
    assert!(validate_policy(&json!({"version": 1, "signals": {"arrival": "off"}}), "p.json").is_err());
    let s = &q.signals.subscriptions[0];
    assert!(s.applies(Some("docs-rename"), None) && !s.applies(Some("api"), None) && !s.applies(None, Some("a")));
    assert!(s.path_matches("docs/guide.md") && !s.path_matches("src/a.py"));
    assert_eq!(s.name_matches(["setup", "install"]), Some("install".into()));
    for (raw, msg) in [
        (json!({"version": 1, "signals": {"delivery": {"ww": "loud"}}}), "p.json: signals.delivery.ww: expected one of interrupt, digest, silent, got \"loud\""),
        (json!({"version": 1, "signals": {"delivery": {"nope": "digest"}}}), "p.json: signals.delivery.nope: unknown key (expected one of: ww, stale_read, dirty_read, write_skew, read_version_mismatch, phantom, isolation_violation, opaque, checkpoint, landing, refresh, subscription, branch, duplicate)"),
        (json!({"version": 1, "signals": {"budget": -1}}), "p.json: signals.budget: expected a whole number of interruptions per session per hour (0: no ceiling), got -1"),
        (json!({"version": 1, "signals": {"tier": {"stale_read": "loud"}}}), "p.json: signals.tier.stale_read: expected one of interrupt, digest, silent, got \"loud\""),
        (json!({"version": 1, "signals": {"subscriptions": [{"task": "t"}]}}), "p.json: signals.subscriptions[0]: expected at least one of paths, names or kinds"),
        (json!({"version": 1, "signals": {"subscriptions": [{"kinds": ["x"]}]}}), "p.json: signals.subscriptions[0].kinds[0]: expected one of ww, stale_read, dirty_read, write_skew, read_version_mismatch, phantom, isolation_violation, opaque, checkpoint, landing, refresh, subscription, branch, duplicate, got \"x\""),
    ] {
        assert_eq!(validate_policy(&raw, "p.json").unwrap_err().0, msg);
    }
}

#[test]
fn branches_publish_private_dormancy_and_pull_requests() {
    let p = default_policy();
    assert_eq!((p.branches.publish.len(), p.branches.private.len(), p.branches.dormant_after_ms, p.branches.pull_requests), (0, 0, 14 * 24 * 3_600_000, "off"));
    let l = validate_policy(&json!({"version": 1, "branches": {"publish": ["feature/*"], "private": ["spike/**", "exp/"], "dormant_after": "3d", "pull_requests": "gh"}}), "p.json").unwrap();
    let mut q = default_policy();
    apply_layer(&mut q, l);
    assert_eq!((q.branches.publish.clone(), q.branches.dormant_after_ms, q.branches.pull_requests), (vec!["feature/*".to_string()], 3 * 24 * 3_600_000, "gh"));
    let off = validate_policy(&json!({"version": 1, "branches": {"dormant_after": "off"}}), "p.json").unwrap();
    apply_layer(&mut q, off);
    assert_eq!(q.branches.dormant_after_ms, 0);
    // Branch-name globs: the whole name; `*` within one segment; `**` and a trailing `/` across segments.
    assert!(branch_glob("feature/*", "feature/alice") && !branch_glob("feature/*", "feature/a/b") && !branch_glob("feature/*", "x/feature/alice"));
    assert!(branch_glob("spike/**", "spike/a/b") && branch_glob("exp/", "exp/x/y") && branch_glob("main", "main") && !branch_glob("main", "team/main"));
    for (raw, msg) in [
        (json!({"version": 1, "branches": {"publish": "feature/*"}}), "p.json: branches.publish: expected an array of branch-name globs, got \"feature/*\""),
        (json!({"version": 1, "branches": {"private": ["a b"]}}), "p.json: branches.private[0]: expected a branch-name glob like \"spike/*\" (no spaces, no backslash, no leading !), got \"a b\""),
        (json!({"version": 1, "branches": {"pull_requests": "gitlab"}}), "p.json: branches.pull_requests: expected one of off, gh, got \"gitlab\""),
    ] {
        assert_eq!(validate_policy(&raw, "p.json").unwrap_err().0, msg);
    }
}

#[test]
fn automation_owners_replace_the_general_keys_for_one_owners_work_and_layers_merge_per_owner() {
    let mut p = default_policy();
    layer_policy(&mut p, &json!({ "automation": { "landing": "manual", "owners": { "alice": { "landing": "on-turn" }, "bob": { "sync": "advise" } } } }), "a").unwrap();
    layer_policy(&mut p, &json!({ "automation": { "owners": { "alice": { "lander": "harness" } } } }), "b").unwrap();
    let a = p.automation.for_owner(Some("alice"));
    assert_eq!((a.landing, a.lander, a.sync), ("on-turn", "harness", "auto"));
    let b = p.automation.for_owner(Some(" bob "));
    assert_eq!((b.landing, b.sync), ("manual", "advise"));
    let n = p.automation.for_owner(None);
    assert_eq!((n.landing, n.lander), ("manual", "agent"));
    assert!(n.owners.is_empty());
    let e = layer_policy(&mut default_policy(), &json!({ "automation": { "owners": { "alice": { "owners": {} } } } }), "c").unwrap_err();
    assert!(e.to_string().contains("automation.owners.alice"), "{e}");
}
