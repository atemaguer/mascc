//! The race between the main checkout's own commits (made there with plain git) and the pushes to the shared remote
//! (`clone::remote::RemoteTarget`): when the main checkout's branch and the remote's have diverged,
//! the commit made in the main checkout is not lost. It is merged with the remote's branch and pushed when that merges
//! cleanly; otherwise it stays on the main checkout's branch and under `refs/mascc/unpushed/<branch>`, and the error
//! log says so. One test: it sets `MASCC_HOME` for the process.

use std::fs;
use std::path::Path;

use mascc_stig_core::workspace::{Swap, WorkspaceKind};
use mascc_stig_git::clone::{create, CloneKind};
use mascc_stig_git::git::git;
use mascc_stig_git::gitinfo::find_repo;

fn g(cwd: &Path, args: &[&str]) -> String {
    git(cwd, args).unwrap_or_else(|e| panic!("git {args:?} in {}: {}", cwd.display(), e.message))
}

fn ok(cwd: &Path, args: &[&str]) -> bool {
    git(cwd, args).is_ok()
}

/// Commit `file` = `text` in `cwd` on its current branch.
fn commit(cwd: &Path, file: &str, text: &str, msg: &str) -> String {
    fs::write(cwd.join(file), text).unwrap();
    g(cwd, &["add", "-A"]);
    g(cwd, &["commit", "-q", "-m", msg]);
    g(cwd, &["rev-parse", "HEAD"])
}

#[test]
fn a_commit_made_in_the_main_checkout_is_not_lost_when_the_remote_moved_meanwhile() {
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
    fs::write(main.join("b.py"), "B = 1\n").unwrap();
    g(&main, &["add", "-A"]);
    g(&main, &["commit", "-q", "-m", "init"]);
    let coord = find_repo(&main).unwrap();
    let data_dir = mascc_stig_core::home::state_dir_for(&coord.common_dir);
    fs::create_dir_all(&data_dir).unwrap();
    let made = create::create(&coord, &data_dir, &create::NewClone { path: &base.join("c1"), branch: "b1", from: "main", target: "main", remote: None }).unwrap();
    let c1 = made.path.clone();
    let target = CloneKind.target(&main, "main");
    let remote_main = |r: &str| g(&main, &["ls-remote", r, "refs/heads/main"]).split_whitespace().next().unwrap_or_default().to_string();

    // 1. Diverged, merging cleanly: the main checkout commits a.py with plain git while the remote's main moves by a
    // push of b.py (not through the coordinator). Reading the target merges them and pushes the merge.
    let x = commit(&main, "a.py", "A = 2\n", "plain git in the main checkout");
    let n = commit(&c1, "b.py", "B = 2\n", "pushed elsewhere");
    g(&c1, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let tip = target.tip().expect("a tip");
    assert_eq!(remote_main(&made.remote), tip);
    assert!(ok(&main, &["merge-base", "--is-ancestor", &x, &tip]), "the main checkout's commit is on the remote");
    assert!(ok(&main, &["merge-base", "--is-ancestor", &n, &tip]), "and the remote's");
    assert_eq!(g(&main, &["rev-parse", "main"]), tip, "the main checkout follows");
    assert_eq!((fs::read_to_string(main.join("a.py")).unwrap(), fs::read_to_string(main.join("b.py")).unwrap()), ("A = 2\n".into(), "B = 2\n".into()));

    // 2. The race of a landing: a commit made in the main checkout while a landing's push is under way (the remote's
    // pre-receive hook makes it). The landing is done; the commit is merged after it and pushed.
    g(&c1, &["fetch", "-q", "origin"]);
    g(&c1, &["reset", "-q", "--hard", "origin/main"]);
    let landing = commit(&c1, "b.py", "B = 3\n", "a landing");
    // A landing's candidate is in the coordinator's repository.
    g(&main, &["fetch", "-q", &c1.to_string_lossy(), "HEAD:refs/test/landing"]);
    let hook = Path::new(&made.remote).join("hooks/pre-receive");
    let racer = format!(
        "#!/bin/sh\ncat >/dev/null\nunset GIT_DIR GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_PUSH_OPTION_COUNT\ncd '{}' && [ ! -e raced ] && touch raced && echo 'A = 3' > a.py && git add a.py && git commit -q -m 'plain git during a push'\nexit 0\n",
        main.display()
    );
    fs::write(&hook, racer).unwrap();
    fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    fs::write(main.join(".git/info/exclude"), "raced\n").unwrap();
    let expected = target.tip().unwrap();
    assert_eq!(target.swap(&expected, &landing), Swap::Done);
    fs::remove_file(&hook).unwrap();
    let raced = g(&main, &["log", "--format=%H", "--grep", "plain git during a push", "main"]);
    assert!(!raced.is_empty(), "the hook made its commit");
    let now = remote_main(&made.remote);
    assert!(ok(&main, &["merge-base", "--is-ancestor", &landing, &now]), "the landing is on the remote");
    assert!(ok(&main, &["merge-base", "--is-ancestor", &raced, &now]), "and so is the commit made during its push");
    assert_eq!(g(&main, &["rev-parse", "main"]), now, "the main checkout follows");

    // 3. Diverged with a conflict: nothing is merged. The commit stays on the main checkout's branch and under
    // refs/mascc/unpushed/main; the remote's tip is the target.
    let y = commit(&main, "a.py", "A = 4\n", "plain git, conflicting");
    g(&c1, &["fetch", "-q", "origin"]);
    g(&c1, &["reset", "-q", "--hard", "origin/main"]);
    let m = commit(&c1, "a.py", "A = 5\n", "pushed elsewhere, conflicting");
    g(&c1, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    assert_eq!(target.tip().as_deref(), Some(m.as_str()), "the remote's tip");
    assert_eq!(g(&main, &["rev-parse", "main"]), y, "the main checkout's commit is kept");
    assert_eq!(g(&main, &["rev-parse", "refs/mascc/unpushed/main"]), y, "and named");
    let log = fs::read_to_string(data_dir.join("errors.log")).unwrap_or_default();
    assert!(log.contains("refs/mascc/unpushed/main"), "{log}");
}
