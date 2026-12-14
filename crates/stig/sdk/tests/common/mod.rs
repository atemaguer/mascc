//! Repositories for the SDK tests: a temporary repository with workspaces
//! wt-a on branch a, …, mascc not enabled (open() does it). The process's MASCC_HOME, HOME and git identity point into
//! one temporary directory for the whole test binary (set once, before any test runs git or the SDK); the background
//! runner is off. "What `mascc check` shows" is computed with the library calls `mascc check` makes, on a store of
//! its own: the tests never run the mascc binary.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use mascc_stig_check::check::{land_target, report, sync, TxnReport};
use mascc_stig_check::RepoContext;
use mascc_stig_store::{SqliteStore, Store, StoreOptions};

static HOME: OnceLock<tempfile::TempDir> = OnceLock::new();

/// Set the process environment once (the other test threads wait in `get_or_init` meanwhile).
pub fn setup() {
    HOME.get_or_init(|| {
        let d = tempfile::Builder::new().prefix("mascc-sdk-test-").tempdir().unwrap();
        let home = fs::canonicalize(d.path()).unwrap().join("home");
        fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);
        std::env::set_var("MASCC_HOME", home.join(".mascc"));
        std::env::set_var("MASCC_DAEMON", "off");
        for (k, v) in [("GIT_AUTHOR_NAME", "sdk-test"), ("GIT_AUTHOR_EMAIL", "sdk@example.com"), ("GIT_COMMITTER_NAME", "sdk-test"), ("GIT_COMMITTER_EMAIL", "sdk@example.com"), ("GIT_CONFIG_NOSYSTEM", "1")] {
            std::env::set_var(k, v);
        }
        for k in ["MASCC_NOW", "MASCC_AGENT"] {
            std::env::remove_var(k);
        }
        d
    });
}

pub fn git(cwd: impl AsRef<Path>, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(cwd.as_ref()).output().expect("run git");
    assert!(out.status.success(), "git {args:?} in {}: {}", cwd.as_ref().display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The git blob id of `text`.
pub fn blob_oid(text: &str) -> String {
    mascc_stig_core::home::blob_oid(text.as_bytes())
}

pub struct Repo {
    _dir: tempfile::TempDir,
    pub base: PathBuf,
    pub main: PathBuf,
    pub wt: BTreeMap<String, PathBuf>,
}

impl Repo {
    /// A repository with `files` committed on main, and a workspace per name (wt-<name> on branch <name>).
    pub fn new(files: &[(&str, &str)], workspaces: &[&str]) -> Repo {
        setup();
        let dir = tempfile::Builder::new().prefix("mascc-sdk-").tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let main = base.join("main");
        fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        let default = [("src/app.py", "def foo(a):\n    return a\n\n\ndef bar():\n    return foo(1)\n"), ("README.md", "# demo\n")];
        for (rel, content) in if files.is_empty() { &default[..] } else { files } {
            write(&main, rel, content);
        }
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-q", "-m", "init"]);
        let mut wt = BTreeMap::new();
        for name in workspaces {
            let d = base.join(format!("wt-{name}"));
            git(&main, &["worktree", "add", "-q", "-b", name, d.to_str().unwrap()]);
            wt.insert(name.to_string(), fs::canonicalize(&d).unwrap());
        }
        Repo { _dir: dir, base, main, wt }
    }

    pub fn wt(&self, name: &str) -> &Path {
        &self.wt[name]
    }

    pub fn ctx(&self) -> RepoContext {
        RepoContext::resolve(&self.main).unwrap()
    }

    /// The local policy file (`<state dir>/policy.json`).
    pub fn local_policy(&self, json: &str) {
        let ctx = self.ctx();
        fs::create_dir_all(&ctx.data_dir).unwrap();
        fs::write(ctx.data_dir.join("policy.json"), json).unwrap();
    }

    /// What `mascc check` (no target, no --live) reports for the open transactions of the workspace `cwd`.
    pub fn check(&self, cwd: &Path) -> Vec<TxnReport> {
        let ctx = self.ctx();
        let db = SqliteStore::open(&ctx.db_path, StoreOptions::default()).unwrap();
        let wt = cwd.to_str().unwrap();
        let branch = mascc_stig_git::target::branch_at(cwd);
        let id = mascc_stig_git::kinds::local_id(wt);
        let target = land_target(&db, &ctx, None, wt, Some(&id), branch.as_deref()).unwrap().expect("a target");
        sync(&db, &ctx, &target, mascc_stig_core::clock::now_ms()).unwrap();
        db.list_txns(Some("open"), Some(&id)).unwrap().iter().map(|t| report(&db, &ctx, t, &target, false).unwrap()).collect()
    }

    /// `mascc prepare --json` in the workspace `cwd`: (txnId, prepared).
    pub fn cli_prepare(&self, cwd: &Path) -> (i64, bool) {
        let ctx = self.ctx();
        let db = SqliteStore::open(&ctx.db_path, StoreOptions::default()).unwrap();
        let r = self.check(cwd).pop().expect("an open transaction");
        let o = mascc_stig_check::land::prepare_txn(&db, &ctx, &r, &r.target).unwrap();
        (o.txn_id, o.prepared)
    }
}

pub fn write(root: &Path, rel: &str, content: &str) {
    let f = root.join(rel);
    fs::create_dir_all(f.parent().unwrap()).unwrap();
    fs::write(f, content).unwrap();
}

pub fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap()
}

/// Make the workspace `id` one of kind `kind` in the repository's store (as if a harness had registered it so).
pub fn set_kind(r: &Repo, id: &str, kind: &str) {
    let db = SqliteStore::open(&r.ctx().db_path, StoreOptions::default()).unwrap();
    db.conn().execute("UPDATE workspace SET kind = ? WHERE id = ?", [kind, id]).unwrap();
}
