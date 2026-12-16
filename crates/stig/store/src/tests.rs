//! Unit tests of the store: the store itself, finding ids and revisions.

use crate::sqlite::MIGRATIONS;
use crate::*;
use mascc_stig_core::workspace::{derive_id, Workspace, GIT_WORKTREE};
use rusqlite::Connection;
use serde_json::Value;
use std::path::PathBuf;

/// A private temporary directory, removed on drop (unique per test, also between parallel tests).
pub(crate) struct Temp(pub tempfile::TempDir);
impl Temp {
    pub fn new() -> Temp {
        Temp(tempfile::Builder::new().prefix("mascc-store-").tempdir().unwrap())
    }
    pub fn file(&self) -> PathBuf {
        self.0.path().join("state.db")
    }
}

/// A store at schema version `v`, made with the old migrations, as an older build left it.
fn old_store(file: &std::path::Path, v: usize) -> Connection {
    let c = Connection::open(file).unwrap();
    // Migration 14 calls the functions the opening process defines (see sqlite.rs `define_migration_functions`).
    let flags = rusqlite::functions::FunctionFlags::SQLITE_UTF8 | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC;
    c.create_scalar_function("mascc_workspace_id", 3, flags, |ctx| Ok(mascc_stig_core::workspace::derive_id(&ctx.get::<String>(0)?, &ctx.get::<String>(1)?, &ctx.get::<String>(2)?))).unwrap();
    let repository = crate::repository_of(file);
    c.create_scalar_function("mascc_repository", 0, flags, move |_| Ok(repository.clone())).unwrap();
    // Migration 17's: the store's host.
    c.create_scalar_function("mascc_machine", 0, flags, |_| Ok(mascc_stig_core::this_machine().to_string())).unwrap();
    for sql in &MIGRATIONS[..v] {
        c.execute_batch(sql).unwrap();
    }
    c.execute_batch(&format!("PRAGMA user_version = {v}")).unwrap();
    c
}

fn open(file: &std::path::Path) -> SqliteStore {
    SqliteStore::open(file, StoreOptions::default()).unwrap()
}

#[test]
fn v1_store_migrates_without_losing_data() {
    let t = Temp::new();
    let c = old_store(&t.file(), 1);
    c.execute_batch("INSERT INTO call (call_key, tool_name, status) VALUES ('k1', 'Read', 'ok'); INSERT INTO txn (worktree_root, branch, status) VALUES ('/w', 'a', 'open');").unwrap();
    drop(c);
    let s = open(&t.file());
    assert_eq!(s.user_version().unwrap(), SCHEMA_VERSION);
    let (tool, prompt): (String, Option<String>) = s.conn().query_row("SELECT tool_name, prompt_id FROM call WHERE call_key = 'k1'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((tool.as_str(), prompt), ("Read", None));
    assert_eq!(s.one::<String>("SELECT policy FROM txn", []).unwrap().unwrap(), "branch");
    s.conn().execute("INSERT INTO txn_event (txn_id, kind, ts) VALUES (1, 'refresh', 0)", []).unwrap();
    let mode: String = s.conn().query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
    assert_eq!(mode, "wal");
    drop(s);
    open(&t.file()); // reopening is a no-op
}

#[test]
fn every_version_migrates() {
    for v in 1..SCHEMA_VERSION as usize {
        let t = Temp::new();
        drop(old_store(&t.file(), v));
        let s = open(&t.file());
        assert_eq!(s.user_version().unwrap(), SCHEMA_VERSION, "from v{v}");
    }
}

#[test]
fn newer_store_is_refused() {
    let t = Temp::new();
    let c = old_store(&t.file(), 13);
    c.execute_batch("PRAGMA user_version = 21").unwrap();
    drop(c);
    let e = SqliteStore::open(&t.file(), StoreOptions::default()).err().expect("refused");
    assert!(matches!(e, StoreError::Newer { version: 21, .. }));
    assert!(e.to_string().contains("schema version 21, newer than this build's 20"), "{e}");
}

#[test]
fn v10_store_rewrites_old_finding_kinds() {
    let t = Temp::new();
    let c = old_store(&t.file(), 10);
    let finding = |kind: &str, extra: &str| format!(r#"{{"kind":"{kind}","severity":"high","txnId":1,"path":"a.py","message":"m"{extra}}}"#);
    let rows: Vec<(&str, Option<String>)> = vec![
        ("resting", Some(finding("resting", ""))),
        ("breaks_callers", Some(finding("breaks_callers", r#","callers":[{"path":"b.py","line":3,"text":"f(1)"}]"#))),
        ("breaks_callers", Some(r#"{"precision":"symbol","reason":"callers","callers":[]}"#.into())),
        ("write_skew", Some(finding("write_skew", ""))),
        ("breach_cross_worktree", Some(finding("breach_cross_worktree", ""))),
        ("breach_shared_worktree", Some(r#"{"worktree":"/w","shared":true}"#.into())),
        ("stale_read", Some(finding("stale_read", ""))),
        ("ww", Some("not json".into())),
        ("dirty_read", None),
    ];
    for (i, (kind, d)) in rows.iter().enumerate() {
        let bc = *kind == "breaks_callers";
        c.execute(
            "INSERT INTO notification (recipient_session, kind, severity, message, detail_json, dedupe_key, coalesce_key, created_at) VALUES ('s', ?, 'high', 'm', ?, ?, ?, 1)",
            rusqlite::params![kind, d, if bc { format!("check:breaks_callers:1:a.py:x:s{i}") } else { format!("k{i}") }, if bc { Some("live:breaks_callers:s:2:a.py") } else { None }],
        )
        .unwrap();
    }
    drop(c);
    let s = open(&t.file());
    let mut st = s.conn().prepare("SELECT kind, detail_json FROM notification ORDER BY id").unwrap();
    let got: Vec<(String, Option<String>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect();
    let kinds: Vec<&str> = got.iter().map(|g| g.0.as_str()).collect();
    assert_eq!(kinds, ["read_version_mismatch", "write_skew", "write_skew", "write_skew", "isolation_violation", "isolation_violation", "stale_read", "ww", "dirty_read"]);
    let d = |i: usize| -> Value { serde_json::from_str(got[i].1.as_deref().unwrap()).unwrap() };
    assert_eq!(d(0)["kind"], "read_version_mismatch");
    assert_eq!((d(1)["kind"].clone(), d(1)["direction"].clone()), (Value::from("write_skew"), Value::from("outgoing")));
    assert_eq!(d(1)["callers"][0]["path"], "b.py");
    assert_eq!((d(2).get("kind").cloned(), d(2)["direction"].clone()), (None, Value::from("outgoing")));
    assert_eq!(d(3)["direction"], "incoming");
    assert_eq!(d(4)["violation"], "cross_workspace");
    assert_eq!((d(5).get("kind").cloned(), d(5)["violation"].clone()), (None, Value::from("shared_workspace")));
    assert_eq!(got[7].1.as_deref(), Some("not json"));
    assert_eq!(got[8].1, None);
    let keys: Vec<(String, String)> = s
        .conn()
        .prepare("SELECT dedupe_key, coalesce_key FROM notification WHERE kind = 'write_skew' AND coalesce_key IS NOT NULL ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    for (d, c) in keys {
        assert_eq!(d.split(':').nth(1), Some("write_skew_outgoing"));
        assert_eq!(c.split(':').nth(1), Some("write_skew_outgoing"));
    }
}

#[test]
fn v11_migration_numbers_old_rows_in_time_order() {
    let t = Temp::new();
    let c = old_store(&t.file(), 11);
    c.execute_batch(
        "INSERT INTO txn (id, worktree_root, branch, status, began_at) VALUES (1, '/w', 'a', 'open', 500);
         INSERT INTO call (id, call_key, txn_id, status, ts_pre, ts_post) VALUES (1, 'k1', 1, 'ok', 3000, 3005);
         INSERT INTO call (id, call_key, txn_id, status, ts_pre, ts_post) VALUES (2, 'k2', 1, 'ok', 1000, 1000);
         INSERT INTO access (id, call_id, mode) VALUES (1, 1, 'read'), (2, 2, 'write');
         INSERT INTO notification (id, recipient_session, kind, severity, message, dedupe_key, created_at, delivered_at) VALUES (1, 's', 'ww', 'high', 'm', 'd1', 2000, 3005);
         INSERT INTO txn_event (txn_id, kind, ts) VALUES (1, 'begin', 500);",
    )
    .unwrap();
    drop(c);
    let s = open(&t.file());
    let q = |sql: &str| -> Vec<Option<i64>> {
        s.conn().query_row(sql, [], |r| (0..r.as_ref().column_count()).map(|i| r.get(i)).collect::<Result<Vec<_>, _>>()).unwrap()
    };
    assert_eq!(q("SELECT began_rev, lease_expires_at FROM txn WHERE id = 1"), vec![Some(1), None]);
    assert_eq!(q("SELECT rev FROM txn_event WHERE txn_id = 1"), vec![Some(1)]);
    assert_eq!(q("SELECT c.rev_pre, c.rev_post, a.rev FROM call c JOIN access a ON a.call_id = c.id WHERE c.id = 2"), vec![Some(2), Some(2), Some(2)]);
    assert_eq!(q("SELECT created_rev, delivered_rev FROM notification WHERE id = 1"), vec![Some(3), Some(5)]);
    assert_eq!(q("SELECT c.rev_pre, c.rev_post, a.rev FROM call c JOIN access a ON a.call_id = c.id WHERE c.id = 1"), vec![Some(4), Some(5), Some(5)]);
    assert_eq!(s.current_revision().unwrap(), 5);
    s.with_tx(|s| s.upsert_session("s2", &[("started_at", 10.into()), ("last_seen_at", 10.into())])).unwrap();
    assert_eq!(q("SELECT started_rev FROM session WHERE id = 's2'"), vec![Some(6)]);
}

/// A workspace of kind git-worktree at `locator` on `machine`, as a store test names it.
fn ws(machine: &str, locator: &str) -> Workspace {
    Workspace { id: derive_id(GIT_WORKTREE, machine, locator), repository: "r".into(), kind: GIT_WORKTREE.into(), machine: machine.into(), locator: locator.into() }
}

#[test]
fn v13_store_gets_its_workspaces() {
    let t = Temp::new();
    let c = old_store(&t.file(), 13);
    c.execute_batch(
        "INSERT INTO txn (worktree_root, branch, status) VALUES ('/w', 'a', 'open');
         INSERT INTO txn (worktree_root, branch, status, machine) VALUES ('/w', 'a', 'open', 'm2');
         INSERT INTO workspace (worktree_root, branch, origin, session_id, created_at) VALUES ('/w', 'a', 'mascc', 's', 5);
         INSERT INTO session (id, worktree_root) VALUES ('s', '/w');
         INSERT INTO session (id) VALUES ('nowhere');
         INSERT INTO call (call_key, session_id, worktree_root, status) VALUES ('k', 's', '/w', 'ok');
         INSERT INTO access (call_id, mode, worktree_root) VALUES (1, 'read', '/other');
         INSERT INTO notification (recipient_session, kind, severity, message, detail_json, dedupe_key, created_at)
           VALUES ('s', 'isolation_violation', 'high', 'm', '{\"violation\":\"cross_worktree\"}', 'd', 1);",
    )
    .unwrap();
    drop(c);
    let s = open(&t.file());
    assert_eq!(s.user_version().unwrap(), SCHEMA_VERSION);
    let (here, there) = (ws("local", "/w"), ws("m2", "/w"));
    assert_eq!(s.open_txn_in(&here.id).unwrap().map(|t| (t.id, t.workspace.locator)), Some((1, "/w".into())));
    assert_eq!(s.open_txn_in(&there.id).unwrap().map(|t| (t.id, t.workspace.machine)), Some((2, "m2".into())));
    let w = s.get_workspace(&here.id).unwrap().expect("the workspace record");
    assert_eq!((w.workspace.kind.as_str(), w.created_at, w.branch.as_deref(), w.owner.as_deref()), (GIT_WORKTREE, Some(5), Some("a"), Some("s")));
    assert_eq!(w.workspace.repository, t.0.path().file_name().unwrap().to_string_lossy(), "the repository: the state directory's name");
    assert_eq!(s.one::<i64>("SELECT created_rev FROM workspace WHERE id = ?", [&here.id]).unwrap(), Some(1), "its revision kept");
    assert!(s.get_workspace(&there.id).unwrap().is_none() && s.find_workspace(&there.id).unwrap().is_some_and(|w| w.origin == "seen"), "seen only");
    assert_eq!(s.get_session("s").unwrap().and_then(|x| x.workspace_id), Some(here.id.clone()));
    assert_eq!(s.get_session("nowhere").unwrap().and_then(|x| x.workspace_id), None);
    assert_eq!(s.get_call(1).unwrap().and_then(|c| c.workspace_id), Some(here.id.clone()));
    assert_eq!(s.get_access(1).unwrap().and_then(|a| a.workspace_id), Some(ws("local", "/other").id));
    assert_eq!(s.all_workspaces().unwrap().len(), 3, "/w on two machines, and /other");
    let d: String = s.one("SELECT detail_json FROM notification", []).unwrap().unwrap();
    assert_eq!(d, r#"{"violation":"cross_workspace"}"#);
    for gone in ["worktree_root", "machine"] {
        assert!(s.conn().prepare(&format!("SELECT {gone} FROM txn")).is_err(), "txn.{gone} is gone");
    }
    // the triggers of the rebuilt table still number revisions
    s.with_tx(|s| s.mark_workspace_removed(&here.id, 9)).unwrap();
    assert!(s.one::<i64>("SELECT removed_rev FROM workspace WHERE id = ?", [&here.id]).unwrap().is_some());
}

#[test]
fn same_path_on_two_machines_is_two_workspaces() {
    let t = Temp::new();
    let s = open(&t.file());
    let (m1, m2) = (ws("m1", "/w"), ws("m2", "/w"));
    assert_ne!(m1.id, m2.id);
    let a = s.with_tx(|s| s.open_txn_for(&m1, Some("b"), None, 1, None)).unwrap();
    let b = s.with_tx(|s| s.open_txn_for(&m2, Some("b"), None, 2, None)).unwrap();
    assert_ne!(a, b, "two transactions");
    assert_eq!(s.with_tx(|s| s.open_txn_for(&m1, Some("b"), None, 3, None)).unwrap(), a, "each finds its own again");
    assert_eq!(s.open_txn_on(&m2.id, Some("b")).unwrap().map(|t| t.id), Some(b));
    assert_eq!(s.open_txn_in(&m1.id).unwrap().map(|t| t.workspace), Some(m1.clone()));
    assert_eq!(land::open_txn_id(&s, &m2.id, Some("b")).unwrap(), Some(b));
    assert_eq!(s.list_txns(Some("open"), Some(&m1.id)).unwrap().iter().map(|t| t.id).collect::<Vec<_>>(), vec![a]);
    assert_eq!(s.list_txns(Some("open"), None).unwrap().len(), 2);
    assert_eq!(s.open_txn_in(&ws("m3", "/w").id).unwrap(), None);
    // workspace records: one per machine
    let row = |w: &Workspace, branch: &str| WorkspaceRow {
        workspace: w.clone(),
        owner: None,
        branch: Some(branch.into()),
        base_commit: None,
        target: None,
        origin: "mascc".into(),
        name: None,
        task_key: None,
        created_at: Some(1),
        removed_at: None,
    };
    assert!(s.get_workspace(&m1.id).unwrap().is_none(), "seen, not made by mascc");
    s.with_tx(|s| s.record_workspace(&row(&m1, "x"))).unwrap();
    s.with_tx(|s| s.record_workspace(&row(&m2, "y"))).unwrap();
    assert_eq!(s.get_workspace(&m1.id).unwrap().and_then(|w| w.branch).as_deref(), Some("x"));
    assert_eq!(s.get_workspace(&m2.id).unwrap().and_then(|w| w.branch).as_deref(), Some("y"));
    s.with_tx(|s| s.mark_workspace_removed(&m1.id, 5)).unwrap();
    assert!(s.get_workspace(&m1.id).unwrap().is_none());
    assert!(s.get_workspace(&m2.id).unwrap().is_some(), "the other machine's record stays");
    assert_eq!(s.list_workspaces(false).unwrap().len(), 1);
    // sessions in a workspace: only that machine's
    s.with_tx(|s| s.upsert_session("p1", &[("workspace_id", m1.id.clone().into()), ("last_seen_at", 100.into())])).unwrap();
    s.with_tx(|s| s.upsert_session("p2", &[("workspace_id", m2.id.clone().into()), ("last_seen_at", 100.into())])).unwrap();
    let peers = shared::working_sessions(&s, &m1.id, "me", 100, Default::default()).unwrap();
    assert_eq!(peers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["p1"]);
}

#[test]
fn one_transaction_one_revision() {
    let t = Temp::new();
    let s = open(&t.file());
    let r0 = s.current_revision().unwrap();
    let txn = s
        .with_tx(|s| {
            let id = s.open_txn_for(&ws("local", "/w"), Some("a"), None, 100, None)?;
            s.insert_lifecycle(Some("s"), "SessionStart", 100, None)?;
            Ok(id)
        })
        .unwrap();
    let began: i64 = s.one("SELECT began_rev FROM txn WHERE id = ?", [txn]).unwrap().unwrap();
    assert_eq!(began, r0 + 1);
    assert_eq!(s.one::<i64>("SELECT rev FROM txn_event WHERE txn_id = ?", [txn]).unwrap(), Some(began));
    assert_eq!(s.one::<i64>("SELECT rev FROM lifecycle WHERE event = 'SessionStart'", []).unwrap(), Some(began));
    s.insert_lifecycle(Some("s"), "Stop", 50, None).unwrap();
    s.insert_lifecycle(Some("s"), "Stop", 40, None).unwrap();
    let revs: Vec<i64> = s.conn().prepare("SELECT rev FROM lifecycle WHERE event = 'Stop' ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(revs, vec![began + 1, began + 2]);
    let failed: StoreResult<()> = s.with_tx(|s| {
        s.insert_lifecycle(Some("s"), "X", 1, None)?;
        Err(StoreError::Other("no".into()))
    });
    assert!(failed.is_err());
    assert_eq!(s.current_revision().unwrap(), began + 2);
    assert_eq!(s.one::<i64>("SELECT COUNT(*) FROM lifecycle WHERE event = 'X'", []).unwrap(), Some(0));
}

#[test]
fn leases_renew_expire_and_reactivate() {
    let t = Temp::new();
    let s = open(&t.file());
    let id = s.with_tx(|s| s.open_txn_for(&ws("local", "/w"), Some("a"), None, 0, Some("task-1"))).unwrap();
    assert_eq!(s.with_tx(|s| s.renew_lease(id, 1000, 10_000)).unwrap(), Some("renewed"));
    // not due again within a tenth of the TTL
    assert_eq!(s.with_tx(|s| s.renew_lease(id, 1500, 10_000)).unwrap(), None);
    let t0 = s.get_txn(id).unwrap().unwrap();
    assert_eq!(lease::lease_of(&s, &t0).unwrap().state, "active");
    s.conn().execute("INSERT INTO reservation (task_key, txn_id, paths_json, rejections, created_at) VALUES ('task-1', ?, '[]', 2, 0)", [id]).unwrap();
    assert_eq!(lease::expire_leases(&s, 5000).unwrap(), Vec::<i64>::new(), "not yet");
    assert_eq!(lease::expire_leases(&s, 20_000).unwrap(), vec![id]);
    assert_eq!(lease::expire_leases(&s, 20_000).unwrap(), Vec::<i64>::new(), "once");
    let t1 = s.get_txn(id).unwrap().unwrap();
    assert_eq!(t1.status, "open");
    assert_eq!(lease::lease_of(&s, &t1).unwrap().state, "expired");
    assert_eq!(s.one::<String>("SELECT release_reason FROM reservation", []).unwrap().as_deref(), Some("lease_expired"));
    assert_eq!(s.with_tx(|s| s.renew_lease(id, 30_000, 10_000)).unwrap(), Some("reactivated"));
    assert_eq!(lease::lease_of(&s, &s.get_txn(id).unwrap().unwrap()).unwrap().state, "active");
    // a prepared transaction does not expire
    s.with_tx(|s| s.insert_txn_event(id, "prepare", 30_000, Some(&serde_json::json!({"target": "main"})))).unwrap();
    assert_eq!(lease::expire_leases(&s, 100_000).unwrap(), Vec::<i64>::new());
}

#[test]
fn busy_store_gives_up_within_the_wait() {
    let t = Temp::new();
    let s = open(&t.file());
    let holder = Connection::open(t.file()).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let short = SqliteStore::open(&t.file(), StoreOptions { busy_ms: Some(200), deadline: None }).unwrap();
    let t0 = std::time::Instant::now();
    let e = short.with_tx(|s| s.insert_lifecycle(None, "X", 1, None)).expect_err("busy");
    assert!(matches!(e, StoreError::Busy { .. }), "{e}");
    // The time actually waited: the 200 ms, and the sleep that ends the wait.
    assert!(e.to_string().starts_with("the mascc store is busy: other mascc processes held its write lock for more than 0."), "{e}");
    assert!(matches!(e, StoreError::Busy { waited_ms, .. } if waited_ms >= 150), "{e}");
    assert!(t0.elapsed().as_millis() < 5000);
    holder.execute_batch("ROLLBACK").unwrap();
    s.with_tx(|s| s.insert_lifecycle(None, "X", 1, None)).unwrap();
}

#[test]
fn an_injected_busy_store_refuses_this_threads_write_transactions_only() {
    let t = Temp::new();
    let s = open(&t.file());
    crate::inject_busy(true);
    let e = s.with_tx(|s| s.insert_lifecycle(None, "X", 1, None)).expect_err("busy");
    assert!(matches!(e, StoreError::Busy { out_of_time: true, .. }), "{e}");
    let path = t.file();
    std::thread::spawn(move || open(&path).with_tx(|s| s.insert_lifecycle(None, "Y", 1, None)).unwrap()).join().unwrap();
    crate::inject_busy(false);
    s.with_tx(|s| s.insert_lifecycle(None, "X", 1, None)).unwrap();
    assert_eq!(s.one::<i64>("SELECT COUNT(*) FROM lifecycle", []).unwrap(), Some(2), "Y, then X: nothing of the refused one");
}

#[test]
fn busy_store_reports_the_time_waited_or_a_passed_deadline() {
    // As src/store.ts: the time actually waited, not the wait left before the deadline ("more than 0.0 s").
    let t = Temp::new();
    let _s = open(&t.file());
    let holder = Connection::open(t.file()).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let now = mascc_stig_core::clock::wall_ms();
    let late = SqliteStore::open(&t.file(), StoreOptions { busy_ms: None, deadline: Some(now - 1) }).unwrap();
    let e = late.with_tx(|s| s.insert_lifecycle(None, "X", 1, None)).expect_err("busy");
    assert!(matches!(e, StoreError::Busy { out_of_time: true, .. }), "{e}");
    assert!(
        e.to_string().starts_with("the mascc store is busy: other mascc processes held its write lock and this hook's time to wait for it had run out, so nothing was recorded"),
        "{e}"
    );
    let soon = SqliteStore::open(&t.file(), StoreOptions { busy_ms: None, deadline: Some(mascc_stig_core::clock::wall_ms() + 300) }).unwrap();
    let e = soon.with_tx(|s| s.insert_lifecycle(None, "X", 1, None)).expect_err("busy");
    match e {
        StoreError::Busy { waited_ms, out_of_time: false, .. } => assert!(waited_ms >= 200, "{waited_ms}"),
        e => panic!("{e}"),
    }
    holder.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn metrics_basics() {
    assert_eq!(metrics::lower_median(&[]), None);
    assert_eq!(metrics::lower_median(&[5]), Some(5));
    assert_eq!(metrics::lower_median(&[4, 1, 3, 2]), Some(2));
    assert_eq!(metrics::csv_field(&serde_json::json!("a,\"b\"")), "\"a,\"\"b\"\"\"");
    assert_eq!(metrics::csv_field(&serde_json::json!(["x", "y"])), "x | y");
    assert_eq!(metrics::csv_field(&Value::Null), "");
}

#[test]
fn v16_a_session_has_a_harness() {
    let t = Temp::new();
    drop(old_store(&t.file(), 15));
    let s = open(&t.file());
    assert_eq!(s.user_version().unwrap(), SCHEMA_VERSION);
    s.upsert_session("s1", &[("agent_kind", rusqlite::types::Value::Text("generic".into())), ("harness", rusqlite::types::Value::Text("Cursor".into()))]).unwrap();
    s.upsert_session("s2", &[]).unwrap();
    assert_eq!(s.get_session("s1").unwrap().and_then(|r| r.harness).as_deref(), Some("Cursor"));
    assert_eq!(s.get_session("s2").unwrap().and_then(|r| r.harness), None);
}

#[test]
fn v15_a_workspace_has_a_user_and_the_highest_forwarded_event() {
    let t = Temp::new();
    drop(old_store(&t.file(), 14));
    let s = open(&t.file());
    assert_eq!(s.user_version().unwrap(), SCHEMA_VERSION);
    let w = mascc_stig_core::Workspace { id: "ws-0123456789abcdef".into(), repository: "r".into(), kind: "clone".into(), machine: "m2".into(), locator: "/c".into() };
    s.see_workspace(&w).unwrap();
    assert_eq!(s.workspace_user(&w.id).unwrap(), None, "the coordinator's own user");
    assert_eq!(s.forward_seq(&w.id).unwrap(), 0);
    s.set_workspace_user(&w.id, "bob").unwrap();
    s.set_forward_seq(&w.id, 4).unwrap();
    s.set_forward_seq(&w.id, 3).unwrap();
    assert_eq!(s.workspace_user(&w.id).unwrap().as_deref(), Some("bob"));
    assert_eq!(s.forward_seq(&w.id).unwrap(), 4, "it never goes back");
    assert_eq!(s.forward_seq("ws-ffffffffffffffff").unwrap(), 0);
}

#[test]
fn a_held_transaction_does_not_expire_until_it_resumes_or_its_until_passes() {
    let t = Temp::new();
    let s = open(&t.file());
    let id = s.with_tx(|s| s.open_txn_for(&ws("local", "/w"), Some("a"), None, 0, Some("task-1"))).unwrap();
    s.with_tx(|s| s.renew_lease(id, 1000, 10_000)).unwrap();
    s.with_tx(|s| lease::hold(s, id, 2000, 10_000, Some("waiting on Alice"), None)).unwrap();
    let h = lease::held(&s, id, 50_000).unwrap().expect("held");
    assert_eq!((h.since, h.reason.as_deref(), h.until, h.words()), (2000, Some("waiting on Alice"), None, "is paused: waiting on Alice".to_string()));
    assert_eq!(lease::expire_leases(&s, 1_000_000).unwrap(), Vec::<i64>::new(), "held: no expiry");
    assert!(s.with_tx(|s| lease::resume(s, id, 1_000_000, 10_000, &serde_json::json!({"explicit": true}))).unwrap());
    assert!(!s.with_tx(|s| lease::resume(s, id, 1_000_001, 10_000, &serde_json::json!({"explicit": true}))).unwrap(), "not held any more");
    assert_eq!(lease::held(&s, id, 1_000_001).unwrap(), None);
    assert_eq!(lease::expire_leases(&s, 1_005_000).unwrap(), Vec::<i64>::new(), "the resume renewed it");
    assert_eq!(lease::expire_leases(&s, 1_010_001).unwrap(), vec![id]);
    // A hold with an end: held before it, not after (the lease it renewed ran out long before).
    s.with_tx(|s| lease::hold(s, id, 2_000_000, 10_000, None, Some(3_000_000))).unwrap();
    assert_eq!(lease::held(&s, id, 2_999_999).unwrap().map(|h| h.words()), Some("is paused".to_string()));
    assert_eq!(lease::expire_leases(&s, 2_999_999).unwrap(), Vec::<i64>::new());
    assert_eq!(lease::held(&s, id, 3_000_000).unwrap(), None);
    assert_eq!(lease::expire_leases(&s, 3_000_000).unwrap(), vec![id]);
}

#[test]
fn v17_works_have_a_global_id_and_the_store_a_host() {
    let t = Temp::new();
    let c = old_store(&t.file(), 16);
    c.execute_batch("INSERT INTO workspace (id, repository, kind, machine, locator, origin) VALUES ('ws-1', 'r', 'git-worktree', 'local', '/w', 'seen');
                     INSERT INTO txn (workspace_id, branch, status, began_at) VALUES ('ws-1', 'a', 'open', 1);").unwrap();
    drop(c);
    let s = open(&t.file());
    let host = log::store_host(&s).unwrap();
    assert_eq!(host, mascc_stig_core::this_machine());
    let old = s.get_txn(1).unwrap().unwrap();
    assert_eq!((old.host.as_deref(), old.host_id), (Some(host.as_str()), Some(1)), "an older row is this host's, with its own id");
    assert_eq!(old.global_id(), format!("{host}:1"));
    let id = s.with_tx(|s| s.open_txn_for(&ws("local", "/v"), Some("b"), None, 5, None)).unwrap();
    assert_eq!(log::global_id(&s, id).unwrap(), Some(format!("{host}:{id}")));
    assert_eq!(log::txn_of_global(&s, &format!("{host}:{id}")).unwrap(), Some(id));
    assert_eq!(log::txn_of_global(&s, &id.to_string()).unwrap(), Some(id));
    assert_eq!(log::txn_of_global(&s, "other:1").unwrap(), None);
}

#[test]
fn every_event_of_an_own_work_is_logged_with_a_clock_that_never_goes_back() {
    let t = Temp::new();
    let s = open(&t.file());
    let host = log::store_host(&s).unwrap();
    let id = s.with_tx(|s| s.open_txn_for(&ws("local", "/w"), Some("a"), Some("c0"), 1_000, Some("task-1"))).unwrap();
    s.with_tx(|s| s.set_txn_status(id, "aborted", 500, Some(&serde_json::json!({ "reason": "r" })))).unwrap();
    let es = log::entries(&s, &host, 0, 100).unwrap();
    assert_eq!(es.iter().map(|e| (e.seq, e.body["event"].as_str().unwrap())).collect::<Vec<_>>(), vec![(1, "begin"), (2, "abort")]);
    assert!(es[1].hlc > es[0].hlc, "the clock never goes back, also when the wall time does");
    assert_eq!(es[0].hlc >> log::HLC_SHIFT, 1_000);
    assert_eq!(es[1].body["work"]["status"], "aborted");
    assert_eq!(es[0].work.as_deref(), Some(format!("{host}:{id}").as_str()));
    assert_eq!(es[0].body["work"]["workspace"]["locator"], "/w");
    // A clock seen from another host moves this one past it.
    let far = 9_000_000 << log::HLC_SHIFT;
    assert!(s.with_tx(|s| log::tick(s, 2_000, Some(far))).unwrap() > far);
}

#[test]
fn another_hosts_work_changes_only_through_its_log() {
    let (ta, tb) = (Temp::new(), Temp::new());
    let a = open(&ta.file());
    let b = open(&tb.file());
    // b is another host: its meta says so.
    b.set_meta("host", Some("hb")).unwrap();
    let ha = log::store_host(&a).unwrap();
    let id = a.with_tx(|s| s.open_txn_for(&ws(&ha, "/w"), Some("a"), Some("c0"), 1_000, None)).unwrap();
    a.with_tx(|s| s.insert_txn_event(id, "prepare", 1_100, Some(&serde_json::json!({ "target": "main" })))).unwrap();
    a.with_tx(|s| s.set_txn_status(id, "committed", 1_200, None)).unwrap();
    let es = log::entries(&a, &ha, 0, 100).unwrap();
    let mut on_b = None;
    for e in &es {
        on_b = Some(b.with_tx(|s| {
            let n = log::import_txn(s, e)?;
            log::record_applied(s, e)?;
            Ok(n)
        }).unwrap());
    }
    let tb_id = on_b.unwrap();
    let t = b.get_txn(tb_id).unwrap().unwrap();
    assert_eq!((t.status.as_str(), t.global_id()), ("committed", format!("{ha}:{id}")));
    assert_eq!(b.txn_events(tb_id, &[]).unwrap().iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), vec!["begin", "prepare", "commit"]);
    assert_eq!(log::last_seq(&b, &ha).unwrap(), 3);
    assert_eq!(log::entries(&b, "hb", 0, 10).unwrap(), vec![], "b logs nothing of a's work");
    // b's own code does not change a's work: no event, no status.
    b.with_tx(|s| s.insert_txn_event(tb_id, "expire", 2_000, None)).unwrap();
    b.with_tx(|s| s.set_txn_status(tb_id, "aborted", 2_000, None)).unwrap();
    assert_eq!(b.txn_events(tb_id, &[]).unwrap().len(), 3);
    assert_eq!(b.get_txn(tb_id).unwrap().unwrap().status, "committed");
    // An entry applied again is refused.
    assert!(b.with_tx(|s| log::record_applied(s, &es[0])).is_err());
}

#[test]
fn a_work_s_content_policy_is_only_ever_tightened() {
    let t = Temp::new();
    let s = open(&t.file());
    s.conn().execute_batch("INSERT INTO workspace (id, repository, kind, machine, locator, origin) VALUES ('ws-1', 'r', 'attached', 'local', '/w', 'attached'); INSERT INTO txn (workspace_id, branch, status, began_at) VALUES ('ws-1', 'a', 'open', 1);").unwrap();
    let id: i64 = s.one("SELECT id FROM txn", []).unwrap().unwrap();
    assert_eq!(crate::log::work_content(&s, id).unwrap(), "full");
    assert!(!crate::log::tighten_content(&s, id, "full").unwrap());
    assert!(crate::log::tighten_content(&s, id, "metadata").unwrap());
    assert!(!crate::log::tighten_content(&s, id, "full").unwrap());
    assert_eq!(crate::log::work_content(&s, id).unwrap(), "metadata");
    // A workspace's: recorded for its later works, never removed by `full`.
    crate::log::tighten_workspace_content(&s, "ws-1", "metadata").unwrap();
    crate::log::tighten_workspace_content(&s, "ws-1", "full").unwrap();
    assert_eq!(crate::log::workspace_content(&s, "ws-1").unwrap(), "metadata");
    assert_eq!(crate::log::workspace_content(&s, "ws-2").unwrap(), "full");
    // The work's snapshot in its log entries says it.
    assert_eq!(crate::log::work_snapshot(&s, id).unwrap().unwrap()["content"], "metadata");
}

/// Apply `es` (entries of other hosts) to `s`, each once and in its host's order, as the sync does.
fn import_all(s: &SqliteStore, es: &[log::Entry]) -> Vec<log::Imported> {
    es.iter()
        .filter(|e| e.seq > log::last_seq(s, &e.host).unwrap())
        .map(|e| {
            s.with_tx(|s| {
                let i = log::import(s, e)?;
                log::record_applied(s, e)?;
                Ok(i)
            })
            .unwrap()
        })
        .collect()
}

/// A store of host `h`.
fn host_store(t: &Temp, h: &str) -> SqliteStore {
    let s = open(&t.file());
    s.set_meta("host", Some(h)).unwrap();
    s
}

/// This store's attach of the task continues its work `id` (as `workspace attach` does): taken over, then the `attach`
/// event with `handoff`.
fn take(s: &SqliteStore, id: i64, at: i64) {
    s.with_tx(|s| {
        let from = log::take_over(s, id)?;
        s.insert_txn_event(id, "attach", at, Some(&serde_json::json!({ "handoff": { "from": from } })))
    })
    .unwrap();
}

#[test]
fn a_task_s_work_continued_on_another_host_keeps_its_id_and_its_earlier_host_stops_recording_it() {
    let (ta, tb) = (Temp::new(), Temp::new());
    let (a, b) = (host_store(&ta, "ha"), host_store(&tb, "hb"));
    let w = ws("ha", "/w");
    let id = a.with_tx(|s| s.open_txn_for(&w, None, Some("c0"), 1_000, Some("K"))).unwrap();
    import_all(&b, &log::entries(&a, "ha", 0, 100).unwrap());
    let on_b = log::txn_of_global(&b, &format!("ha:{id}")).unwrap().unwrap();
    assert!(!log::is_own_txn(&b, on_b).unwrap());
    // hb continues it: its own now, logged by hb under ha's id.
    take(&b, on_b, 2_000);
    assert!(log::is_own_txn(&b, on_b).unwrap());
    let eb = log::entries(&b, "hb", 0, 100).unwrap();
    assert_eq!((eb.len(), eb[0].work.as_deref(), eb[0].body["work"]["currentHost"].as_str()), (1, Some(format!("ha:{id}").as_str()), Some("hb")));
    assert_eq!(log::current_of(&b, on_b).unwrap(), Some(("hb".to_string(), eb[0].hlc)), "stamped with its entry's clock");
    // ha, before it learns of it, records one more event of the work (its own still, to it), later by its clock.
    log::tick(&a, 9_000, None).unwrap();
    a.with_tx(|s| s.insert_txn_event(id, "prepare", 9_000, None)).unwrap();
    // hb skips that entry: ha no longer continues the work.
    let i = import_all(&b, &log::entries(&a, "ha", 0, 100).unwrap());
    assert!(i.last().unwrap().stale, "{i:?}");
    assert!(b.txn_events(on_b, &["prepare"]).unwrap().is_empty());
    // ha applies hb's takeover: no longer its own; it logs nothing of it from now on.
    let i = import_all(&a, &eb);
    assert_eq!((i[0].stale, i[0].moved_from.as_deref()), (false, Some("ha")));
    assert!(!log::is_own_txn(&a, id).unwrap());
    let before = log::last_seq(&a, "ha").unwrap();
    a.with_tx(|s| s.insert_txn_event(id, "expire", 10_000, None)).unwrap();
    assert_eq!(log::last_seq(&a, "ha").unwrap(), before, "ha logs nothing of hb's work");
    assert_eq!(a.get_txn(id).unwrap().unwrap().global_id(), format!("ha:{id}"));
    // hb releases it: continued by no host, on both; then ha takes it back.
    b.with_tx(|s| log::release(s, on_b, 11_000, None)).unwrap();
    import_all(&a, &log::entries(&b, "hb", 0, 100).unwrap());
    assert_eq!(log::current_of(&a, id).unwrap().map(|c| c.0), Some(String::new()));
    take(&a, id, 12_000);
    assert_eq!(log::current_of(&a, id).unwrap().map(|c| c.0), Some("ha".to_string()));
    import_all(&b, &log::entries(&a, "ha", 0, 100).unwrap());
    assert_eq!(log::current_of(&b, on_b).unwrap().map(|c| c.0), Some("ha".to_string()));
}

#[test]
fn two_hosts_taking_over_one_work_end_the_same_on_every_host() {
    let t: Vec<Temp> = (0..5).map(|_| Temp::new()).collect();
    let (a, b, c, d, e) = (host_store(&t[0], "ha"), host_store(&t[1], "hb"), host_store(&t[2], "hc"), host_store(&t[3], "hd"), host_store(&t[4], "he"));
    let id = a.with_tx(|s| s.open_txn_for(&ws("ha", "/w"), None, Some("c0"), 1_000, Some("K"))).unwrap();
    let ea = log::entries(&a, "ha", 0, 100).unwrap();
    for s in [&b, &c, &d, &e] {
        import_all(s, &ea);
    }
    let gid = format!("ha:{id}");
    let (on_b, on_c) = (log::txn_of_global(&b, &gid).unwrap().unwrap(), log::txn_of_global(&c, &gid).unwrap().unwrap());
    // hb and hc both continue it, neither knowing of the other; hc's clock is later.
    take(&b, on_b, 2_000);
    log::tick(&c, 5_000, None).unwrap();
    take(&c, on_c, 5_000);
    let (eb, ec) = (log::entries(&b, "hb", 0, 100).unwrap(), log::entries(&c, "hc", 0, 100).unwrap());
    assert!(ec[0].hlc > eb[0].hlc);
    // Whatever order a host applies them in, hc continues it.
    import_all(&d, &eb);
    import_all(&d, &ec);
    import_all(&e, &ec);
    let late = import_all(&e, &eb);
    assert!(late[0].stale, "hb's takeover came before hc's: {late:?}");
    for s in [&d, &e] {
        let w = log::txn_of_global(s, &gid).unwrap().unwrap();
        assert_eq!(log::current_of(s, w).unwrap().map(|c| c.0), Some("hc".to_string()));
    }
    // hb learns it lost: no longer its own.
    let i = import_all(&b, &ec);
    assert_eq!(i[0].moved_from.as_deref(), Some("hb"));
    assert!(!log::is_own_txn(&b, on_b).unwrap());
    assert!(log::is_own_txn(&c, on_c).unwrap());
    import_all(&c, &eb);
    assert!(log::is_own_txn(&c, on_c).unwrap(), "hc keeps it");
}

#[test]
fn works_of_one_task_key_on_two_hosts_are_never_warned_against_each_other() {
    let (ta, tb) = (Temp::new(), Temp::new());
    let (a, s) = (host_store(&ta, "ha"), host_store(&tb, "hb"));
    let on_a = a.with_tx(|s| s.open_txn_for(&ws("ha", "/a"), None, None, 1, Some("K"))).unwrap();
    import_all(&s, &log::entries(&a, "ha", 0, 100).unwrap());
    let one = log::txn_of_global(&s, &format!("ha:{on_a}")).unwrap().unwrap();
    let two = s.with_tx(|s| s.open_txn_for(&ws("hb", "/b"), None, None, 1, Some("K"))).unwrap();
    let retry = s.with_tx(|s| s.open_txn_for(&ws("hb", "/r"), None, None, 1, Some("K"))).unwrap();
    let other = s.with_tx(|s| s.open_txn_for(&ws("hb", "/c"), None, None, 1, Some("L"))).unwrap();
    let n = |r: i64, src: i64, key: &str| NewNotification {
        recipient_session: "s".into(),
        recipient_txn: Some(r),
        source_txn: Some(src),
        kind: "ww".into(),
        severity: "high".into(),
        message: "m".into(),
        dedupe_key: key.into(),
        created_at: 1,
        ..Default::default()
    };
    assert!(!s.enqueue_notification(&n(one, two, "k1")).unwrap(), "one task's works on two hosts");
    assert!(!s.enqueue_notification(&n(two, one, "k1b")).unwrap(), "either way");
    assert!(s.enqueue_notification(&n(two, retry, "k4")).unwrap(), "a retry on one host is still told of its task's earlier work");
    assert!(s.enqueue_notification(&n(one, other, "k2")).unwrap(), "another task's work");
    assert!(s.enqueue_notification(&n(one, one, "k3")).unwrap(), "a work's own sessions (a shared checkout) still are");
}

#[test]
fn packing_preserves_sequences_revisions_and_payloads_and_rejects_damage() {
    let dir = Temp::new();
    let db = open(&dir.file());
    let host = log::store_host(&db).unwrap();
    let body = serde_json::json!({"text": "repeated 🌍".repeat(500)});
    for i in 1..=135 {
        log::append(&db, "hook", None, i, &body).unwrap();
    }
    let revision = log::clock(&db).unwrap();
    let (count, saved) = log::compact(&db, &host).unwrap();
    assert_eq!(count, 135);
    assert!(saved > 500_000);
    assert_eq!(log::compact(&db, &host).unwrap(), (0, 0));
    drop(db);
    let db = open(&dir.file());
    assert_eq!(log::clock(&db).unwrap(), revision);
    assert_eq!(log::entries(&db, &host, 127, 20).unwrap().len(), 8);
    assert!(log::entries(&db, &host, 0, 135).unwrap().iter().all(|e| e.body == body));
    assert_eq!(log::append(&db, "hook", None, 136, &body).unwrap().seq, 136);
    db.conn().execute("UPDATE event_log SET body_zlib=substr(body_zlib,1,12) WHERE seq=1", []).unwrap();
    assert!(log::entries(&db, &host, 0, 1).is_err());
}

/// An attached workspace of `machine` at `locator`.
fn attached_ws(machine: &str, locator: &str) -> Workspace {
    let k = mascc_stig_core::workspace::ATTACHED;
    Workspace { id: derive_id(k, machine, locator), repository: "r".into(), kind: k.into(), machine: machine.into(), locator: locator.into() }
}

#[test]
fn two_hosts_works_of_one_task_begun_before_either_knew_end_as_the_earlier_on_every_host() {
    use crate::join;
    let (ta, tb) = (Temp::new(), Temp::new());
    let (a, b) = (host_store(&ta, "ha"), host_store(&tb, "hb"));
    log::tick(&a, 1_000, None).unwrap();
    let on_a = a.with_tx(|s| s.open_txn_for(&attached_ws("ha", "/a"), None, Some("c0"), 1_000, Some("K"))).unwrap();
    log::tick(&b, 2_000, None).unwrap();
    let on_b = b.with_tx(|s| s.open_txn_for(&attached_ws("hb", "/b"), None, Some("c0"), 2_000, Some("K"))).unwrap();
    let (ga, gb) = (format!("ha:{on_a}"), format!("hb:{on_b}"));

    // hb applies ha's log: ha's work began first, but whether it had ended by hb's begin is not known yet (ha's log
    // here stops before it): undecided.
    import_all(&b, &log::entries(&a, "ha", 0, 100).unwrap());
    assert_eq!(b.with_tx(|s| join::join_concurrent(s, 5_000)).unwrap(), vec![], "undecided");
    // ha's log reached a later clock (its next batch): hb's work joins ha's.
    b.with_tx(|s| join::saw_clock(s, "ha", 3_000 << log::HLC_SHIFT)).unwrap();
    let j = b.with_tx(|s| join::join_concurrent(s, 5_000)).unwrap();
    assert_eq!(j.iter().map(|j| (j.gid.as_str(), j.into.as_str(), j.mine)).collect::<Vec<_>>(), vec![(gb.as_str(), ga.as_str(), true)]);
    assert_eq!(b.with_tx(|s| join::join_concurrent(s, 5_001)).unwrap(), vec![], "once");
    assert_eq!(log::last_seq(&b, "hb").unwrap(), 1, "the join is logged by no host");

    // ha applies hb's log, its later event too (hb's, before it learnt of the join): the same answer, never reopened.
    let eb = log::entries(&b, "hb", 0, 100).unwrap();
    import_all(&a, &eb[..1]);
    let j = a.with_tx(|s| join::join_concurrent(s, 6_000)).unwrap();
    assert_eq!(j.iter().map(|j| (j.gid.as_str(), j.into.as_str(), j.mine)).collect::<Vec<_>>(), vec![(gb.as_str(), ga.as_str(), false)]);
    let mut late = eb[0].clone();
    late.seq = 2;
    late.hlc += 1;
    late.body["event"] = serde_json::json!("prepare");
    import_all(&a, &[late]);
    for (s, gid_b) in [(&a, &gb), (&b, &gb)] {
        let x = log::txn_of_global(s, gid_b).unwrap().unwrap();
        let y = log::txn_of_global(s, &ga).unwrap().unwrap();
        assert_eq!((s.get_txn(x).unwrap().unwrap().status.as_str(), s.get_txn(y).unwrap().unwrap().status.as_str()), ("aborted", "open"));
        assert_eq!(join::joined_into(s, x).unwrap().as_deref(), Some(ga.as_str()));
    }
    assert_eq!(a.txn_events(log::txn_of_global(&a, &gb).unwrap().unwrap(), &["prepare"]).unwrap().len(), 1, "its events are kept");
    // Its host keeps its work in progress while the task's work is open.
    let wsb = attached_ws("hb", "/b").id;
    assert!(join::keeps_wip(&b, &wsb).unwrap());
    b.conn().execute("UPDATE txn SET status = 'committed' WHERE id = (SELECT id FROM txn WHERE host = 'ha')", []).unwrap();
    assert!(!join::keeps_wip(&b, &wsb).unwrap());
}

#[test]
fn a_task_s_work_that_ended_before_another_host_began_its_own_is_not_joined() {
    use crate::join;
    let (ta, tb) = (Temp::new(), Temp::new());
    let (a, b) = (host_store(&ta, "ha"), host_store(&tb, "hb"));
    log::tick(&a, 1_000, None).unwrap();
    let on_a = a.with_tx(|s| s.open_txn_for(&attached_ws("ha", "/a"), None, Some("c0"), 1_000, Some("K"))).unwrap();
    a.with_tx(|s| s.set_txn_status(on_a, "committed", 1_500, None)).unwrap();
    log::tick(&b, 2_000, None).unwrap();
    b.with_tx(|s| s.open_txn_for(&attached_ws("hb", "/b"), None, Some("c0"), 2_000, Some("K"))).unwrap();
    import_all(&b, &log::entries(&a, "ha", 0, 100).unwrap());
    import_all(&a, &log::entries(&b, "hb", 0, 100).unwrap());
    for s in [&a, &b] {
        assert_eq!(s.with_tx(|s| join::join_concurrent(s, 5_000)).unwrap(), vec![], "a new attempt after the landing");
    }
}
