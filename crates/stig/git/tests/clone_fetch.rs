//! Fetches into one clone that meet (the sync by fetch): mascc's own fetchers (the clone's
//! background process, the sync of a hook or a command) take turns on `<git dir>/mascc-fetch.lock`, and one that
//! waited finds the tip the other brought; a fetch that loses the ref's lock to another git process (the agent's own
//! `git fetch`) is made again once that process is done, instead of failing the sync with "cannot lock ref". One test:
//! it sets `MASCC_HOME` for the process.

use std::fs;
use std::path::Path;
use std::time::Duration;

use mascc_stig_core::workspace::WorkspaceKind;
use mascc_stig_git::clone::{create, fetch_turn, CloneKind};
use mascc_stig_git::git::git;
use mascc_stig_git::gitinfo::find_repo;

fn g(cwd: &Path, args: &[&str]) -> String {
    git(cwd, args).unwrap_or_else(|e| panic!("git {args:?} in {}: {}", cwd.display(), e.message))
}

/// A new commit on the remote's main, made from a plain clone of it (so the clone under test lacks it).
fn advance(other: &Path, n: u32) -> String {
    g(other, &["pull", "-q", "--ff-only"]);
    fs::write(other.join("n.py"), format!("N = {n}\n")).unwrap();
    g(other, &["add", "-A"]);
    g(other, &["commit", "-q", "-m", &format!("n{n}")]);
    g(other, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    g(other, &["rev-parse", "HEAD"])
}

#[test]
fn fetches_into_one_clone_take_turns_and_outwait_another_gits_ref_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    std::env::set_var("MASCC_HOME", base.join("home"));
    for (k, v) in [("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@t"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@t")] {
        std::env::set_var(k, v);
    }
    let main = base.join("main");
    fs::create_dir(&main).unwrap();
    g(&main, &["init", "-q", "-b", "main"]);
    fs::write(main.join("a.py"), "A = 1\n").unwrap();
    g(&main, &["add", "-A"]);
    g(&main, &["commit", "-q", "-m", "init"]);
    let coord = find_repo(&main).unwrap();
    let data_dir = mascc_stig_core::home::state_dir_for(&coord.common_dir);
    fs::create_dir_all(&data_dir).unwrap();
    let made = create::create(&coord, &data_dir, &create::NewClone { path: &base.join("c1"), branch: "b1", from: "main", target: "main", remote: None }).unwrap();
    let (ws, c1) = (made.workspace.clone(), made.path.clone());
    let other = base.join("other");
    g(&base, &["clone", "-q", &made.remote, &other.to_string_lossy()]);
    let deadline = || mascc_stig_core::clock::wall_ms() + 20_000;
    let tracking = |c: &Path| g(c, &["rev-parse", "refs/remotes/origin/main"]);

    // 1. Another git process (the agent's `git fetch`) holds the remote-tracking ref's lock: the fetch waits it out.
    let tip = advance(&other, 1);
    let lock = c1.join(".git/refs/remotes/origin/main.lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    fs::write(&lock, "").unwrap();
    let fetch = {
        let (ws, tip) = (ws.clone(), tip.clone());
        std::thread::spawn(move || CloneKind.fetch(&ws, &tip, "main", deadline()))
    };
    std::thread::sleep(Duration::from_millis(400));
    assert!(!fetch.is_finished(), "it waits while the ref is locked, instead of failing on the lock");
    fs::remove_file(&lock).unwrap();
    assert_eq!(fetch.join().unwrap(), Ok(()));
    assert_eq!(tracking(&c1), tip);

    // 2. mascc's own fetches take turns: one waits while another (here the test, holding the turn) fetches, then
    // finds the tip that one brought.
    let tip = advance(&other, 2);
    let turn = fetch_turn(&c1.to_string_lossy(), deadline()).expect("the turn");
    let fetch = {
        let (ws, tip) = (ws.clone(), tip.clone());
        std::thread::spawn(move || CloneKind.fetch(&ws, &tip, "main", deadline()))
    };
    std::thread::sleep(Duration::from_millis(400));
    assert!(!fetch.is_finished(), "it waits for the other fetch's turn");
    g(&c1, &["fetch", "-q", "origin", "+refs/heads/main:refs/remotes/origin/main"]);
    drop(turn);
    assert_eq!(fetch.join().unwrap(), Ok(()));
    assert_eq!(tracking(&c1), tip);
    assert_eq!(g(&c1, &["rev-parse", "refs/heads/main"]), tip, "and the clone's main follows");
}
