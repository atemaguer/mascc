//! mascc_stig_hooks::brought on real repositories. In a test binary of their own: these tests spawn git from parallel
//! threads, and on macOS a child spawned on one thread can inherit an fd another thread just opened, before it is
//! marked close-on-exec: the library's coalesce tests would see their lock still held.

use mascc_stig_hooks::brought::{drop_git_brought, git_moved_files, is_commit_of};
use mascc_stig_core::types::{AccessMode, AccessRecord, ResourceKey};
use serde_json::json;
use std::path::Path;
use std::process::Command;

/// git in `root`, with an identity of its own: no user config, and none needed from the machine (a CI runner has none,
/// and git refuses to merge without one).
fn git_cmd(root: &Path, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    c.args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    c
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = git_cmd(root, args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn reported(path: &str) -> AccessRecord {
    let mut a = AccessRecord::new(AccessMode::Write);
    a.resource = Some(ResourceKey::file("repo", path));
    a.workspace_id = Some("ws".into());
    a.detail = Some(json!({ "via": "bashEditDiff" }).as_object().unwrap().clone());
    a
}

fn paths(accesses: &[AccessRecord]) -> Vec<&str> {
    accesses.iter().map(|a| a.resource.as_ref().unwrap().path.as_str()).collect()
}

#[test]
fn a_commit_is_the_calls_a_fast_forward_and_what_it_brings_are_gits() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let r = root.to_str().unwrap();
    git(root, &["init", "-q"]);
    std::fs::write(root.join("f.txt"), "one\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "one"]);
    let c1 = git(root, &["rev-parse", "HEAD"]);
    std::fs::write(root.join("g.txt"), "two\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "two"]);
    let c2 = git(root, &["rev-parse", "HEAD"]);
    assert!(is_commit_of(r, Some(&c1), Some(&c2)), "a commit");
    assert!(!git_moved_files(r, Some(&c1), Some(&c2), false));

    // The same move, made by a fast-forward: git's.
    git(root, &["reset", "-q", "--hard", &c1]);
    git(root, &["merge", "-q", "--ff-only", &c2]);
    assert!(!is_commit_of(r, Some(&c1), Some(&c2)), "a fast-forward");
    assert!(git_moved_files(r, Some(&c1), Some(&c2), true));
    // The call reported g.txt (git's) and mine.txt (the command's own, new).
    std::fs::write(root.join("mine.txt"), "mine\n").unwrap();
    let mut accesses = vec![reported("g.txt"), reported("mine.txt")];
    drop_git_brought(&mut accesses, r, Some("ws"));
    assert_eq!(paths(&accesses), ["mine.txt"]);
    // Another workspace's records are not judged here.
    let mut other = vec![reported("g.txt")];
    drop_git_brought(&mut other, r, Some("ws-other"));
    assert_eq!(paths(&other), ["g.txt"]);
}

#[test]
fn a_merge_stopped_half_way_brings_the_other_sides_files() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let r = root.to_str().unwrap();
    git(root, &["init", "-q"]);
    std::fs::write(root.join("f.txt"), "one\n").unwrap();
    std::fs::write(root.join("h.txt"), "h\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "one"]);
    git(root, &["checkout", "-q", "-b", "side"]);
    std::fs::write(root.join("g.txt"), "theirs\n").unwrap();
    std::fs::write(root.join("h.txt"), "theirs\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "side"]);
    git(root, &["checkout", "-q", "main"]);
    std::fs::write(root.join("h.txt"), "mine\n").unwrap();
    git(root, &["commit", "-q", "-am", "mine"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    let st = git_cmd(root, &["merge", "-q", "side"]).output().unwrap();
    assert!(!st.status.success(), "a conflict");
    assert!(git_cmd(root, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).status().unwrap().success(), "stopped half-way, not refused: {st:?}");
    assert!(!git_moved_files(r, Some(&head), Some(&head), false), "HEAD stayed, and the command runs no merge");
    assert!(git_moved_files(r, Some(&head), Some(&head), true));
    std::fs::write(root.join("f.txt"), "edited too\n").unwrap();
    let mut accesses = vec![reported("g.txt"), reported("h.txt"), reported("f.txt")];
    drop_git_brought(&mut accesses, r, Some("ws"));
    assert_eq!(paths(&accesses), ["f.txt"]);
}
