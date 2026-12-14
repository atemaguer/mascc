//! The `clone` kind through its contract, on real git: a clone made from a repository, its published
//! state read in the coordinator's repository with the clone's directory gone, the sync by fetch, and the landing by
//! push with its outcomes (moved; another tip won; refused). One test: it sets `MASCC_HOME` for the process.

use std::fs;
use std::path::Path;

use mascc_stig_core::workspace::{Published, SyncOutcome, Swap, WorkspaceKind};
use mascc_stig_git::clone::{self, create, wip, CloneKind};
use mascc_stig_git::git::git;
use mascc_stig_git::gitinfo::find_repo;

fn g(cwd: &Path, args: &[&str]) -> String {
    git(cwd, args).unwrap_or_else(|e| panic!("git {args:?} in {}: {}", cwd.display(), e.message))
}

#[test]
fn a_clone_publishes_is_read_through_its_ref_syncs_by_fetch_and_lands_by_push() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    std::env::set_var("MASCC_HOME", base.join("home"));
    for (k, v) in [("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@t"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@t")] {
        std::env::set_var(k, v);
    }
    let main = base.join("main");
    fs::create_dir(&main).unwrap();
    g(&main, &["init", "-q", "-b", "main"]);
    fs::write(main.join("a.py"), "def f(x):\n    return x\n").unwrap();
    g(&main, &["add", "-A"]);
    g(&main, &["commit", "-q", "-m", "init"]);
    let coord = find_repo(&main).unwrap();
    let data_dir = mascc_stig_core::home::state_dir_for(&coord.common_dir);
    fs::create_dir_all(&data_dir).unwrap();

    // Make it: the default remote is a bare repository in the state directory, with main on it.
    let made = create::create(&coord, &data_dir, &create::NewClone { path: &base.join("c1"), branch: "b1", from: "main", target: "main", remote: None }).unwrap();
    let ws = made.workspace.clone();
    assert_eq!(ws.kind, "clone");
    assert!(made.remote.ends_with("remote.git"), "{}", made.remote);
    assert_eq!(clone::index(&data_dir).clones.len(), 1);
    fs::create_dir(made.path.join("sub")).unwrap();
    assert_eq!(CloneKind.resolve(&made.path.join("sub").to_string_lossy()).map(|w| w.id), Some(ws.id.clone()), "a directory inside it resolves to it");
    // Another remote is refused.
    let e = create::create(&coord, &data_dir, &create::NewClone { path: &base.join("c2"), branch: "b2", from: "main", target: "main", remote: Some("/elsewhere.git") }).unwrap_err();
    assert!(e.to_string().contains("share the remote"), "{e}");

    // A write, published; then the directory goes: the coordinator still reads it from the ref.
    fs::write(made.path.join("a.py"), "def f(x, y):\n    return x + y\n").unwrap();
    fs::write(made.path.join("new.py"), "N = 1\n").unwrap();
    assert!(matches!(wip::publish(&ws, 0), Published::Pushed { .. }));
    assert_eq!(wip::publish(&ws, 0), Published::Unchanged);
    fs::write(made.path.join("new.py"), "N = 2\n").unwrap();
    assert!(matches!(wip::publish(&ws, 60_000), Published::Later { .. }), "inside the interval: later");
    let base_commit = made.base.clone();
    let moved = base.join("moved-away");
    fs::rename(&made.path, &moved).unwrap();
    let c = CloneKind.content(&ws).expect("read through the ref");
    assert_eq!(c.read_text("a.py").unwrap().as_deref(), Some("def f(x, y):\n    return x + y\n"));
    assert_eq!(c.read_text("new.py").unwrap().as_deref(), Some("N = 1\n"), "the last published state, not the disk");
    assert_eq!(c.head().as_deref(), Some(base_commit.as_str()));
    assert_eq!(c.branch().as_deref(), Some("b1"));
    assert_eq!(c.changed_since(&base_commit), vec!["a.py".to_string(), "new.py".to_string()]);
    assert_eq!(c.status().as_deref(), Some(" M a.py\n?? new.py"));
    assert_eq!(c.grep("x \\+ y", false, &[]), Some(vec!["a.py".to_string()]));
    assert!(CloneKind.exists(&ws), "it exists while its ref is on the remote");
    fs::rename(&moved, &made.path).unwrap();

    // Land: the remote's main moves by push, and the coordinator's follows.
    g(&made.path, &["add", "-A"]);
    g(&made.path, &["commit", "-q", "-m", "work"]);
    assert!(matches!(wip::publish(&ws, 0), Published::Pushed { .. }));
    let _ = CloneKind.content(&ws); // the coordinator takes it in (and mirrors the branch)
    let work = g(&main, &["rev-parse", "refs/heads/b1"]);
    assert_eq!(work, g(&made.path, &["rev-parse", "HEAD"]));
    let target = CloneKind.target(&main, "main");
    let tip = target.tip().unwrap();
    assert_eq!(target.swap(&tip, &work), Swap::Done);
    assert_eq!(g(&main, &["rev-parse", "main"]), work, "the main checkout follows");
    assert_eq!(fs::read_to_string(main.join("a.py")).unwrap(), "def f(x, y):\n    return x + y\n", "with its files");
    // A stale tip: another tip won, with that tip.
    match target.swap(&tip, &work) {
        Swap::Elsewhere { tip } => assert_eq!(tip.as_deref(), Some(work.as_str())),
        other => panic!("{other:?}"),
    }
    // A commit made in the main checkout with plain git is pushed when the target is read.
    fs::write(main.join("b.py"), "B = 1\n").unwrap();
    g(&main, &["add", "-A"]);
    g(&main, &["commit", "-q", "-m", "plain git on main"]);
    let local = g(&main, &["rev-parse", "main"]);
    assert_eq!(target.tip().as_deref(), Some(local.as_str()));
    assert!(g(&main, &["ls-remote", &made.remote, "refs/heads/main"]).starts_with(&local));

    // Sync: the clone fetches main, then merges it in place.
    match CloneKind.sync(&ws, &local, "main", mascc_stig_core::clock::wall_ms() + 60_000, &|| None) {
        SyncOutcome::Merged { head, .. } => assert_eq!(head, local, "a fast-forward"),
        other => panic!("{other:?}"),
    }
    assert_eq!(fs::read_to_string(made.path.join("b.py")).unwrap(), "B = 1\n");

    // A push the remote refuses: an error that names the remote; nothing moved.
    let hook = Path::new(&made.remote).join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\necho closed >&2\nexit 1\n").unwrap();
    fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let next = g(&main, &["commit-tree", &format!("{local}^{{tree}}"), "-p", &local, "-m", "next"]);
    match target.swap(&local, &next) {
        Swap::Failed { error, at } => {
            assert!(error.contains("closed"), "{error}");
            assert_eq!(at.as_deref(), Some(made.remote.as_str()));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(g(&main, &["rev-parse", "main"]), local);
    fs::remove_file(&hook).unwrap();

    // Remove: the ref goes from the remote, the directory too; then it no longer exists.
    let r = create::remove(&coord, &data_dir, &ws, true, Some(&base_commit)).unwrap();
    assert!(r.files && !made.path.exists());
    assert_eq!(r.branch_kept.as_deref(), Some("b1"), "it has commits of its own");
    assert!(!CloneKind.exists(&ws));
    assert!(clone::index(&data_dir).clones.is_empty());
}
