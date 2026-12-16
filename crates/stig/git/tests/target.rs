//! The integration branch, its unit-level parts (landing itself is the
//! conformance suite's).

mod common;

use std::fs;

use common::*;
use mascc_stig_git::find_repo;
use mascc_stig_git::target::*;

#[test]
fn landing_policy_reads_the_named_target_tree_and_ignores_uncommitted_edits() {
    let policy = r#"{"version":1,"landing":{"checks":["true # committed"]}}"#;
    let r = make_repo(&[("README.md", "# demo\n"), (".mascc/policy.json", policy)], &["a"]);
    git(&r.main, &["branch", "integration"]);
    fs::write(r.main.join(".mascc/policy.json"), "{ invalid uncommitted").unwrap();
    for target in ["main", "integration"] {
        let p = target_policy_text(r.wt("a"), target).unwrap();
        assert_eq!(p.text.as_deref(), Some(policy));
        assert_eq!(p.source, format!("{target}:.mascc/policy.json"));
    }
    let e = target_policy_text(r.wt("a"), "missing").unwrap_err();
    assert_eq!(e.to_string(), "missing:.mascc/policy.json: target branch not found");
}

#[test]
fn a_target_without_a_policy_file_means_defaults() {
    let r = make_repo(DEFAULT_FILES, &[]);
    assert_eq!(target_policy_text(&r.main, "main").unwrap(), TargetPolicy { source: "main:.mascc/policy.json".into(), text: None });
}

/// A repo whose main workspace is on `feat` (branched from main), with an agent workspace created as `from_feat` says.
fn feat_repo(from_feat: bool) -> (TestRepo, std::path::PathBuf) {
    let r = make_repo(&[("README.md", "# demo\n")], &[]);
    git(&r.main, &["checkout", "-q", "-b", "feat"]);
    let a = r.base().join("wt-a");
    if from_feat {
        git(&r.main, &["worktree", "add", "-q", "-b", "agent-a", a.to_str().unwrap(), "feat"]);
    } else {
        git(&r.main, &["worktree", "add", "-q", "-b", "agent-a", a.to_str().unwrap()]); // from HEAD (= feat)
    }
    (r, a)
}

#[test]
fn workspaces_created_from_a_named_feature_branch_integrate_into_it_never_the_main_checkouts_branch() {
    for from_feat in [true, false] {
        let (r, a) = feat_repo(from_feat);
        let repo = find_repo(&a).unwrap();
        assert_eq!(created_from(&a, "agent-a"), if from_feat { Some("feat".to_string()) } else { None });
        assert_eq!(main_workspace_branch(&repo).as_deref(), Some("feat"));
        assert_eq!(branch_at(&a).as_deref(), Some("agent-a"));
        let t = integration_target(&repo, &TargetHints { branch: Some("agent-a"), ..Default::default() });
        // Created from HEAD (the main checkout's feat): the repository's default branch, not what HEAD has checked out.
        assert_eq!(t.as_deref(), Some(if from_feat { "feat" } else { "main" }), "from_feat={from_feat}");
        // The target setup recorded comes after a branch named at creation, before the default branch.
        let t = integration_target(&repo, &TargetHints { branch: Some("agent-a"), setup: Some("release"), ..Default::default() });
        assert_eq!(t.as_deref(), Some(if from_feat { "feat" } else { "release" }), "from_feat={from_feat}");
        drop(r);
    }
}

#[test]
fn the_default_branch_is_the_remotes_then_main_then_master_and_the_main_checkouts_only_without_them() {
    let r = make_repo(&[("README.md", "# demo\n")], &[]);
    let repo = find_repo(&r.main).unwrap();
    git(&r.main, &["branch", "trunk"]);
    git(&r.main, &["checkout", "-q", "-b", "old-side"]);
    assert_eq!(mascc_stig_git::git::default_target(&r.main, None).as_deref(), Some("main"));
    // origin/HEAD names the remote's default branch: it wins over main when the repository has that branch.
    let tip = git(&r.main, &["rev-parse", "HEAD"]);
    git(&r.main, &["update-ref", "refs/remotes/origin/trunk", tip.trim()]);
    git(&r.main, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/trunk"]);
    assert_eq!(mascc_stig_git::git::remote_default_branch(&r.main, "origin").as_deref(), Some("trunk"));
    assert_eq!(integration_target(&repo, &TargetHints::default()).as_deref(), Some("trunk"));
    git(&r.main, &["branch", "-D", "trunk"]);
    assert_eq!(integration_target(&repo, &TargetHints::default()).as_deref(), Some("main"), "origin/HEAD names a branch this repository lacks");
    // No origin/HEAD, main or master: the main checkout's branch is the only guess left.
    git(&r.main, &["branch", "-D", "main"]);
    assert_eq!(integration_target(&repo, &TargetHints::default()).as_deref(), Some("old-side"));
}

#[test]
fn resolution_order() {
    let (r, a) = feat_repo(true);
    let repo = find_repo(&a).unwrap();
    let all = TargetHints { explicit: Some("x"), recorded: Some("y"), configured: Some("z"), setup: Some("s"), branch: Some("agent-a") };
    assert_eq!(integration_target(&repo, &all).as_deref(), Some("x"));
    assert_eq!(integration_target(&repo, &TargetHints { explicit: Some(""), ..all }).as_deref(), Some("y"));
    assert_eq!(integration_target(&repo, &TargetHints { explicit: None, recorded: None, ..all }).as_deref(), Some("z"));
    assert_eq!(integration_target(&repo, &TargetHints { explicit: None, recorded: None, configured: None, ..all }).as_deref(), Some("feat"), "created from feat, by name");
    assert_eq!(integration_target(&repo, &TargetHints { explicit: None, recorded: None, configured: None, branch: None, ..all }).as_deref(), Some("s"));
    // The main workspace's own branch is not its own target: main, else master.
    let main_repo = find_repo(&r.main).unwrap();
    assert_eq!(integration_target(&main_repo, &TargetHints { branch: Some("feat"), ..Default::default() }).as_deref(), Some("main"));
    // Detached main workspace: no main workspace branch.
    git(&r.main, &["checkout", "-q", "--detach"]);
    assert_eq!(main_workspace_branch(&main_repo), None);
    assert_eq!(integration_target(&repo, &TargetHints::default()).as_deref(), Some("main"));
    // A branch created from a branch that is gone.
    git(&a, &["checkout", "-q", "-b", "child", "agent-a"]);
    assert_eq!(created_from(&a, "child").as_deref(), Some("agent-a"));
    git(&a, &["checkout", "-q", "--detach"]);
    git(&a, &["branch", "-D", "agent-a"]);
    assert_eq!(created_from(&a, "child"), None);
    assert_eq!(created_from(&a, "nope"), None);
    // Read from the reflog file as `git reflog show` lists it: commits and resets after the creation don't change it, and
    // a packed branch still counts as existing.
    git(&a, &["checkout", "-q", "-b", "grand", "child"]);
    std::fs::write(a.join("g.txt"), "g\n").unwrap();
    git(&a, &["add", "g.txt"]);
    git(&a, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "g"]);
    git(&a, &["reset", "-q", "--hard", "HEAD~1"]);
    git(&a, &["pack-refs", "--all"]);
    assert_eq!(created_from(&a, "grand").as_deref(), Some("child"));
    let listed = git(&a, &["reflog", "show", "--format=%gs", "refs/heads/grand"]);
    assert_eq!(listed.trim_end().rsplit('\n').next(), Some("branch: Created from child"));
}

/// Two landings' compare-and-swaps at the same moment into a branch checked out in a dirty checkout (an embedder's base
/// checkout): one wins, the other finds the target moved and lands on top of it; after every round the
/// checkout's index and files are HEAD's for every file a landing changed, and its own uncommitted files are as they
/// were.
#[test]
fn concurrent_swaps_into_a_dirty_checked_out_target_keep_the_checkout_in_step() {
    use mascc_stig_core::workspace::{Swap, Target};
    use mascc_stig_git::git_worktree::target::LocalTarget;
    let r = make_repo(&[("catalog.js", "items\n"), ("runtime.txt", "r0\n"), ("README.md", "# demo\n")], &["a", "b"]);
    let main = r.main.clone();
    let status = || {
        let mut s: Vec<String> = git(&main, &["status", "--porcelain", "--untracked-files=all"]).lines().map(|l| l.trim().to_string()).collect();
        s.sort();
        s
    };
    let rounds: usize = std::env::var("MASCC_TEST_SWAP_ROUNDS").ok().and_then(|s| s.parse().ok()).unwrap_or(30);
    let mut lost = 0;
    for round in 1..=rounds {
        // The runtime's uncommitted files: an untracked document, a changed tracked file.
        fs::write(main.join("document.md"), format!("notes {round}\n")).unwrap();
        fs::write(main.join("runtime.txt"), format!("r{round}\n")).unwrap();
        let tip = git(&main, &["rev-parse", "main"]);
        for ws in ["a", "b"] {
            git(r.wt(ws), &["reset", "-q", "--hard", &tip]);
        }
        write(r.wt("a"), "catalog.js", &format!("{}item {round}\n", fs::read_to_string(r.wt("a").join("catalog.js")).unwrap()));
        let a = commit_all(r.wt("a"), &format!("a {round}"));
        write(r.wt("b"), &format!("d{round}.js"), &format!("d {round}\n"));
        let b = commit_all(r.wt("b"), &format!("b {round}"));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let swap = |new: String| {
            let (main, tip, barrier) = (main.clone(), tip.clone(), barrier.clone());
            std::thread::spawn(move || {
                let t = LocalTarget::new(&main, "main").turns_in(&main.join(".git"));
                barrier.wait();
                t.swap(&tip, &new)
            })
        };
        let (sa, sb) = (swap(a.clone()), swap(b.clone()));
        let results = [(a, "a", sa.join().unwrap()), (b, "b", sb.join().unwrap())];
        let done = results.iter().filter(|(_, _, s)| matches!(s, Swap::Done)).count();
        assert_eq!(done, 1, "round {round}: exactly one swap wins: {:?}", results.iter().map(|(_, _, s)| s).collect::<Vec<_>>());
        for (_, ws, s) in &results {
            match s {
                Swap::Done => {}
                Swap::Elsewhere { .. } => {
                    // The loser lands again on top of the winner (the landing validates again).
                    lost += 1;
                    let now = git(&main, &["rev-parse", "main"]);
                    git(r.wt(ws), &["merge", "-q", "--no-edit", &now]);
                    let merged = git(r.wt(ws), &["rev-parse", "HEAD"]);
                    let again = LocalTarget::new(&main, "main").turns_in(&main.join(".git")).swap(&now, &merged);
                    assert!(matches!(again, Swap::Done), "round {round}: {again:?}");
                }
                other => panic!("round {round}: {ws}: {other:?}"),
            }
        }
        assert!(git(&main, &["show", "main:catalog.js"]).contains(&format!("item {round}")));
        assert!(!git(&main, &["show", &format!("main:d{round}.js")]).is_empty());
        assert!(!git_fails(&main, &["diff", "--cached", "--quiet"]), "round {round}: the index is HEAD's: {:?}", status());
        assert_eq!(fs::read_to_string(main.join("catalog.js")).unwrap(), git(&main, &["show", "HEAD:catalog.js"]) + "\n", "round {round}");
        assert_eq!(status(), vec!["?? document.md".to_string(), "M runtime.txt".to_string()], "round {round}");
        assert_eq!(fs::read_to_string(main.join("runtime.txt")).unwrap(), format!("r{round}\n"));
    }
    assert_eq!(lost, rounds, "every round had a loser");
}
