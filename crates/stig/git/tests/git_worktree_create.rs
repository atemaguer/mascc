//! The git part of `git-worktree` workspaces on temporary repositories: creating, removing, pruning and adopting worktrees,
//! branch deletion, foreign bases, and the worktree lock.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;
use mascc_stig_git::find_repo;
use mascc_stig_git::git_worktree::list_worktrees;
use mascc_stig_git::git_worktree::create::*;
use mascc_stig_git::git_worktree::files::worktree_changes;

fn data_dir(r: &TestRepo) -> PathBuf {
    let d = r.base().join("data");
    fs::create_dir_all(&d).unwrap();
    d
}

fn new_opts<'a>() -> NewWorktree<'a> {
    NewWorktree { branch_prefix: "mascc/", now_ms: 1_763_700_000_000, ..Default::default() }
}

fn create(r: &TestRepo, o: &NewWorktree<'_>) -> Result<CreatedWorktree, WorkspaceError> {
    let repo = find_repo(&r.main).unwrap();
    let wts = list_worktrees(&repo.common_dir);
    create_worktree(&repo, &data_dir(r), &wts, o)
}

#[test]
fn creates_a_worktree_from_the_integration_branch_outside_the_repo() {
    let r = make_repo(DEFAULT_FILES, &[]);
    git(&r.main, &["checkout", "-q", "-b", "feat"]);
    // The main checkout's branch alone is not the integration branch: main is.
    assert_eq!(create(&r, &NewWorktree { name: Some("plain"), ..new_opts() }).unwrap().target, "main");
    // The configured target (the policy's, or the one setup recorded): feat.
    let new_opts = || NewWorktree { configured_target: Some("feat"), ..new_opts() };
    let w = create(&r, &NewWorktree { task: Some("T-1"), ..new_opts() }).unwrap();
    assert_eq!(w.branch, "mascc/t-1");
    assert_eq!(w.name, "t-1");
    assert_eq!(w.target, "feat");
    assert_eq!(w.base, git(&r.main, &["rev-parse", "feat"]));
    assert_eq!(w.path, fs::canonicalize(r.base().join("main.worktrees/t-1")).unwrap());
    assert!(!w.path.starts_with(&r.main), "outside the main checkout");
    assert_eq!(git(&w.path, &["rev-parse", "HEAD"]), w.base);
    // From the branch name, so the reflog records where it came from.
    assert_eq!(mascc_stig_git::target::created_from(&w.path, "mascc/t-1").as_deref(), Some("feat"));
    assert!(data_dir(&r).join("worktree.lock").exists(), "created under the worktree lock");

    // The same name again: the next free one.
    let w2 = create(&r, &NewWorktree { task: Some("T-1"), ..new_opts() }).unwrap();
    assert_eq!((w2.name.as_str(), w2.branch.as_str()), ("t-1-2", "mascc/t-1-2"));
    // A branch taken by someone else also moves the name on.
    git(&r.main, &["branch", "mascc/x"]);
    assert_eq!(create(&r, &NewWorktree { name: Some("x"), ..new_opts() }).unwrap().name, "x-2");
    // A generated name.
    // (1763700000000).toString(36) = "mi8dfxmo": its last six characters.
    assert_eq!(create(&r, &new_opts()).unwrap().name, "wt-8dfxmo");
}

#[test]
fn explicit_target_root_and_dir() {
    let r = make_repo(DEFAULT_FILES, &[]);
    git(&r.main, &["branch", "integration"]);
    let w = create(&r, &NewWorktree { name: Some("n"), target: Some("integration"), policy_root: Some("../trees"), branch_prefix: "agents/", ..new_opts() }).unwrap();
    assert_eq!(w.path, fs::canonicalize(r.base().join("trees/n")).unwrap());
    assert_eq!((w.branch.as_str(), w.target.as_str()), ("agents/n", "integration"));
    let w = create(&r, &NewWorktree { name: Some("d"), dir: Some("../exact"), ..new_opts() }).unwrap();
    assert_eq!(w.path, fs::canonicalize(r.base().join("exact")).unwrap());

    let e = create(&r, &NewWorktree { target: Some("nope"), ..new_opts() }).unwrap_err();
    assert_eq!(e.to_string(), "integration branch nope not found");
    let e = create(&r, &NewWorktree { name: Some("in"), dir: Some("inside"), ..new_opts() }).unwrap_err();
    assert_eq!(e.to_string(), format!("{} is inside the worktree {}; put worktrees outside the repository", r.main.join("inside").display(), r.main.display()));
    fs::create_dir_all(r.base().join("full")).unwrap();
    fs::write(r.base().join("full/x"), "x").unwrap();
    let e = create(&r, &NewWorktree { name: Some("f"), dir: Some("../full"), ..new_opts() }).unwrap_err();
    assert_eq!(e.to_string(), format!("{} already exists and is not empty", r.base().join("full").display()));
}

#[test]
fn no_integration_branch() {
    let r = make_repo(DEFAULT_FILES, &[]);
    git(&r.main, &["branch", "-m", "main", "trunk"]);
    git(&r.main, &["checkout", "-q", "--detach"]);
    let e = create(&r, &new_opts()).unwrap_err();
    assert_eq!(e.to_string(), "no integration branch found (pass --target <branch>)");
}

#[test]
fn the_post_checkout_hook_sees_the_creating_flag() {
    let r = make_repo(DEFAULT_FILES, &[]);
    let hooks = r.main.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let log = r.base().join("hook.log");
    fs::write(hooks.join("post-checkout"), format!("#!/bin/sh\necho \"$1 ${{MASCC_CREATING_WORKTREE:-unset}}\" >> '{}'\n", log.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(hooks.join("post-checkout"), fs::Permissions::from_mode(0o755)).unwrap();
    create(&r, &NewWorktree { name: Some("h"), ..new_opts() }).unwrap();
    assert_eq!(fs::read_to_string(&log).unwrap(), format!("{} 1\n", "0".repeat(40)));
    assert_eq!(std::env::var(CREATING_ENV).ok(), None, "not set in this process");
}

#[test]
fn remove_drops_the_branch_only_without_work_to_land() {
    let r = make_repo(DEFAULT_FILES, &[]);
    let repo = find_repo(&r.main).unwrap();
    let d = data_dir(&r);
    let w = create(&r, &NewWorktree { name: Some("empty"), ..new_opts() }).unwrap();
    let rec = WorkspaceRef { branch: Some(&w.branch), base_commit: Some(&w.base), target: Some("main") };
    assert_eq!(must_keep_git(&r.main, &w.path, &rec), None);
    let removed = remove_worktree(&repo, &d, &w.path).unwrap();
    assert_eq!(removed, RemovedWorktree { path: w.path.clone(), removed: true });
    assert!(!w.path.exists());
    assert_eq!(drop_branch(&r.main, &rec), BranchOutcome { deleted: Some("mascc/empty".into()), kept: None });
    assert!(!branch_exists(&r.main, "mascc/empty"));
    // Already gone: pruned, not an error.
    assert!(!remove_worktree(&repo, &d, &w.path).unwrap().removed);
    assert_eq!(drop_branch(&r.main, &rec), BranchOutcome::default());

    let w = create(&r, &NewWorktree { name: Some("busy"), ..new_opts() }).unwrap();
    let rec = WorkspaceRef { branch: Some(&w.branch), base_commit: Some(&w.base), target: Some("main") };
    write(&w.path, "new.txt", "x\n");
    assert_eq!(must_keep_git(&r.main, &w.path, &rec).as_deref(), Some("1 changed or untracked file"));
    write(&w.path, "new2.txt", "x\n");
    assert_eq!(must_keep_git(&r.main, &w.path, &rec).as_deref(), Some("2 changed or untracked files"));
    commit_all(&w.path, "work");
    assert_eq!(must_keep_git(&r.main, &w.path, &rec).as_deref(), Some("1 commit to land"));
    assert_eq!(unlanded(&r.main, "refs/heads/mascc/busy", &rec), Some(1));
    // Checked out: kept (the worktree still has it).
    let landed = WorkspaceRef { target: Some("mascc/busy"), ..rec };
    assert_eq!(drop_branch(&r.main, &landed), BranchOutcome { deleted: None, kept: Some("checked out elsewhere".into()) });
    remove_worktree(&repo, &d, &w.path).unwrap();
    assert_eq!(drop_branch(&r.main, &rec), BranchOutcome { deleted: None, kept: Some("1 commit to land".into()) });
    assert!(branch_exists(&r.main, "mascc/busy"));
    // Once the target has the commits, nothing is left to land.
    git(&r.main, &["merge", "-q", "--ff-only", "mascc/busy"]);
    assert_eq!(drop_branch(&r.main, &rec).deleted.as_deref(), Some("mascc/busy"));
    // An unknown base keeps the branch.
    git(&r.main, &["branch", "orphan"]);
    let unknown = WorkspaceRef { branch: Some("orphan"), base_commit: Some(&"1".repeat(40)), target: None };
    assert_eq!(drop_branch(&r.main, &unknown).kept.as_deref(), Some("its base is unknown"));
    assert_eq!(unlanded(&r.main, "orphan", &WorkspaceRef { base_commit: None, ..unknown }), None);
}

#[test]
fn local_hook_files_are_not_changes() {
    let r = make_repo(DEFAULT_FILES, &[]);
    write(&r.main, ".claude/settings.local.json", "{}\n");
    write(&r.main, ".codex/hooks.json", "{}\n");
    write(&r.main, ".codex/config.toml", "x\n");
    assert_eq!(worktree_changes(&r.main).as_deref(), Some(""));
    write(&r.main, ".codex/notes.txt", "draft\n");
    assert_eq!(worktree_changes(&r.main).as_deref(), Some("?? .codex/notes.txt"));
    assert_eq!(worktree_changes(r.base().join("nowhere")), None);
}

#[test]
fn prune_forgets_deleted_worktrees() {
    let r = make_repo(DEFAULT_FILES, &["gone"]);
    let repo = find_repo(&r.main).unwrap();
    fs::remove_dir_all(r.wt("gone")).unwrap();
    assert!(git(&r.main, &["worktree", "list", "--porcelain"]).contains("prunable"));
    prune_worktrees(&repo, &data_dir(&r)).unwrap();
    assert!(!git(&r.main, &["worktree", "list", "--porcelain"]).contains("wt-gone"));
}

#[test]
fn adoption_base_and_detached_worktrees() {
    let r = make_repo(DEFAULT_FILES, &[]);
    // A worktree just created from main: HEAD is shared with main, so it is the base.
    let fresh = r.base().join("fresh");
    git(&r.main, &["worktree", "add", "-q", "-b", "fresh", fresh.to_str().unwrap()]);
    let h = adopt_head(&fresh).unwrap();
    assert_eq!(h.branch.as_deref(), Some("fresh"));
    assert_eq!(adopted_base(&fresh, &h.head, h.branch.as_deref(), Some("main")), h.head);
    // Own commits before mascc saw it: the base is their merge base with the target.
    let start = h.head.clone();
    write(&fresh, "own.txt", "x\n");
    let own = commit_all(&fresh, "own");
    assert_eq!(adopted_base(&fresh, &own, Some("fresh"), Some("main")), start);
    assert_eq!(adopted_base(&fresh, &own, Some("fresh"), None), own, "no target: HEAD");

    // A detached worktree (Codex) gets a branch at HEAD.
    let det = r.base().join("det");
    git(&r.main, &["worktree", "add", "-q", "--detach", det.to_str().unwrap()]);
    assert_eq!(adopt_head(&det).unwrap().branch, None);
    git(&r.main, &["branch", "mascc/task-7"]);
    let (branch, head) = branch_detached(&det, "mascc/", "Task 7").unwrap();
    assert_eq!(branch, "mascc/task-7-2");
    assert_eq!(head, git(&r.main, &["rev-parse", "HEAD"]));
    assert_eq!(git(&det, &["symbolic-ref", "--short", "HEAD"]), "mascc/task-7-2");

    let empty = tempfile::tempdir().unwrap();
    git(empty.path(), &["init", "-q"]);
    assert_eq!(adopt_head(empty.path()), None);
    assert_eq!(branch_detached(empty.path(), "mascc/", "x").unwrap_err().to_string(), "the worktree has no commits");
}

#[test]
fn foreign_base_finds_history_the_target_lacks() {
    let r = make_repo(DEFAULT_FILES, &[]);
    // `origin/main` has a commit that the integration branch `feat` lacks; a worktree created from it carries it.
    git(&r.main, &["checkout", "-q", "-b", "feat"]);
    git(&r.main, &["checkout", "-q", "main"]);
    write(&r.main, "upstream.txt", "u\n");
    let up = commit_all(&r.main, "upstream change");
    git(&r.main, &["update-ref", "refs/remotes/origin/main", &up]);
    git(&r.main, &["update-ref", "refs/remotes/origin/HEAD", &up]);
    let wt = r.base().join("cc");
    git(&r.main, &["worktree", "add", "-q", "-b", "cc", wt.to_str().unwrap(), "origin/main"]);
    write(&wt, "mine.txt", "m\n");
    commit_all(&wt, "own work");

    let f = foreign_base(&r.main, Some(&up), "feat", Some("cc")).unwrap();
    assert_eq!(f.base, up);
    assert_eq!(f.commits.len(), 1);
    assert_eq!((f.commits[0].sha.as_str(), f.commits[0].subject.as_str()), (up.as_str(), "upstream change"));
    assert_eq!(f.from.as_deref(), Some("origin/main"), "a remote ref is preferred");
    // Based on the integration branch itself: nothing foreign.
    let feat = git(&r.main, &["rev-parse", "feat"]);
    assert_eq!(foreign_base(&r.main, Some(&feat), "feat", Some("cc")), None);
    // Into main, which has the commit: nothing foreign.
    assert_eq!(foreign_base(&r.main, Some(&up), "main", Some("cc")), None);
    assert_eq!(foreign_base(&r.main, None, "feat", None), None);
    assert_eq!(foreign_base(&r.main, Some(&up), "nope", None), None);
    // The worktree's own commits, on no other branch, are not foreign.
    let tip = git(&wt, &["rev-parse", "HEAD"]);
    let own_only = foreign_base(&r.main, Some(&tip), "feat", Some("cc")).unwrap();
    assert_eq!(own_only.commits.iter().map(|c| c.sha.as_str()).collect::<Vec<_>>(), vec![up.as_str()]);
}

#[test]
fn concurrent_creations_serialise_on_the_worktree_lock() {
    let r = make_repo(DEFAULT_FILES, &[]);
    let main: &Path = &r.main;
    let d = data_dir(&r);
    let names: Vec<String> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..4)
            .map(|_| {
                let d = d.clone();
                s.spawn(move || {
                    let repo = find_repo(main).unwrap();
                    let wts = list_worktrees(&repo.common_dir);
                    create_worktree(&repo, &d, &wts, &NewWorktree { name: Some("same"), ..new_opts() }).unwrap().name
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(sorted, vec!["same", "same-2", "same-3", "same-4"]);
    assert_eq!(list_worktrees(r.common_dir()).len(), 5);
}

#[test]
fn worktrees_root_defaults_next_to_the_main_worktree() {
    let r = make_repo(DEFAULT_FILES, &["a"]);
    let repo = find_repo(r.wt("a")).unwrap();
    assert_eq!(main_root(&repo).as_deref(), Some(r.main.as_path()));
    assert_eq!(worktrees_root(&repo, None), PathBuf::from(format!("{}.worktrees", r.main.display())));
    assert_eq!(worktrees_root(&repo, Some("../w")), r.base().join("w"));
    assert_eq!(worktrees_root(&repo, Some("/abs/w")), PathBuf::from("/abs/w"));
    assert_eq!(free_name(&r.main, "", "a", None), "a-2");
    assert_eq!(free_name(&r.main, "", "zz", Some(r.base())), "zz");
    fs::create_dir(r.base().join("zz")).unwrap();
    assert_eq!(free_name(&r.main, "", "zz", Some(r.base())), "zz-2");
}
