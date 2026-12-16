//! Conformance: the integration branch (spec/policy.md "The integration branch"). mascc lands into the repository's
//! integration branch (the one `mascc setup` recorded: its default branch, or `setup --target`), or a feature branch
//! the agents' branches were created from by name, unless --target or the policy names another; never just the branch
//! the main checkout happens to have checked out. The landing policy is read from the target's committed tree (also a
//! branch with no workspace), with the local policy layered on top.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::scenario::commit_all;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

fn land_json(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[&str]) -> (i32, Value) {
    let r = sb.mascc(&argv![cmd::LAND, "--json", args], cwd);
    assert!(r.code == land::exit::LANDED || r.code == land::exit::REJECTED, "exit {}: {}{}", r.code, r.stderr, r.stdout);
    (r.code, serde_json::from_str(&r.stdout).expect("land JSON"))
}

/// alice edits README.md in `wt` (a tool call) and commits.
fn work(sb: &Sandbox, wt: &Path, text: &str) {
    let name = wt.file_name().unwrap().to_str().unwrap();
    ClaudeAgent::new(sb, &format!("alice-{name}"), wt).edit("README.md", "# demo", text);
    commit_all(wt, "alice");
}

const BY_ALICE: &str = "# demo, by alice";

#[derive(Clone, Copy)]
enum Create {
    FromFeat,
    FromHead,
}

/// The main workspace on `feat` (branched from main), with an agent workspace created as `create` says; then
/// `mascc setup --no-hooks` with `setup` (more arguments), run on feat.
fn on_feat_with(create: Create, setup: &[&str]) -> (Sandbox, PathBuf) {
    let sb = Sandbox::with(RepoOptions::new().files(&[("README.md", "# demo\n")]).workspaces(&[]).no_setup());
    git(&sb.main, &["checkout", "-q", "-b", "feat"]);
    let a = sb.base.join("wt-a");
    match create {
        Create::FromFeat => git(&sb.main, &["worktree", "add", "-q", "-b", "agent-a", a.s(), "feat"]),
        Create::FromHead => git(&sb.main, &["worktree", "add", "-q", "-b", "agent-a", a.s()]), // from HEAD (= feat)
    };
    let r = sb.mascc(&argv![cmd::SETUP, "--no-hooks", setup], &sb.main);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let a = a.canonicalize().unwrap();
    (sb, a)
}

fn on_feat(create: Create) -> (Sandbox, PathBuf) {
    on_feat_with(create, &[])
}

fn commands(out: &Value) -> Vec<String> {
    out["results"][0]["checks"].as_array().unwrap().iter().map(|c| c["command"].as_str().unwrap().to_string()).collect()
}

// describe: 'the landing policy comes from the target'

// TS: "the named target's committed tree, also without a workspace; uncommitted policy edits are ignored"
#[test]
fn policy_the_named_targets_committed_tree_also_without_a_workspace_uncommitted_policy_edits_are_ignored() {
    let policy = to_json(&json!({"version": 1, "landing": {"checks": ["true # committed"]}}));
    let sb = Sandbox::with(RepoOptions::new().files(&[("README.md", "# demo\n"), (".mascc/policy.json", policy.as_str())]));
    git(&sb.main, &["branch", "integration"]);
    fs::write(sb.main.join(".mascc/policy.json"), "{ invalid uncommitted").unwrap();
    for (target, wt) in [("integration", sb.wt("a")), ("main", sb.wt("b"))] {
        let preview = sb.mascc(&["policy", "show", "--target", target, "--json"], &wt);
        assert_eq!(preview.code, 0, "{}", preview.stderr);
        let resolved: Value = serde_json::from_str(&preview.stdout).unwrap();
        assert_eq!(resolved["landing"]["checks"], json!(["true # committed"]));
        work(&sb, &wt, BY_ALICE);
        let (code, out) = land_json(&sb, &wt, &["--target", target]);
        assert_eq!(code, land::exit::LANDED, "{}", to_json(&out));
        assert_eq!(out["target"], target);
        assert_eq!(commands(&out), ["true # committed"]);
        assert_eq!(out["policySource"], format!("{target}:.mascc/policy.json"));
    }
    assert_eq!(git(&sb.main, &["show", "integration:README.md"]), "# demo, by alice");
    work(&sb, &sb.wt("a"), "# demo, again");
    let missing = sb.mascc(&argv![cmd::LAND, "--target", "missing"], sb.wt("a"));
    assert_ne!(missing.code, land::exit::LANDED);
    assert!(Regex::new(r"target branch not found").unwrap().is_match(&format!("{}{}", missing.stderr, missing.stdout)), "{}{}", missing.stderr, missing.stdout);
}

// TS: "the local policy is layered on the target's: its checks win, the target's setup stays"
#[test]
fn policy_the_local_policy_is_layered_on_the_targets_its_checks_win_the_targets_setup_stays() {
    let target = to_json(&json!({"version": 1, "landing": {"setup": ["echo setup"], "checks": ["false"]}}));
    let sb = Sandbox::with(RepoOptions::new().files(&[("README.md", "# demo\n"), (".mascc/policy.json", target.as_str())]));
    let local = sb.store_path().parent().unwrap().join("policy.json");
    fs::write(&local, to_json(&json!({"version": 1, "landing": {"checks": ["true"]}}))).unwrap();
    // A stale, invalid policy in the workspace being landed is not read.
    sb.write_file(sb.wt("a"), ".mascc/policy.json", "{ invalid stale workspace policy");
    work(&sb, &sb.wt("a"), BY_ALICE);
    let r = sb.mascc(cmd::LAND, sb.wt("a"));
    assert_eq!(r.code, land::exit::LANDED, "{}{}", r.stdout, r.stderr);
    assert!(r.stdout.contains("echo setup"), "{}", r.stdout);
    let src = Regex::new(&format!(r"policy: main:\.mascc/policy\.json \+ {}", regex::escape(local.s()))).unwrap();
    assert!(src.is_match(&r.stdout), "{}", r.stdout);
}

// describe: 'the integration branch'

fn integrates_into_the_feature_branch(sb: Sandbox, a: PathBuf) {
    work(&sb, &a, BY_ALICE);
    let (code, out) = land_json(&sb, &a, &[]);
    assert_eq!(code, land::exit::LANDED, "{}", to_json(&out));
    assert_eq!(out["target"], "feat");
    assert_eq!(out["results"][0]["result"], land::LANDED);
    assert_eq!(sb.read_file(&sb.main, "README.md"), "# demo, by alice\n", "the main workspace (on feat) is updated");
    assert_eq!(git(&sb.main, &["show", "main:README.md"]), "# demo", "main is untouched: a pull request is the user's call");
    assert_eq!(sb.json_codes(cmd::CHECK, &a, &[0, 1])["target"], "feat");
}

// TS: 'workspaces created from a named feature branch: land integrates into it, not main'
#[test]
fn integration_workspaces_created_from_a_named_feature_branch_land_integrates_into_it_not_main() {
    let (sb, a) = on_feat(Create::FromFeat);
    integrates_into_the_feature_branch(sb, a);
}

#[test]
fn integration_workspaces_created_from_head_on_a_feature_branch_land_into_the_recorded_target_not_head_s_branch() {
    // setup ran on feat, and still recorded the repository's default branch.
    let (sb, a) = on_feat(Create::FromHead);
    assert_eq!(sb.sql("SELECT value FROM meta WHERE key = 'target'", &[])[0]["value"], "main");
    work(&sb, &a, BY_ALICE);
    let (code, out) = land_json(&sb, &a, &[]);
    assert_eq!(code, land::exit::LANDED, "{}", to_json(&out));
    assert_eq!(out["target"], "main");
    assert_eq!(git(&sb.main, &["show", "main:README.md"]), "# demo, by alice");
    assert_eq!(git(&sb.main, &["show", "feat:README.md"]), "# demo", "the main checkout's feat is untouched");
}

#[test]
fn integration_setup_target_names_the_feature_branch_agents_land_into() {
    let (sb, a) = on_feat_with(Create::FromHead, &["--target", "feat"]);
    integrates_into_the_feature_branch(sb, a);
}

#[test]
fn setup_records_the_integration_branch_once_and_says_so() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("README.md", "# demo\n")]).workspaces(&[]).no_setup());
    git(&sb.main, &["branch", "release"]);
    git(&sb.main, &["checkout", "-q", "-b", "old-side"]);
    let r = sb.mascc(&argv![cmd::SETUP, "--no-hooks"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(
        r.stdout.contains("Integration branch: main (the repository's default branch, recorded now): work lands there, whatever branch a checkout has checked out; change it with `mascc setup --target <branch>`."),
        "{}",
        r.stdout
    );
    let again = sb.mascc(&argv![cmd::SETUP, "--no-hooks"], &sb.main);
    assert!(again.stdout.contains("Integration branch: main (recorded by an earlier setup)"), "{}", again.stdout);
    let set = sb.mascc(&argv![cmd::SETUP, "--no-hooks", "--target", "release"], &sb.main);
    assert!(set.stdout.contains("Integration branch: release (recorded now)"), "{}", set.stdout);
    assert_eq!(sb.sql("SELECT value FROM meta WHERE key = 'target'", &[])[0]["value"], "release");
    let missing = sb.mascc(&argv![cmd::SETUP, "--no-hooks", "--target", "nope"], &sb.main);
    assert_eq!(missing.code, 1);
    assert!(missing.stderr.contains("mascc setup: --target: this repository has no branch nope"), "{}", missing.stderr);
    assert_eq!(sb.sql("SELECT value FROM meta WHERE key = 'target'", &[])[0]["value"], "release");
    // The policy's target wins, and the line says so.
    fs::write(sb.store_path().parent().unwrap().join("policy.json"), to_json(&json!({"version": 1, "target": "main"}))).unwrap();
    let p = sb.mascc(&argv![cmd::SETUP, "--no-hooks"], &sb.main);
    assert!(p.stdout.contains("Integration branch: main (the policy's target; setup recorded release)"), "{}", p.stdout);
}

const PRESERVE: &str = "local/preserve-main-20261214-171133";

/// From SuperTag's handoff (2026-12-15): set up on main, agents in worktrees; then the operator's main checkout switches
/// to an old preservation branch, many commits behind main, and stays there. The target stays main: readiness,
/// warnings, `check` and landings say and use main; status says once where the main checkout is; and the main
/// checkout's own commits on the old branch are never landed by mascc.
#[test]
fn a_main_checkout_on_an_old_side_branch_is_not_the_target() {
    let files: &[(&str, &str)] = &[("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n"), ("README.md", "# demo\n")];
    let sb = Sandbox::with(RepoOptions::new().files(files).workspaces(&[]));
    git(&sb.main, &["branch", PRESERVE]);
    // Agent workspaces made from HEAD while main was checked out (the reflog says "Created from HEAD"), and one
    // detached, as a harness makes them.
    let a = sb.base.join("wt-a");
    git(&sb.main, &["worktree", "add", "-q", "-b", "agent-a", a.s()]);
    let a = a.canonicalize().unwrap();
    let d = sb.base.join("wt-d");
    git(&sb.main, &["worktree", "add", "-q", "--detach", d.s(), "main"]);
    let d = d.canonicalize().unwrap();
    // main moves on; then the main checkout goes back to the old branch.
    sb.write_file(&sb.main, "NEWS.md", "release 2\n");
    commit_all(&sb.main, "release 2");
    git(&sb.main, &["checkout", "-q", PRESERVE]);
    let main0 = git(&sb.main, &["rev-parse", "main"]);

    let s = ClaudeAgent::new(&sb, "s", &a).env(env::DAEMON, "sync");
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    s.bash("git commit -am \"rate 4\"", || {
        commit_all(&a, "rate 4");
        String::new()
    });
    let landing: Vec<String> = sb.sql("SELECT message FROM notification WHERE kind = 'landing' ORDER BY id", &[]).iter().map(|n| n["message"].as_str().unwrap().to_string()).collect();
    assert!(landing.first().is_some_and(|m| m.starts_with("Ready to land into main")), "{landing:?}");
    assert!(sb.sql("SELECT message FROM notification", &[]).iter().all(|n| !n["message"].as_str().unwrap().contains(PRESERVE)), "no notice names the old branch");
    assert!(sb.sql("SELECT target FROM workspace", &[]).iter().all(|r| r["target"] != json!(PRESERVE)), "no workspace records the old branch");
    assert_eq!(sb.json_codes(cmd::CHECK, &a, &[0, 1])["target"], "main");
    assert_eq!(sb.json_codes(cmd::CHECK, &d, &[0, 1])["target"], "main", "a detached workspace too");

    // status: once, in the text; and in --json.
    let st = sb.json(cmd::STATUS, &sb.main);
    assert_eq!(st["target"], json!({"branch": "main", "from": "setup", "mainCheckout": PRESERVE}));
    let text = sb.mascc(cmd::STATUS, &sb.main).stdout;
    let line = format!("the main checkout is on {PRESERVE}, not the integration branch main: work lands into main");
    assert_eq!(text.matches(&line).count(), 1, "{text}");
    assert!(!text.contains(&format!("→ {PRESERVE}")), "{text}");

    // The operator's own session in the main checkout commits on the old branch and ends: nothing lands into main.
    let op = ClaudeAgent::new(&sb, "op", &sb.main).env(env::DAEMON, "sync");
    op.edit("README.md", "# demo", "# demo, preserved");
    op.bash("git commit -am preserved", || {
        commit_all(&sb.main, "preserved");
        String::new()
    });
    op.stop();
    op.end();
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main0, "the main checkout's own commits are not landed by mascc");
    assert!(
        sb.sql("SELECT message FROM notification WHERE kind = 'landing'", &[]).iter().all(|n| !n["message"].as_str().unwrap().contains("your commits on local/")),
        "no readiness for the main checkout's own work"
    );

    // The agent's work lands into main; the old branch and the main checkout stay as they are.
    let (code, out) = land_json(&sb, &a, &[]);
    assert_eq!(code, land::exit::LANDED, "{}", to_json(&out));
    assert_eq!(out["target"], "main");
    assert_eq!(git(&sb.main, &["show", "main:src/app.py"]).lines().next(), Some("RATE = 4"));
    assert_eq!(git(&sb.main, &["show", &format!("{PRESERVE}:src/app.py")]).lines().next(), Some("RATE = 3"));
    assert_eq!(git(&sb.main, &["symbolic-ref", "--short", "HEAD"]), PRESERVE);
}

// TS: 'an explicit target wins'
#[test]
fn integration_an_explicit_target_wins() {
    let (sb, a) = on_feat(Create::FromFeat);
    work(&sb, &a, BY_ALICE);
    assert_eq!(land_json(&sb, &a, &["--target", "main"]).1["target"], "main");
}
