//! The leaf analyses on temporary repositories: the lifecycle inferred from git, checkpoint
//! attribution, contention's wait-for rules, prepared state and the refresh mode.

mod common;

use common::*;
use mascc_stig_check::{checkpoints, contention, lifecycle, prepared, refresh, Db, RepoContext};
use mascc_stig_core::default_policy;
use mascc_stig_store::{SqliteStore, Store, StoreOptions};
use std::path::Path;

/// The git-failure test changes GIT_CONFIG_GLOBAL for the whole process: every test holds this lock.
static GIT_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    GIT_ENV.lock().unwrap_or_else(|e| e.into_inner())
}

fn ctx_of(dir: &Path, r: &TestRepo) -> RepoContext {
    let mut c = RepoContext::resolve(dir).unwrap();
    c.db_path = r.base().join("state.db");
    c
}

fn store(r: &TestRepo) -> Db {
    SqliteStore::open(&r.base().join("state.db"), StoreOptions::default()).unwrap()
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

/// The workspace (of the local kind) whose root is `wt`.
fn ws(wt: &Path) -> mascc_stig_core::Workspace {
    mascc_stig_git::kinds::local().at("r", mascc_stig_core::this_machine(), wt.to_str().unwrap())
}

fn open_txn(db: &Db, wt: &Path, branch: &str) -> i64 {
    let head = git(wt, &["rev-parse", "HEAD"]);
    db.open_txn_for(&ws(wt), Some(branch), Some(&head), now() - 2000, None).unwrap()
}

fn status_of(db: &Db, id: i64) -> String {
    db.get_txn(id).unwrap().unwrap().status
}

/// Run `f` with every git process failing (exit 128: "bad config line"). Only one test in this binary sets it.
fn with_git_failing<T>(base: &Path, f: impl FnOnce() -> T) -> T {
    let cfg = base.join("badcfg");
    std::fs::write(&cfg, "[bad\n").unwrap();
    let before = std::env::var_os("GIT_CONFIG_GLOBAL");
    std::env::set_var("GIT_CONFIG_GLOBAL", &cfg);
    let out = f();
    match before {
        Some(b) => std::env::set_var("GIT_CONFIG_GLOBAL", b),
        None => std::env::remove_var("GIT_CONFIG_GLOBAL"),
    }
    out
}

/// The two lifecycle tests share the process-wide GIT_CONFIG_GLOBAL, so they run in one test, one after the other.
#[test]
fn a_git_failure_is_not_a_deleted_branch_or_a_removed_workspace() {
    let _g = lock();
    // A git failure is not a deleted branch: the work stays open; a branch really deleted aborts it.
    {
        let r = default_repo();
        let db = store(&r);
        let a = r.wt("a").to_path_buf();
        write(&a, "README.md", "# demo!\n");
        let id = open_txn(&db, &a, "a");
        let ctx = ctx_of(&a, &r);
        assert_eq!(status_of(&db, id), "open");
        let changes = with_git_failing(r.base(), || lifecycle::sync_lifecycle(&db, &ctx, "main", now()).unwrap());
        assert!(changes.is_empty());
        assert_eq!(status_of(&db, id), "open", "not aborted");
        assert!(lifecycle::sync_lifecycle(&db, &ctx, "main", now()).unwrap().is_empty());
        git(&a, &["checkout", "-q", "--detach"]);
        git(&r.main, &["branch", "-q", "-D", "a"]);
        let gone = lifecycle::sync_lifecycle(&db, &ctx, "main", now()).unwrap();
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].change, "aborted");
        assert_eq!(gone[0].detail["reason"], "branch deleted");
        assert_eq!(gone[0].to_json()["detail"]["branch"], "a");
    }
    // A git failure while the workspace is gone: the work is not judged until git answers.
    {
        let r = default_repo();
        let db = store(&r);
        let a = r.wt("a").to_path_buf();
        let id = open_txn(&db, &a, "a");
        write(&a, "README.md", "# demo!\n");
        commit_all(&a, "a");
        git(&r.main, &["merge", "-q", "--ff-only", "a"]);
        git(&r.main, &["worktree", "remove", "--force", a.to_str().unwrap()]);
        let ctx = ctx_of(&r.main, &r);
        assert!(with_git_failing(r.base(), || lifecycle::sync_lifecycle(&db, &ctx, "main", now()).unwrap()).is_empty());
        assert_eq!(status_of(&db, id), "open", "not aborted as \"workspace removed\"");
        let later = lifecycle::sync_lifecycle(&db, &ctx, "main", now()).unwrap();
        assert_eq!(later.iter().map(|c| c.change).collect::<Vec<_>>(), vec!["committed"], "integrated, once git answers");
        assert_eq!(later[0].detail["workspace"], "removed");
    }
}

#[test]
fn lifecycle_commits_refreshes_and_snapshots() {
    let _g = lock();
    let r = default_repo();
    let db = store(&r);
    let a = r.wt("a").to_path_buf();
    let b = r.wt("b").to_path_buf();
    let ta = open_txn(&db, &a, "a");
    let tb = open_txn(&db, &b, "b");
    let base = git(&r.main, &["rev-parse", "main"]);
    // b's work lands on main; a merges main: a refresh.
    write(&b, "README.md", "# b\n");
    commit_all(&b, "b");
    git(&r.main, &["merge", "-q", "--ff-only", "b"]);
    let ctx = ctx_of(&r.main, &r);
    let snap = lifecycle::snapshot_of(&ctx, &db.get_txn(ta).unwrap().unwrap(), "main");
    assert_eq!(snap.base.as_deref(), Some(base.as_str()));
    assert_eq!(snap.concurrent_commits.len(), 1);
    let changes = lifecycle::sync_lifecycle(&db, &ctx, "main", now()).unwrap();
    assert_eq!(changes.iter().map(|c| (c.txn_id, c.change)).collect::<Vec<_>>(), vec![(tb, "committed")]);
    git(&a, &["merge", "-q", "main"]);
    let changes = lifecycle::sync_lifecycle(&db, &ctx, "main", now()).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!((changes[0].txn_id, changes[0].change), (ta, "refreshed"));
    assert_eq!(changes[0].detail["from"], base.as_str());
    assert_eq!(lifecycle::refresh_count(&db, ta).unwrap(), 1);
    assert_eq!(lifecycle::mascc_refresh_count(&db, ta).unwrap(), 0);
    // Nothing more to say the second time.
    assert!(lifecycle::sync_lifecycle(&db, &ctx, "main", now()).unwrap().is_empty());
    let own = lifecycle::own_commits(&r.main, "b", Some(now() - 60_000), &git(&r.main, &["rev-parse", "b"]));
    assert_eq!(own.len(), 1);
}

fn insert_call(db: &Db, txn: i64, key: &str, head: Option<&str>) -> i64 {
    db.conn()
        .execute("INSERT INTO call (call_key, txn_id, tool_name, status, head_commit) VALUES (?, ?, 'Edit', 'ok', ?)", mascc_stig_store::rusqlite::params![key, txn, head])
        .unwrap();
    db.conn().last_insert_rowid()
}

#[test]
fn checkpoints_attribute_calls_to_the_commit_after_their_head() {
    let _g = lock();
    let r = default_repo();
    let db = store(&r);
    let a = r.wt("a").to_path_buf();
    let base = git(&a, &["rev-parse", "HEAD"]);
    let id = open_txn(&db, &a, "a");
    let k0 = insert_call(&db, id, "k0", Some(&base));
    write(&a, "x.txt", "1\n");
    let c1 = commit_all(&a, "one");
    let k1 = insert_call(&db, id, "k1", Some(&c1));
    write(&a, "y.txt", "2\n");
    let c2 = commit_all(&a, "two");
    let k2 = insert_call(&db, id, "k2", Some(&c2));
    let k3 = insert_call(&db, id, "k3", None);
    let txn = db.get_txn(id).unwrap().unwrap();
    let at = checkpoints::attribute(&db, &txn, a.to_str().unwrap(), &base, &c2).unwrap();
    assert_eq!(at.checkpoints.iter().map(|c| (c.subject.as_str(), c.files.clone())).collect::<Vec<_>>(), vec![
        ("one", vec!["x.txt".to_string()]),
        ("two", vec!["y.txt".to_string()]),
    ]);
    assert_eq!(at.by_call, vec![(k0, 0), (k1, 1), (k2, 2), (k3, 0)]);
    assert_eq!(at.unplaced, vec![k3]);
    let sum = checkpoints::attribution_summary(&db, &txn, &at).unwrap();
    assert_eq!(sum.iter().map(|s| (s.index, s.calls)).collect::<Vec<_>>(), vec![(0, 2), (1, 1), (2, 1)]);
    assert_eq!(sum[2].to_json()["subject"], "(uncommitted)");
    assert_eq!(sum[2].commit, None);

    // An amend: calls at the amended-away commit belong to its replacement.
    git(&a, &["commit", "-q", "--amend", "-m", "two, amended"]);
    let c2b = git(&a, &["rev-parse", "HEAD"]);
    let at = checkpoints::attribute(&db, &txn, a.to_str().unwrap(), &base, &c2b).unwrap();
    assert_eq!(at.of_call(k2), Some(1), "folded into the amended commit");
    assert_eq!(at.remapped, vec![k2]);
}

#[test]
fn contention_waits_reservations_and_deadlocks() {
    let _g = lock();
    let r = default_repo();
    let db = store(&r);
    let policy = default_policy();
    let a = r.wt("a").to_path_buf();
    let id = open_txn(&db, &a, "a");
    let w = contention::dirty_read_wait(&db, &policy, id, now()).unwrap().unwrap();
    assert_eq!((w.wait_for, w.label.as_str()), (Some(id), format!("txn #{id}").as_str()));
    db.set_txn_status(id, "aborted", now(), Some(&serde_json::json!({ "reason": "x" }))).unwrap();
    let w = contention::dirty_read_wait(&db, &policy, id, now()).unwrap().unwrap();
    assert_eq!(w.wait_for, None);
    assert_eq!(w.label, format!("the redo of aborted txn #{id} (a)"));
    let id2 = open_txn(&db, &a, "a");
    let w = contention::dirty_read_wait(&db, &policy, id, now()).unwrap().unwrap();
    assert_eq!(w.label, format!("txn #{id2} (a, redoing aborted txn #{id})"));
    // After the grace (and with no continuation): nothing to wait for.
    assert!(contention::dirty_read_wait(&db, &policy, id, now() + policy.landing.contention.reservation_grace_ms + 10_000).unwrap().is_some());

    let t2 = db.get_txn(id2).unwrap().unwrap();
    contention::grant_reservation(&db, &t2, &["b.py".into(), "a.py".into()], 2, now()).unwrap();
    contention::grant_reservation(&db, &t2, &["a.py".into(), "c.py".into()], 3, now()).unwrap();
    let res = contention::active_reservations(&db, &policy, now()).unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].paths, vec!["a.py", "b.py", "c.py"]);
    assert_eq!(res[0].rejections, 3);
    assert_eq!(res[0].holder.as_ref().map(|t| t.id), Some(id2));
    db.set_txn_status(id2, "committed", now(), None).unwrap();
    assert!(contention::active_reservations(&db, &policy, now()).unwrap().is_empty(), "released: transaction closed");

    // The wait-for graph.
    let id3 = open_txn(&db, r.wt("b"), "b");
    db.conn()
        .execute(
            "INSERT INTO commit_rec (txn_id, target, result, started_at, cause, waits_for_json) VALUES (?, 'main', 'deferred', ?, 'deferred', ?)",
            mascc_stig_store::rusqlite::params![id3, now(), format!("[{id}]")],
        )
        .unwrap();
    assert!(contention::would_deadlock(&db, id, &[id3]).unwrap());
    assert!(!contention::would_deadlock(&db, id3 + 100, &[id]).unwrap());
    assert!(contention::deferral_streak_start(&db, id3).unwrap().is_some());
    assert_eq!(contention::rejection_count(&db, &db.get_txn(id3).unwrap().unwrap()).unwrap(), 0);
}

#[test]
fn prepared_and_refresh_mode() {
    let _g = lock();
    let r = default_repo();
    let db = store(&r);
    let a = r.wt("a").to_path_buf();
    let id = open_txn(&db, &a, "a");
    assert_eq!(prepared::prepared_state(&db, id).unwrap(), None);
    prepared::record_prepared(&db, id, "main", Some("abc"), None, 5).unwrap();
    let s = prepared::prepared_state(&db, id).unwrap().unwrap();
    assert_eq!((s.ts, s.target.as_str(), s.base.as_deref(), s.head.as_deref()), (5, "main", Some("abc"), None));
    assert_eq!(s.to_json().to_string(), r#"{"ts":5,"target":"main","base":"abc","head":null}"#);
    prepared::record_unprepared(&db, id, 6, "write after prepare", Some(Some(3))).unwrap();
    assert_eq!(prepared::prepared_state(&db, id).unwrap(), None);

    let policy = default_policy();
    assert_eq!(refresh::refresh_mode(&policy), refresh::RefreshMode::Auto);
    assert_eq!(refresh::refresh_blocked(&db, refresh::RefreshMode::Off, &ws(&a), Some("main"), None, now()).unwrap().as_deref(), Some("automation.sync is off"));
    assert_eq!(refresh::refresh_blocked(&db, refresh::RefreshMode::Auto, &ws(&r.main), Some("main"), None, now()).unwrap().as_deref(), Some("the main checkout"));
    assert_eq!(refresh::refresh_blocked(&db, refresh::RefreshMode::Auto, &ws(&a), Some("a"), None, now()).unwrap().as_deref(), Some("the workspace is on a"));
    assert_eq!(refresh::refresh_blocked(&db, refresh::RefreshMode::Auto, &ws(&a), Some("main"), None, now()).unwrap(), None);
}

#[test]
fn phantom_predicates_evaluate_at_commits_and_in_workspaces() {
    let _g = lock();
    use mascc_stig_check::phantoms::{evaluate, Predicate, Where};
    let r = default_repo();
    let base = git(&r.main, &["rev-parse", "HEAD"]);
    let a = r.wt("a").to_path_buf();
    write(&a, "src/new.py", "def foo_new():\n    pass\n");
    let cwd = r.main.to_str().unwrap();
    let glob = Predicate { tool: "Glob".into(), pattern: "**/*.py".into(), path: Some(".".into()), ..Default::default() };
    let mut at_base: Vec<String> = evaluate(cwd, &glob, Where::Commit(&base)).unwrap().into_iter().collect();
    at_base.sort();
    assert_eq!(at_base, vec!["src/app.py"]);
    let mut in_wt: Vec<String> = evaluate(cwd, &glob, Where::Workspace(&ws(&a))).unwrap().into_iter().collect();
    in_wt.sort();
    assert_eq!(in_wt, vec!["src/app.py", "src/new.py"], "untracked files count in a workspace");
    let grep = Predicate { tool: "Grep".into(), pattern: "def foo".into(), path: Some("src".into()), r#type: Some("py".into()), ..Default::default() };
    assert_eq!(evaluate(cwd, &grep, Where::Commit(&base)).unwrap().len(), 1);
    assert_eq!(evaluate(cwd, &grep, Where::Workspace(&ws(&a))).unwrap().len(), 2);
    let none = Predicate { pattern: "no_such_thing_here".into(), ..grep.clone() };
    assert!(evaluate(cwd, &none, Where::Commit(&base)).unwrap().is_empty(), "no match: an empty set");
    let bad = Predicate { pattern: "(".into(), ..grep.clone() };
    assert!(evaluate(cwd, &bad, Where::Commit(&base)).is_none(), "a bad regex: unevaluable");
    let multi = Predicate { multiline: Some(true), ..grep };
    assert!(evaluate(cwd, &multi, Where::Commit(&base)).is_none());
}

/// The watcher's look at open work: a work with no writes yet (its MAX(access id) is NULL) is looked at like the
/// others, and does not stop the pass for them.
#[test]
fn the_watcher_looks_at_a_work_with_no_writes() {
    let _g = lock();
    let r = default_repo();
    let db = store(&r);
    let (a, b) = (r.wt("a").to_path_buf(), r.wt("b").to_path_buf());
    let wrote = open_txn(&db, &a, "a");
    let quiet = open_txn(&db, &b, "b");
    let call = mascc_stig_core::CallPre { call_key: "k1".into(), txn_id: Some(wrote), workspace_id: Some(ws(&a).id), ts_pre: now(), ..Default::default() };
    let call = db.insert_call_pre(&call).unwrap();
    db.insert_access(call, &mascc_stig_core::AccessRecord::new(mascc_stig_core::AccessMode::Write)).unwrap();
    let ctx = ctx_of(&r.main, &r);
    let mut w = mascc_stig_check::state::Watcher::default();
    assert_eq!(w.tick(&db, &ctx).unwrap(), 0, "a first look records nothing");
    write(&a, "README.md", "# a\n");
    commit_all(&a, "a");
    write(&b, "README.md", "# b\n");
    commit_all(&b, "b");
    assert_eq!(w.tick(&db, &ctx).unwrap(), 2, "both works' states, the one with no writes too");
    for id in [wrote, quiet] {
        assert!(mascc_stig_check::state::last_recorded(&db, id).unwrap().is_some(), "work {id}: a state recorded");
    }
}
