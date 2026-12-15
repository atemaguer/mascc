//! Conformance: the store. Where it lives ($MASCC_HOME/repos/<repo>-<key>/, one per repository,
//! shared by all its workspaces; `mascc store path` prints it), and what a tool call leaves in it (the prompt id; a
//! `begin` event when work opens).
//! Old stores (spec/gaps.md U9): stores of schema versions 1, 10, 11 and 19 (fixtures/store-v*.sql, an older build's store
//! as `sqlite3 .dump` prints it) migrated by the next command: data kept, the finding ids of before 2026-11-17
//! rewritten, revisions in time order.
//!
//! The store file is opened directly (rusqlite) where the harness's sql() and
//! seed() don't fit: a store at a path storePath() doesn't look for, and rows written outside the revision protocol.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use mascc_conformance::*;
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};

/// Calls in a store file, read-only (for a store the harness's store_path() doesn't look for).
fn calls(db_path: &Path) -> i64 {
    let db = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open the store");
    db.query_row("SELECT COUNT(*) AS n FROM call", [], |r| r.get(0)).expect("count calls")
}

fn realpath(p: impl AsRef<Path>) -> PathBuf {
    let p = p.as_ref();
    p.canonicalize().unwrap_or_else(|e| panic!("realpath {}: {e}", p.display()))
}

fn common_dir(sb: &Sandbox) -> PathBuf {
    realpath(sb.main.join(git(&sb.main, &["rev-parse", "--git-common-dir"])))
}

fn parent(p: &Path) -> PathBuf {
    p.parent().expect("a parent").to_path_buf()
}

fn basename(p: &Path) -> String {
    p.file_name().expect("a name").to_string_lossy().into_owned()
}

fn is_match(re: &str, text: &str) -> bool {
    Regex::new(re).expect("regex").is_match(text)
}

fn fixture_sql(v: u32) -> String {
    let f = fixture(&format!("store-v{v}.sql"));
    fs::read_to_string(&f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()))
}

fn user_version(sb: &Sandbox) -> Value {
    sb.sql("PRAGMA user_version", &[])[0]["user_version"].clone()
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("a clock").as_millis() as i64
}

/// A field of an object: None when it is missing (JS `undefined`).
fn field(v: &Value, k: &str) -> Option<Value> {
    v.get(k).cloned()
}

// TS: 'under MASCC_HOME, one per repository, the same for every workspace, with repo.json'
#[test]
fn under_mascc_home_one_per_repository_the_same_for_every_workspace_with_repo_json() {
    let sb = Sandbox::new();
    let other = Sandbox::new();
    let db = sb.store_path();
    let dir = parent(&db);
    assert_eq!(parent(&dir), sb.mascc_home.join("repos"));
    assert!(is_match(r"^main-[0-9a-f]{12}$", &basename(&dir)), "{}", dir.display());
    assert!(db.exists(), "setup created it");
    assert!(!common_dir(&sb).join("mascc").exists(), "nothing inside the repository");
    let info: Value = serde_json::from_str(&fs::read_to_string(dir.join("repo.json")).unwrap()).unwrap();
    assert_eq!(realpath(info["commonDir"].as_str().expect("commonDir")), common_dir(&sb));
    let status = sb.json(cmd::STATUS, sb.wt("a"));
    assert_eq!(realpath(status["data_dir"].as_str().expect("data_dir")), realpath(&dir));
    assert_eq!(realpath(status["db"]["path"].as_str().expect("db.path")), realpath(&db));

    ClaudeAgent::new(&sb, "s", sb.wt("a")).read("README.md");
    ClaudeAgent::new(&sb, "t", sb.wt("b")).read("README.md");
    assert_eq!(calls(&db), 2, "both workspaces write to the one store");

    // Another repository whose main workspace has the same name: a separate store.
    let other_dir = parent(&other.store_path());
    assert!(is_match(r"^main-[0-9a-f]{12}$", &basename(&other_dir)), "{}", other_dir.display());
    assert_ne!(basename(&other_dir), basename(&dir), "two clones of one project are separate");
}

// TS: '`mascc store path [--dir]` prints where the store is, creates nothing, and works before setup'
#[test]
fn store_path_prints_where_the_store_is_creates_nothing_and_works_before_setup() {
    let sb = Sandbox::new();
    let plain = Sandbox::with(RepoOptions::new().no_setup().workspaces(&["a"]));
    for cwd in [sb.main.clone(), sb.wt("a")] {
        let r = sb.mascc(cmd::STORE_PATH, &cwd);
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert_eq!(r.stdout, format!("{}\n", sb.store_path().s()));
        let d = sb.mascc(&argv![cmd::STORE_PATH, "--dir"], &cwd);
        assert_eq!(d.stdout, format!("{}\n", parent(&sb.store_path()).s()));
    }
    let json = sb.json(cmd::STATUS, &sb.main);
    assert_eq!(
        realpath(json["data_dir"].as_str().expect("data_dir")),
        realpath(sb.mascc(&argv![cmd::STORE_PATH, "--dir"], &sb.main).stdout.trim())
    );

    // Not enabled: where it would be, and nothing is created.
    let r = plain.mascc(cmd::STORE_PATH, plain.wt("a"));
    assert_eq!(r.code, 0, "{}", r.stderr);
    let printed = PathBuf::from(r.stdout.trim());
    let dir = parent(&printed);
    assert_eq!(basename(&printed), "state.db");
    assert_eq!(parent(&dir), plain.mascc_home.join("repos"));
    assert!(is_match(r"^main-[0-9a-f]{12}$", &basename(&dir)), "{}", dir.display());
    assert!(!plain.mascc_home.join("repos").exists(), "nothing created");
    // ...and it is where setup then puts it.
    assert_eq!(plain.mascc(&argv![cmd::SETUP, "--no-hooks"], &plain.main).code, 0);
    assert_eq!(plain.store_path().s(), r.stdout.trim());

    // Outside a git repository: exit 1. Wrong usage: exit 1.
    let outside = sb.mascc(cmd::STORE_PATH, &sb.home);
    assert_eq!(outside.code, 1);
    assert!(is_match(r"^mascc: not inside a git repository", &outside.stderr), "{}", outside.stderr);
    for bad in [vec!["store"], vec!["store", "where"], vec!["store", "path", "--nope"]] {
        let b = sb.mascc(&bad, &sb.main);
        assert_eq!(b.code, 1, "{}", bad.join(" "));
        assert!(is_match(r"^mascc store: ", &b.stderr), "{}", b.stderr);
        assert_eq!(b.stdout, "");
    }
}

// TS: 'a call records its prompt id, and opening work logs a begin event'
#[test]
fn a_call_records_its_prompt_id_and_opening_work_logs_a_begin_event() {
    let sb = Sandbox::new();
    let a = ClaudeAgent::new(&sb, "s1", sb.wt("a"));
    let r = a.read("README.md");
    let call = sb.sql("SELECT prompt_id FROM call WHERE tool_use_id = ?", &[json!(r.tool_use_id)]).into_iter().next();
    assert_eq!(call.and_then(|c| field(&c, "prompt_id")), Some(json!(a.prompt)));
    let ev = sb
        .sql("SELECT e.kind FROM txn_event e JOIN call c ON c.txn_id = e.txn_id WHERE c.tool_use_id = ? ORDER BY e.id", &[json!(r.tool_use_id)])
        .into_iter()
        .next();
    assert_eq!(ev.and_then(|e| field(&e, "kind")), Some(json!("begin")));
}

// TS: 'a schema-v1 store (fixture) is migrated to the current schema by the next command, without losing data'
#[test]
fn a_schema_v1_store_is_migrated_to_the_current_schema_without_losing_data() {
    let sb = Sandbox::new();
    sb.load_store(&fixture_sql(1));
    assert_eq!(user_version(&sb), json!(1));
    let r = sb.mascc(&argv![cmd::LOG, "--json"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(user_version(&sb), json!(19)); // the current schema (19 since a work's current host, 2026-12-13)
    let rows = sb.sql("SELECT tool_name, prompt_id FROM call WHERE call_key = 'k1'", &[]);
    assert_eq!(stable(&Value::Array(rows)), stable(&json!([{"tool_name": "Read", "prompt_id": null}])));
    let policies: Vec<Value> = sb.sql("SELECT policy FROM txn", &[]).iter().map(|x| x["policy"].clone()).collect();
    assert_eq!(policies, vec![json!("branch")]);
    assert_eq!(sb.mascc(&argv![cmd::LOG, "--json"], &sb.main).code, 0, "opening it again is a no-op");
    assert_eq!(user_version(&sb), json!(19)); // the current schema (19 since a work's current host, 2026-12-13)
}

// TS: 'a schema-v10 store (fixture): the finding ids of before 2026-11-17 are rewritten, with direction and violation'
#[test]
fn a_schema_v10_store_the_finding_ids_of_before_2026_11_17_are_rewritten() {
    let sb = Sandbox::new();
    sb.load_store(&fixture_sql(10));
    let r = sb.mascc(&argv![cmd::LOG, "--json"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(user_version(&sb), json!(19)); // the current schema (19 since a work's current host, 2026-12-13)
    let got: Vec<(Value, Value)> = sb
        .sql("SELECT kind, detail_json AS d FROM notification ORDER BY id", &[])
        .into_iter()
        .map(|x| {
            let d = match x["d"].as_str() {
                Some(s) if s.starts_with('{') => serde_json::from_str(s).expect("detail JSON"),
                _ => x["d"].clone(),
            };
            (x["kind"].clone(), d)
        })
        .collect();
    let kinds: Vec<Value> = got.iter().map(|x| x.0.clone()).collect();
    assert_eq!(
        kinds,
        [
            "read_version_mismatch",
            "write_skew",
            "write_skew",
            "write_skew",
            "isolation_violation",
            "isolation_violation",
            "stale_read",
            "ww",
            "dirty_read"
        ]
        .iter()
        .map(|k| json!(k))
        .collect::<Vec<_>>()
    );
    let d = |i: usize, k: &str| field(&got[i].1, k);
    let s = |v: Value| Some(v);
    assert_eq!(d(0, "kind"), s(json!("read_version_mismatch")));
    assert_eq!([d(1, "kind"), d(1, "direction")], [s(json!("write_skew")), s(json!("outgoing"))]);
    assert_eq!(d(1, "callers"), s(json!([{"path": "b.py", "line": 3, "text": "f(1)"}])), "the rest of the finding is kept");
    assert_eq!([d(2, "kind"), d(2, "direction")], [None, s(json!("outgoing"))], "no kind is added to a detail that had none");
    assert_eq!([d(3, "kind"), d(3, "direction")], [s(json!("write_skew")), s(json!("incoming"))]);
    assert_eq!([d(4, "kind"), d(4, "violation")], [s(json!("isolation_violation")), s(json!("cross_workspace"))]);
    assert_eq!([d(5, "kind"), d(5, "violation"), d(5, "shared")], [None, s(json!("shared_workspace")), s(json!(true))]);
    assert_eq!(d(6, "kind"), s(json!("stale_read")), "kept ids are untouched");
    let keys: Vec<(String, String)> = sb
        .sql(
            "SELECT dedupe_key AS d, coalesce_key AS c FROM notification WHERE kind = 'write_skew' AND coalesce_key IS NOT NULL ORDER BY id",
            &[],
        )
        .iter()
        .map(|k| {
            let part = |v: &Value| v.as_str().expect("a key").split(':').nth(1).unwrap_or_default().to_string();
            (part(&k["d"]), part(&k["c"]))
        })
        .collect();
    let w = || ("write_skew_outgoing".to_string(), "write_skew_outgoing".to_string());
    assert_eq!(keys, vec![w(), w()], "the keys a re-run compares with");
    assert_eq!(got[7].1, json!("not json"));
    assert_eq!(got[8].1, Value::Null);
}

// TS: 'a schema-v11 store (fixture) is migrated by the next command: old rows get revisions in time order, equal times one revision, and the counter continues'
#[test]
fn a_schema_v11_store_is_migrated_old_rows_get_revisions_in_time_order() {
    let sb = Sandbox::new();
    sb.load_store(&fixture_sql(11));
    assert_eq!(user_version(&sb), json!(11));
    let r = sb.mascc(&argv![cmd::LOG, "--json"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(user_version(&sb), json!(19)); // the current schema (19 since a work's current host, 2026-12-13)
    // Version 14 (the workspace model): the rows of an older store are this machine's git worktrees.
    let kinds: Vec<Value> = sb.sql("SELECT DISTINCT kind || ' ' || machine AS k FROM workspace", &[]).iter().map(|x| x["k"].clone()).collect();
    assert_eq!(kinds, vec![json!("git-worktree local")]);
    let unnamed = sb.sql("SELECT COUNT(*) AS n FROM txn t WHERE NOT EXISTS (SELECT 1 FROM workspace w WHERE w.id = t.workspace_id)", &[]);
    assert_eq!(unnamed[0]["n"], json!(0), "every transaction names a workspace");
    let one = |q: &str| sb.sql(q, &[]).into_iter().next().unwrap_or_else(|| panic!("no row: {q}"));
    let c1 = one("SELECT rev_pre, rev_post FROM call WHERE id = 1");
    let c2 = one("SELECT rev_pre, rev_post FROM call WHERE id = 2");
    let t = one("SELECT began_rev, lease_expires_at FROM txn WHERE id = 1");
    let n = one("SELECT created_rev, delivered_rev FROM notification WHERE id = 1");
    let e = one("SELECT rev FROM txn_event WHERE txn_id = 1");
    let accs: Vec<Value> = sb.sql("SELECT rev FROM access ORDER BY id", &[]).iter().map(|x| x["rev"].clone()).collect();
    let (a1, a2) = (accs.first().cloned().unwrap_or(Value::Null), accs.get(1).cloned().unwrap_or(Value::Null));
    // Time order: 500 (the txn, its begin event) < 1000 (call 2) < 2000 (queued) < 3000 (call 1 starts) < 3005 (call 1 ends, delivered).
    assert_eq!(t["began_rev"], 1);
    assert_eq!(e["rev"], 1, "the same time: the same revision");
    assert_eq!(json!([c2["rev_pre"], c2["rev_post"], a2]), json!([2, 2, 2]), "call 2 (and its access) before call 1, though inserted after it");
    assert_eq!(n["created_rev"], 3);
    assert_eq!(c1["rev_pre"], 4);
    assert_eq!(json!([c1["rev_post"], a1, n["delivered_rev"]]), json!([5, 5, 5]));
    assert_eq!(t.get("lease_expires_at"), Some(&Value::Null), "old open transactions get no lease");
    let revs = || -> Vec<Value> { sb.sql("SELECT rev FROM revision", &[]).iter().map(|x| x["rev"].clone()).collect() };
    assert_eq!(revs(), vec![json!(5)], "the counter continues from the last one");
    // Every revision column of spec/store.md §5.1 exists.
    for (table, col) in [
        ("session", "started_rev"),
        ("session", "last_seen_rev"),
        ("session", "ended_rev"),
        ("txn", "ended_rev"),
        ("txn", "lease_rev"),
        ("peek", "rev"),
        ("peek_dep", "created_rev"),
        ("commit_rec", "started_rev"),
        ("commit_rec", "finished_rev"),
        ("reservation", "created_rev"),
        ("reservation", "released_rev"),
        ("workspace", "created_rev"),
        ("workspace", "removed_rev"),
        ("lifecycle", "rev"),
        ("raw_payload", "rev"),
        ("conflict", "detected_rev"),
        ("gate_check", "added_rev"),
    ] {
        sb.sql(&format!("SELECT {col} FROM {table} LIMIT 1"), &[]);
    }
    // Opening it again changes nothing; a new event comes after the old ones.
    assert_eq!(sb.mascc(&argv![cmd::LOG, "--json"], &sb.main).code, 0);
    assert_eq!(revs(), vec![json!(5)]);
    ClaudeAgent::new(&sb, "s2", sb.wt("a")).start();
    let started = one("SELECT started_rev FROM session WHERE id = 's2'")["started_rev"].as_i64().expect("started_rev");
    assert!(started > 5, "{started}");
}

// TS: 'a store written by a newer schema is refused: a command exits 1 and names both versions; the hook logs it and records nothing'
#[test]
fn a_store_written_by_a_newer_schema_is_refused() {
    let sb = Sandbox::new();
    let a = ClaudeAgent::new(&sb, "sess-newer", sb.wt("a"));
    a.read("README.md");
    let known = user_version(&sb).as_i64().expect("user_version");
    let before = calls(&sb.store_path());
    // A newer build migrated the store (a fixture: the harness writes only this pragma).
    {
        let db = Connection::open(sb.store_path()).expect("open the store");
        db.execute_batch(&format!("PRAGMA user_version = {}", known + 1)).expect("set user_version");
    }
    let newer = format!(
        "schema version {}, newer than this build's {known}: it was written by a newer mascc; use that version",
        known + 1
    );
    let log = sb.mascc(cmd::LOG, sb.wt("a"));
    assert_eq!(log.code, 1, "{}", log.stderr);
    assert!(is_match(&newer, &log.stderr), "{}", log.stderr);
    let r = a.read("README.md");
    let post = r.post.as_ref();
    assert_eq!(
        (r.pre.code, r.pre.stdout.as_str(), post.map(|p| p.code), post.map(|p| p.stdout.as_str())),
        (0, "", Some(0), Some(""))
    );
    assert_eq!(calls(&sb.store_path()), before, "nothing recorded");
    let errors = sb.errors_log().unwrap_or_default();
    assert!(is_match(&newer, &errors), "{errors}");
    assert_eq!(user_version(&sb), json!(known + 1), "left as it was");
}

// TS: "an event whose detail can't be read is skipped by `status`, and logged; the rest of the report stands"
#[test]
fn an_event_whose_detail_cant_be_read_is_skipped_by_status_and_logged() {
    // Found in phase A: one bad `auto` event's detail JSON turned the whole gather into `db.error`.
    let sb = Sandbox::new();
    ClaudeAgent::new(&sb, "sess-bad-detail", sb.wt("a")).write("src/new.py", "X = 1\n");
    let txn = sb.sql("SELECT id FROM txn WHERE status = 'open'", &[])[0]["id"].as_i64().expect("a txn id");
    // A store row a crash or another build left unreadable (a fixture: the harness writes these rows only).
    {
        let db = Connection::open(sb.store_path()).expect("open the store");
        let mut ev = db.prepare("INSERT INTO txn_event (txn_id, kind, ts, detail_json) VALUES (?, ?, ?, ?)").expect("prepare");
        let ready = to_json(&json!({"tip": "x", "targetTip": "y", "target": "main", "result": "rejected", "reason": "readable", "held": 0, "landed": 0}));
        ev.execute(rusqlite::params![txn, "ready", now_ms(), ready]).expect("insert");
        ev.execute(rusqlite::params![txn, "auto", now_ms(), "{not json"]).expect("insert");
        ev.execute(rusqlite::params![txn, "boundary", now_ms(), "{not json either"]).expect("insert");
    }
    let st = sb.json(cmd::STATUS, sb.wt("a"));
    assert_eq!(st["db"].get("error"), Some(&Value::Null));
    let txns = st["transactions"].as_array().expect("transactions");
    let t = txns.iter().find(|x| x["id"] == txn).unwrap_or_else(|| panic!("{}", to_json(&st["transactions"])));
    let last = t.get("last").filter(|l| !l.is_null());
    assert_eq!(
        [last.and_then(|l| field(l, "kind")), last.and_then(|l| field(l, "reason"))],
        [Some(json!("ready")), Some(json!("readable"))],
        "the unreadable auto event is skipped"
    );
    let boundary = t.get("boundary").filter(|b| !b.is_null());
    assert_eq!(boundary.and_then(|b| field(b, "trigger")), Some(json!("a boundary")));
    assert!(!st["working"].as_array().expect("working").is_empty(), "the rest of the report");
    let errors = sb.errors_log().unwrap_or_default();
    assert!(is_match(&format!(r"txn_event \d+ \(auto\) of txn #{txn}: its detail is not JSON"), &errors), "{errors}");
    assert_eq!(sb.mascc(cmd::STATUS, sb.wt("a")).code, 0);
}

#[test]
fn release_0_1_0_keeps_the_recorded_read_when_reopened() {
    let sb = Sandbox::new();
    sb.load_store(&fixture_sql(19));
    for _ in 0..2 {
        let log = sb.mascc(&["log", "--json"], &sb.main);
        assert_eq!(log.code, 0, "{}", log.stderr);
        assert!(log.stdout.contains("release-fixture") && log.stdout.contains("README.md"), "{}", log.stdout);
        assert_eq!(calls(&sb.store_path()), 1);
        assert_eq!(sb.sql("PRAGMA integrity_check", &[])[0]["integrity_check"], "ok");
    }
}
