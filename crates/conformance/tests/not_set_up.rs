//! When a repository is not found to be set up, every host-facing error says where mascc looked for its state and the
//! likely cause (spec/hooks.md §7 "Not set up"): HOME not set (mascc_home fell back to /.mascc), MASCC_HOME set, a
//! missing ~/.mascc, or no state for this repository under the state directory's `repos`. The repository here is set
//! up (under the sandbox's MASCC_HOME); each case runs mascc with an environment that makes it look elsewhere.

use mascc_conformance::names::env;
use mascc_conformance::process;
use mascc_conformance::{PathText, Run, Sandbox};
use serde_json::json;
use std::fs;
use std::path::Path;

/// Run mascc in `cwd` with the sandbox's environment changed: `unset` removed, then `set` applied.
fn run(sb: &Sandbox, args: &[&str], cwd: &Path, input: Option<&str>, unset: &[&str], set: &[(&str, &str)]) -> Run {
    let mut e = sb.process_env(&[]);
    for k in unset {
        e.remove(*k);
    }
    for (k, v) in set {
        e.insert(k.to_string(), v.to_string());
    }
    let mut argv = sb.bin.clone();
    argv.extend(args.iter().map(|a| a.to_string()));
    process::spawn(&argv, cwd, input, Some(&e))
}

/// Every host-facing "not set up" error, under one environment: each must hold `first` (the clause scripts match,
/// unchanged) followed by `cause`.
fn every_error_says(sb: &Sandbox, unset: &[&str], set: &[(&str, &str)], cause: &str) {
    let repo = sb.main.s();
    let payload = json!({"session_id": "x", "transcript_path": "/dev/null", "cwd": repo, "hook_event_name": "UserPromptSubmit", "prompt": "p"}).to_string();
    let mut hook_set = set.to_vec();
    hook_set.extend([("MASCC_STRICT", "1"), ("MASCC_REPO", repo), (env::HOOK_MARKER, "1")]);
    let r = run(sb, &["hook", "--agent", "claude-code"], &sb.main, Some(&payload), unset, &hook_set);
    assert_eq!(r.code, 1, "hook: {r:?}");
    assert!(r.stderr.contains(&format!("mascc hook: MASCC_REPO={repo} is not a repository where mascc is set up: {cause}")), "hook: {}", r.stderr);

    let dir = sb.base.join("attached");
    fs::create_dir_all(&dir).unwrap();
    let r = run(sb, &["workspace", "attach", dir.s(), "--repo", repo, "--base", "main", "--task", "t1"], &sb.base, None, unset, set);
    assert_eq!(r.code, 2, "attach: {r:?}");
    assert!(r.stderr.contains(&format!("mascc is not set up in {repo} (run `mascc setup` there): {cause}")), "attach: {}", r.stderr);

    let first = "mascc: not enabled for this repo (run `mascc setup`): ";
    for (args, code) in [
        (vec!["findings", "--task", "t1", "--repo", repo], 1),
        (vec!["land", "--record", "HEAD", "--task", "t1", "--repo", repo], 2),
        (vec!["prepare", "--task", "t1", "--repo", repo], 2),
        (vec!["abort", "--task", "t1", "--repo", repo], 2),
        (vec!["status", "--task", "t1", "--repo", repo], 1),
        (vec!["land"], 2),
    ] {
        let r = run(sb, &args, &sb.main, None, unset, set);
        assert_eq!(r.code, code, "{args:?}: {r:?}");
        assert!(r.stderr.contains(&format!("{first}{cause}")), "{args:?}: {}", r.stderr);
    }

    let r = run(sb, &["status"], &sb.main, None, unset, set);
    assert_eq!(r.code, 0, "status: {r:?}");
    assert!(r.stdout.contains(&format!("mascc is not enabled for this repository: run `mascc setup`.\n{cause}")), "status: {}", r.stdout);
    let r = run(sb, &["status", "--json"], &sb.main, None, unset, set);
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("status --json ({e}): {}", r.stdout));
    assert_eq!(v["enabled"], json!(false));
    assert!(v["not_enabled"].as_str().is_some_and(|s| s.starts_with(cause)), "status --json: {v}");
}

#[test]
fn home_not_set_says_mascc_looked_in_the_root() {
    let sb = Sandbox::new();
    if Path::new("/.mascc").exists() {
        return; // this machine has a state directory at /: the fallback finds one
    }
    every_error_says(&sb, &["HOME", env::HOME], &[], "no mascc state directory (HOME is not set; looked in /.mascc)");
    every_error_says(&sb, &[env::HOME], &[("HOME", "")], "no mascc state directory (HOME is empty; looked in /.mascc)");
}

#[test]
fn home_without_a_state_directory_says_it_does_not_exist() {
    let sb = Sandbox::new();
    let home = sb.base.join("bare-home");
    fs::create_dir_all(&home).unwrap();
    let cause = format!("no mascc state directory ({}/.mascc does not exist)", home.s());
    every_error_says(&sb, &[env::HOME], &[("HOME", home.s())], &cause);
}

#[test]
fn mascc_home_set_is_named() {
    let sb = Sandbox::new();
    let missing = sb.base.join("no-such-mascc-home");
    every_error_says(&sb, &[], &[(env::HOME, missing.s())], &format!("no mascc state directory (MASCC_HOME={} does not exist)", missing.s()));

    // It exists but holds no state for this repository (another host's, or a fresh one).
    let other = sb.base.join("other-mascc-home");
    fs::create_dir_all(other.join("repos")).unwrap();
    let cause = format!("no state for this repository under {}/repos (MASCC_HOME={}; looked for ", other.s(), other.s());
    every_error_says(&sb, &[], &[(env::HOME, other.s())], &cause);
}

#[test]
fn a_state_directory_without_this_repository_says_run_setup() {
    let sb = Sandbox::new();
    let home = sb.base.join("other-home");
    fs::create_dir_all(home.join(".mascc")).unwrap();
    let cause = format!("no state for this repository under {}/.mascc/repos (looked for ", home.s());
    every_error_says(&sb, &[env::HOME], &[("HOME", home.s())], &cause);
    // The repository's key and the way out follow.
    let r = run(&sb, &["findings", "--task", "t1", "--repo", sb.main.s()], &sb.main, None, &[env::HOME], &[("HOME", home.s())]);
    let key = fs::read_dir(sb.mascc_home.join("repos")).unwrap().next().unwrap().unwrap().file_name();
    assert!(r.stderr.contains(&format!("looked for {}; run `mascc setup`)", key.to_string_lossy())), "{}", r.stderr);
}
