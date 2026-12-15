//! Conformance: the integration branch. mascc lands into the branch the agents' workspaces were
//! created from (main, or a feature branch the user later merges through a pull request), unless --target names
//! another; the landing policy is read from the target's committed tree (also a branch with no workspace), with the
//! local policy layered on top.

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

/// The main workspace on `feat` (branched from main), with an agent workspace created as `create` says.
fn on_feat(create: Create) -> (Sandbox, PathBuf) {
    let sb = Sandbox::with(RepoOptions::new().files(&[("README.md", "# demo\n")]).workspaces(&[]).no_setup());
    git(&sb.main, &["checkout", "-q", "-b", "feat"]);
    let a = sb.base.join("wt-a");
    match create {
        Create::FromFeat => git(&sb.main, &["worktree", "add", "-q", "-b", "agent-a", a.s(), "feat"]),
        Create::FromHead => git(&sb.main, &["worktree", "add", "-q", "-b", "agent-a", a.s()]), // from HEAD (= feat)
    };
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--no-hooks"], &sb.main).code, 0);
    let a = a.canonicalize().unwrap();
    (sb, a)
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

fn integrates_into_the_feature_branch(create: Create) {
    let (sb, a) = on_feat(create);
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
    integrates_into_the_feature_branch(Create::FromFeat);
}

// TS: 'workspaces created from HEAD on a feature branch: land integrates into it, not main'
#[test]
fn integration_workspaces_created_from_head_on_a_feature_branch_land_integrates_into_it_not_main() {
    integrates_into_the_feature_branch(Create::FromHead);
}

// TS: 'an explicit target wins'
#[test]
fn integration_an_explicit_target_wins() {
    let (sb, a) = on_feat(Create::FromFeat);
    work(&sb, &a, BY_ALICE);
    assert_eq!(land_json(&sb, &a, &["--target", "main"]).1["target"], "main");
}
