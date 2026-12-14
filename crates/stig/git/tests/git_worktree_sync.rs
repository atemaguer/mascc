//! The git-worktree kind's sync (`bring_in`): failures midway restore the worktree exactly,
//! the racily-clean index, the time budget, and the same tip again.

use mascc_stig_core::workspace::{SkipReason, SyncOutcome};
use mascc_stig_git::git_worktree::sync::{bring_in, FailPoint};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const H0: &str = "# helper h0\n\n\ndef h0(x):\n    return x + 7\n";
const H0_SCALE: &str = "# helper h0\n\n\ndef h0(x, scale):\n    return (x + 7) * scale\n";
const M10: &str = "# module m10\nfrom pkg import h0\n\n\ndef f10_0(x):\n    return h0.h0(x) + 3\n\n\ndef f10_1(x):\n    return x + 4\n";

fn git(cwd: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim_end_matches('\n').to_string()
}

struct Repo {
    _dir: tempfile::TempDir,
    main: PathBuf,
    wt: PathBuf,
}

/// A repository with `files` on main, and a worktree `wt-a` on branch `a`.
fn make_repo(files: &[(&str, &str)]) -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let main = base.join("main");
    std::fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    for (p, t) in files {
        let f = main.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, t).unwrap();
    }
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "init"]);
    let wt = base.join("wt-a");
    git(&main, &["worktree", "add", "-q", "-b", "a", wt.to_str().unwrap()]);
    Repo { _dir: dir, main, wt }
}

fn snapshot(wt: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            if e.file_name() == ".git" {
                continue;
            }
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.insert(p.strip_prefix(root).unwrap().to_string_lossy().into_owned(), std::fs::read_to_string(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(wt, wt, &mut out);
    out
}

fn state(wt: &Path) -> (String, BTreeMap<String, String>, String, String) {
    (git(wt, &["rev-parse", "HEAD"]), snapshot(wt), git(wt, &["status", "--porcelain=v1", "--untracked-files=all"]), git(wt, &["diff", "--cached"]))
}

/// A worktree with every kind of local state, behind main by a change to a file it also changed (uncommitted).
fn setup() -> (Repo, String) {
    let r = make_repo(&[("pkg/__init__.py", ""), ("pkg/h0.py", H0), ("pkg/m10.py", M10), ("README.md", "# demo\n")]);
    std::fs::write(r.wt.join("pkg/m10.py"), M10.replace("return x + 4", "return x + 5")).unwrap();
    std::fs::write(r.wt.join("notes.txt"), "untracked\n").unwrap();
    std::fs::write(r.wt.join("README.md"), "# demo\nstaged\n").unwrap();
    git(&r.wt, &["add", "README.md"]);
    std::fs::write(r.main.join("pkg/h0.py"), H0_SCALE).unwrap();
    std::fs::write(r.main.join("pkg/m10.py"), M10.replace("h0.h0(x) + 3", "h0.h0(x, 1) + 3")).unwrap();
    git(&r.main, &["commit", "-qam", "scale"]);
    let tip = git(&r.main, &["rev-parse", "HEAD"]);
    (r, tip)
}

fn later(ms: i64) -> i64 {
    mascc_stig_core::clock::wall_ms() + ms
}

#[test]
fn failures_midway_restore_the_worktree() {
    for fail in [FailPoint::Files, FailPoint::Ref, FailPoint::Index] {
        let (r, tip) = setup();
        let wt = r.wt.to_str().unwrap();
        let before = state(&r.wt);
        match bring_in(wt, &tip, "main", later(30_000), &|| None, Some(fail)) {
            SyncOutcome::Skipped { reason, detail, .. } => {
                assert_eq!(reason, SkipReason::Failed);
                assert!(detail.contains("the workspace was restored"), "{detail}");
            }
            ok => panic!("{fail:?}: {ok:?}"),
        }
        assert_eq!(state(&r.wt), before, "{fail:?}");
        let git_dir = git(&r.wt, &["rev-parse", "--absolute-git-dir"]);
        assert!(!Path::new(&git_dir).join("mascc-refresh.lock").exists());
        // And without the failure, the same merge succeeds.
        assert!(matches!(bring_in(wt, &tip, "main", later(30_000), &|| None, None), SyncOutcome::Merged { .. }));
        let m10 = std::fs::read_to_string(r.wt.join("pkg/m10.py")).unwrap();
        assert!(m10.contains("h0.h0(x, 1) + 3") && m10.contains("return x + 5"));
        assert_eq!(git(&r.wt, &["status", "--porcelain=v1", "--untracked-files=all"]), "M  README.md\n M pkg/m10.py\n?? notes.txt");
    }
}

#[test]
fn a_same_size_edit_in_the_same_second_is_never_taken_for_unchanged() {
    // The scratch index is a copy of the worktree's: without the index's own time on it, git's racy-clean check fails,
    // `git add -A` sees no change, and the sync overwrites the edit.
    for _ in 0..12 {
        let r = make_repo(&[("src/app.py", "RATE = 3\n")]);
        std::fs::write(r.main.join("src/app.py"), "RATE = 7\n").unwrap();
        git(&r.main, &["commit", "-qam", "main: rate 7"]);
        std::fs::write(r.wt.join("src/app.py"), "RATE = 4\n").unwrap();
        let tip = git(&r.main, &["rev-parse", "main"]);
        match bring_in(r.wt.to_str().unwrap(), &tip, "main", later(10_000), &|| None, None) {
            SyncOutcome::Skipped { reason, .. } => assert_eq!(reason, SkipReason::NotClean),
            ok => panic!("{ok:?}"),
        }
        assert_eq!(std::fs::read_to_string(r.wt.join("src/app.py")).unwrap(), "RATE = 4\n");
    }
}

#[test]
fn out_of_time_nothing_is_touched() {
    let (r, tip) = setup();
    let before = state(&r.wt);
    match bring_in(r.wt.to_str().unwrap(), &tip, "main", later(-1), &|| None, None) {
        SyncOutcome::Skipped { reason, .. } => assert_eq!(reason, SkipReason::Budget),
        ok => panic!("{ok:?}"),
    }
    assert_eq!(state(&r.wt), before);
}

#[test]
fn the_same_tip_again_is_no_change() {
    let (r, tip) = setup();
    let wt = r.wt.to_str().unwrap();
    assert!(matches!(bring_in(wt, &tip, "main", later(30_000), &|| None, None), SyncOutcome::Merged { .. }));
    let before = state(&r.wt);
    match bring_in(wt, &tip, "main", later(30_000), &|| None, None) {
        SyncOutcome::Skipped { reason, .. } => assert_eq!(reason, SkipReason::NoChange),
        ok => panic!("{ok:?}"),
    }
    assert_eq!(state(&r.wt), before);
}
