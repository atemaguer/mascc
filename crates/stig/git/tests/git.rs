//! The git wrappers on temporary repositories: every query.

mod common;

use std::fs;

use common::{commit_all, git_fails, make_repo, write, DEFAULT_FILES};
use mascc_stig_git::git::*;
use mascc_stig_git::git::git;
use mascc_stig_git::git_worktree::{worktree_base, worktree_changed_files, worktree_hunks, worktree_op, WorktreeOp};

#[test]
fn memoized_answers_match_git_and_workspace_queries_are_not_memoized() {
    let r = make_repo(DEFAULT_FILES, &[]);
    let c1 = common::git(&r.main, &["rev-parse", "HEAD"]);
    assert_eq!(git(&r.main, &["show", &format!("{c1}:README.md")]).unwrap(), "# demo");
    assert_eq!(git(&r.main, &["show", &format!("{c1}:README.md")]).unwrap(), "# demo");
    assert_eq!(git_maybe(&r.main, &["show", &format!("{c1}:missing.md")]), None);
    fs::write(r.main.join("README.md"), "# changed\n").unwrap();
    assert_eq!(worktree_changed_files(&r.main, &c1), vec!["README.md"]);
    common::git(&r.main, &["commit", "-qam", "two"]);
    let c2 = common::git(&r.main, &["rev-parse", "HEAD"]);
    fs::write(r.main.join("new.md"), "x\n").unwrap();
    assert_eq!(worktree_changed_files(&r.main, &c1), vec!["README.md", "new.md"]);
    for _ in 0..2 {
        assert!(is_ancestor(&r.main, &c1, &c2));
        assert!(!is_ancestor(&r.main, &c2, &c1));
        assert_eq!(git(&r.main, &["rev-parse", &format!("{c2}^")]).unwrap(), c1);
    }
}

#[test]
fn git_error_carries_the_message_args_and_code() {
    let r = make_repo(DEFAULT_FILES, &[]);
    let e = git(&r.main, &["rev-parse", "--verify", "nope"]).unwrap_err();
    assert_eq!(e.code, Some(128));
    assert_eq!(e.args, vec!["rev-parse", "--verify", "nope"]);
    assert!(e.message.starts_with("git rev-parse --verify nope: fatal: "), "{}", e.message);
    let quiet = git(&r.main, &["rev-parse", "--verify", "--quiet", "nope"]).unwrap_err();
    assert!(quiet.message.ends_with(": failed"), "{}", quiet.message);
}

#[test]
fn revisions_bases_and_commits_between() {
    let r = make_repo(DEFAULT_FILES, &["a"]);
    let base = rev_parse(&r.main, "HEAD").unwrap();
    assert_eq!(rev_parse(&r.main, "refs/heads/nope"), None);
    write(r.wt("a"), "a.txt", "a\n");
    let a1 = commit_all(r.wt("a"), "a1");
    write(r.wt("a"), "a.txt", "aa\n");
    let a2 = commit_all(r.wt("a"), "a2");
    write(&r.main, "m.txt", "m\n");
    let m1 = commit_all(&r.main, "m1");
    assert_eq!(merge_base(&r.main, &a2, &m1).as_deref(), Some(base.as_str()));
    assert_eq!(commits_between(&r.main, &base, &a2), vec![a1.clone(), a2.clone()]);
    assert_eq!(commits_between(&r.main, &a2, &base), Vec::<String>::new());
    assert_eq!(changed_files(&r.main, &base, &a2), vec!["a.txt"]);
    assert!(blob_at(&r.main, &a2, "a.txt").is_some());
    assert_eq!(blob_at(&r.main, &base, "a.txt"), None);
    let blob = blob_at(&r.main, &a2, "a.txt").unwrap();
    assert!(has_object(&r.main, &blob));
    assert!(!has_object(&r.main, &"0".repeat(40)));
    assert_eq!(default_target(&r.main, None).as_deref(), Some("main"));
    assert_eq!(default_target(&r.main, Some("feat")).as_deref(), Some("feat"));
}

#[test]
fn hunks_between_commits_the_workspace_and_blobs() {
    let r = make_repo(&[("f.txt", "1\n2\n3\n4\n5\n")], &[]);
    let c1 = common::git(&r.main, &["rev-parse", "HEAD"]);
    write(&r.main, "f.txt", "1\nTWO\n3\n4\n5\nsix\n");
    let c2 = commit_all(&r.main, "c2");
    let want = vec![Hunk { old: (2, 2), new: (2, 2) }, Hunk { old: (6, 5), new: (6, 6) }];
    assert_eq!(diff_hunks(&r.main, &c1, &c2, "f.txt"), want);
    write(&r.main, "f.txt", "1\n3\n4\n5\nsix\n");
    assert_eq!(worktree_hunks(&r.main, &c1, "f.txt"), vec![Hunk { old: (2, 2), new: (2, 1) }, Hunk { old: (6, 5), new: (5, 5) }]);
    let b1 = blob_at(&r.main, &c1, "f.txt").unwrap();
    let b2 = blob_at(&r.main, &c2, "f.txt").unwrap();
    assert_eq!(blob_hunks(&r.main, &b1, &b2), Some(want));
    assert_eq!(blob_hunks(&r.main, &b1, &"0".repeat(40)), None);
}

#[test]
fn worktree_op_and_base_during_a_merge_and_a_rebase() {
    let r = make_repo(&[("f.txt", "base\n"), ("g.txt", "g\n")], &["a"]);
    let a = r.wt("a").to_path_buf();
    write(&r.main, "f.txt", "main\n");
    write(&r.main, "g.txt", "g main\n");
    let m = commit_all(&r.main, "main change");
    write(&a, "f.txt", "a\n");
    let a1 = commit_all(&a, "a change");
    let base = common::git(&r.main, &["merge-base", &m, &a1]);
    assert_eq!(worktree_op(&a), WorktreeOp { head: Some(a1.clone()), merging: vec![], rebasing: false });
    assert_eq!(worktree_base(&r.main, &m, &a, None).as_deref(), Some(base.as_str()));

    // A merge stopped on a conflict: what it brings in from main is not the work's own change.
    assert!(git_fails(&a, &["merge", "-q", "main"]));
    let op = worktree_op(&a);
    assert_eq!(op.merging, vec![m.clone()]);
    assert_eq!(worktree_base(&r.main, &m, &a, None).as_deref(), Some(m.as_str()));
    common::git(&a, &["merge", "--abort"]);

    // A rebase stopped on a conflict: HEAD, already on the new base.
    assert!(git_fails(&a, &["rebase", "main"]));
    let op = worktree_op(&a);
    assert!(op.rebasing);
    assert_eq!(op.head.as_deref(), Some(m.as_str()));
    assert_eq!(worktree_base(&r.main, &m, &a, Some(&a1)).as_deref(), Some(m.as_str()));
    common::git(&a, &["rebase", "--abort"]);
    assert_eq!(worktree_base(&r.main, &m, &a, Some(&a1)).as_deref(), Some(base.as_str()));
    // A workspace that is gone: the tip given.
    assert_eq!(worktree_base(&r.main, &m, r.base().join("gone"), Some(&a1)).as_deref(), Some(base.as_str()));
    assert_eq!(worktree_base(&r.main, &m, r.base().join("gone"), None), None);
}

#[test]
fn run_reports_exit_codes_env_and_timeouts() {
    let r = make_repo(DEFAULT_FILES, &[]);
    let ok = run(&r.main, &["rev-parse", "--abbrev-ref", "HEAD"], &RunOpts::default()).unwrap();
    assert_eq!((ok.code, ok.out.as_str()), (0, "main"));
    let bad = run(&r.main, &["rev-parse", "--verify", "nope"], &RunOpts::default()).unwrap();
    assert_eq!(bad.code, 128);
    assert!(bad.err.starts_with("fatal:"));
    let input = b"hello\n";
    let h = run(&r.main, &["hash-object", "--stdin"], &RunOpts { input: Some(input), ..Default::default() }).unwrap();
    assert_eq!(h.out, mascc_stig_git::hash::blob_oid(input));
    // A scratch index through the environment.
    let scratch = r.base().join("scratch.index");
    let env_val = scratch.clone().into_os_string();
    let o = RunOpts { env: vec![("GIT_INDEX_FILE", env_val.as_os_str())], ..Default::default() };
    run(&r.main, &["read-tree", "HEAD"], &o).unwrap();
    assert!(scratch.exists());
    // merge-tree's exit 1 is an answer, not an error.
    let mt = run(&r.main, &["merge-tree", "--write-tree", "HEAD", "HEAD"], &RunOpts::default()).unwrap();
    assert_eq!(mt.code, 0);
    let slow = run(
        &r.main,
        &["-c", "alias.slow=!sleep 5", "slow"],
        &RunOpts { timeout: Some(std::time::Duration::from_millis(100)), ..Default::default() },
    );
    assert_eq!(slow, Err(RunError::Timeout));
}

#[test]
fn a_scratch_index_keeps_the_index_time_so_a_same_size_edit_is_not_racily_clean() {
    // git trusts a cached stat only if the file is older than the index. Copy the index now, keeping its time, and a
    // same-size edit made in the same second still shows as modified to `git add -A` on the copy.
    let r = make_repo(&[("f.txt", "aaaa\n")], &[]);
    let index = r.main.join(".git/index");
    let dest = r.base().join("copy.index");
    copy_index_keeping_time(&index, &dest).unwrap();
    assert_eq!(fs::metadata(&dest).unwrap().modified().unwrap(), fs::metadata(&index).unwrap().modified().unwrap());
    fs::write(r.main.join("f.txt"), "bbbb\n").unwrap();
    let env_val = dest.clone().into_os_string();
    let o = RunOpts { env: vec![("GIT_INDEX_FILE", env_val.as_os_str())], ..Default::default() };
    run(&r.main, &["add", "-A", "--", "."], &o).unwrap();
    let tree = run(&r.main, &["write-tree"], &o).unwrap().out;
    let head_tree = common::git(&r.main, &["rev-parse", "HEAD^{tree}"]);
    assert_ne!(tree, head_tree, "the edit is in the scratch index's tree");
}

#[test]
fn sort_js_orders_by_utf16_units() {
    let mut v = vec!["b".to_string(), "B".into(), "a".into(), "\u{ff61}".into(), "\u{1f600}".into()];
    sort_js(&mut v);
    // U+1F600 is a surrogate pair (0xD83D …), which sorts before U+FF61 in UTF-16, after it in UTF-8.
    assert_eq!(v, vec!["B", "a", "b", "\u{1f600}", "\u{ff61}"]);
}
