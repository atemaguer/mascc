//! `Mascc::events` (spec/sdk.md, spec/grpc.md "Events"): in process (the store read by this process), and through
//! `mascc serve` (the `Events` call): replay from a revision, then live, in order; an unknown kind refused; a reader
//! that falls behind gets a gap and the stream resumes from it by itself, losing nothing.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{write, Repo};
use mascc_stig_sdk::*;
use serde_json::Value;

const APP: &str = "def foo(a):\n    return a\n";

fn kinds(es: &[Value]) -> Vec<&str> {
    es.iter().map(|e| e["kind"].as_str().unwrap()).collect()
}

/// The next `n` events, or fewer when `limit` passed.
fn take(st: &mut EventStream, n: usize, limit: Duration) -> Vec<Value> {
    let until = Instant::now() + limit;
    let mut out = vec![];
    while out.len() < n {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match st.next_timeout(left) {
            Some(e) => out.push(e.unwrap()),
            None => break,
        }
    }
    out
}

/// alice writes app.py in a, bob reads README.md in b; the revision between the two.
fn two_works(r: &Repo, m: &Mascc) -> (Transaction, Transaction, i64) {
    let a = m.begin(BeginOptions::new(r.wt("a")).agent("alice")).unwrap();
    let b = m.begin(BeginOptions::new(r.wt("b")).agent("bob")).unwrap();
    write(r.wt("a"), "src/app.py", "def foo(a):\n    return a + 1\n");
    a.observe(WriteObservation { before: Some(APP.into()), after: Some("def foo(a):\n    return a + 1\n".into()), ..WriteObservation::new("src/app.py") }).unwrap();
    let mid = m.revision().unwrap();
    b.observe(ReadObservation::new("README.md")).unwrap();
    (a, b, mid)
}

fn order_and_resume(r: &Repo, m: &Mascc) {
    let (a, _b, mid) = two_works(r, m);
    let mut all = m.events(&EventsOptions::default().since(0)).unwrap();
    let got = take(&mut all, 4, Duration::from_secs(10));
    assert_eq!(kinds(&got), ["begun", "wrote", "begun", "read"], "{got:#?}");
    assert_eq!((got[1]["work"]["agent"].as_str(), got[1]["files"][0]["path"].as_str()), (Some("alice"), Some("src/app.py")));
    let revs: Vec<i64> = got.iter().map(|e| e["revision"].as_i64().unwrap()).collect();
    assert!(revs.windows(2).all(|w| w[0] <= w[1]), "{revs:?}");
    assert_eq!(all.revision(), revs[3], "where to resume");
    // From the revision between them: only bob's; then live, alice reads.
    let mut after = m.events(&EventsOptions::default().since(mid).kinds(["read", "wrote"])).unwrap();
    assert_eq!(kinds(&take(&mut after, 1, Duration::from_secs(10))), ["read"]);
    a.observe(ReadObservation::new("README.md")).unwrap();
    let live = take(&mut after, 1, Duration::from_secs(10));
    assert_eq!((kinds(&live), live[0]["work"]["agent"].as_str()), (vec!["read"], Some("alice")));
    // An unknown kind.
    let bad = m.events(&EventsOptions::default().kinds(["exploded"])).err().expect("refused");
    assert!(bad.to_string().contains("invalid") && bad.to_string().contains("exploded"), "{bad}");
}

#[test]
fn in_process_events_in_order_replayed_from_a_revision_then_live() {
    common::setup();
    let r = Repo::new(&[("src/app.py", APP), ("README.md", "# demo\n")], &["a", "b"]);
    let m = open(&r.main, OpenOptions::default()).unwrap();
    order_and_resume(&r, &m);
    m.close().unwrap();
}

fn mascc_bin() -> PathBuf {
    match std::env::var("MASCC_BIN") {
        Ok(b) if !b.trim().is_empty() => PathBuf::from(b.trim()),
        _ => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/release/mascc"),
    }
}

/// `mascc serve` in the repository (this process's environment: the test's MASCC_HOME), killed when dropped.
struct Server(Child);

impl Server {
    fn start(r: &Repo) -> Server {
        let bin = mascc_bin();
        assert!(bin.exists(), "{} is not built: cargo build --release -p mascc-cli", bin.display());
        let child = Command::new(bin).args(["serve", "--tick", "20"]).current_dir(&r.main).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let s = Server(child);
        let sock = r.ctx().data_dir.join("grpc.sock");
        let until = Instant::now() + Duration::from_secs(10);
        while !sock.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        s
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The repository, enabled (an in-process open makes its store), and a client of its server.
fn served() -> (Repo, Server, Mascc) {
    common::setup();
    let r = Repo::new(&[("src/app.py", APP), ("README.md", "# demo\n")], &["a", "b"]);
    open(&r.main, OpenOptions::default()).unwrap().close().unwrap();
    let s = Server::start(&r);
    let m = client::connect(&r.main, OpenOptions::default()).unwrap();
    (r, s, m)
}

#[test]
fn through_a_server_events_in_order_replayed_from_a_revision_then_live() {
    let (r, _s, m) = served();
    order_and_resume(&r, &m);
    m.close().unwrap();
}

#[test]
fn through_a_server_a_reader_that_falls_behind_gets_a_gap_and_resumes_losing_nothing() {
    let (r, _s, m) = served();
    let a = m.begin(BeginOptions::new(r.wt("a")).agent("alice")).unwrap();
    for i in 0..900 {
        a.observe(ReadObservation::new(if i % 2 == 0 { "src/app.py" } else { "README.md" })).unwrap();
    }
    let o = EventsOptions { since: Some(0), coalesce_ms: Some(0), buffer: Some(16), kinds: vec!["read".into()], ..EventsOptions::default() };
    let mut st = m.events(&o).unwrap();
    // Not read for a while: this client holds 256, the connection's window some more, the server 16, then a gap.
    std::thread::sleep(Duration::from_secs(2));
    let mut got: Vec<Value> = vec![];
    while got.iter().filter(|e| e["kind"] == "read").count() < 900 {
        let more = take(&mut st, 1, Duration::from_secs(30));
        if more.is_empty() {
            break;
        }
        got.extend(more);
    }
    // Nothing more: no read came twice.
    assert!(take(&mut st, 1, Duration::from_millis(500)).is_empty());
    let gaps: Vec<&Value> = got.iter().filter(|e| e["kind"] == "gap").collect();
    assert!(!gaps.is_empty(), "a gap among {} events", got.len());
    let revs: Vec<i64> = got.iter().filter(|e| e["kind"] == "read").map(|e| e["revision"].as_i64().unwrap()).collect();
    assert_eq!(revs.len(), 900, "every read, once, across the gap");
    assert!(revs.windows(2).all(|w| w[0] < w[1]), "in order, none twice");
    m.close().unwrap();
}

/// `reload_policy`: the first look records, a change is said once with what applies when, and it is a `policy` event.
fn reload(r: &Repo, m: &Mascc) {
    r.local_policy(r#"{"version": 1, "profile": "isolation"}"#);
    m.reload_policy().unwrap(); // what mascc saw first (a server's tick may have seen it already)
    let since = m.revision().unwrap();
    r.local_policy(r#"{"version": 1, "profile": "awareness"}"#);
    let got = m.reload_policy().unwrap();
    assert_eq!(got.profile, "awareness");
    let mut st = m.events(&EventsOptions { since: Some(since), kinds: vec!["policy".into()], ..Default::default() }).unwrap();
    let es = take(&mut st, 1, Duration::from_secs(10));
    assert_eq!(kinds(&es), ["policy"]);
    assert!(es[0]["work"].is_null() && es[0]["atOnce"].as_array().unwrap().iter().any(|k| k == "signals.events"), "{es:?}");
    if got.changed {
        assert!(got.at_once.iter().any(|k| k == "signals.events") && got.new_work.is_empty(), "{got:?}");
        assert_eq!(got.before["profile"], "isolation");
    }
    let again = m.reload_policy().unwrap();
    assert!(!again.changed && again.keys.is_empty(), "{again:?}");
}

#[test]
fn in_process_reload_policy() {
    let r = Repo::new(&[("app.py", APP)], &["a"]);
    let m = open(&r.main, OpenOptions::default()).unwrap();
    reload(&r, &m);
}

#[test]
fn through_a_server_reload_policy() {
    let (r, _s, m) = served();
    reload(&r, &m);
}

/// `state()` and `on("state")`: alice's work lands; bob's state says he is behind by it, with its
/// landing sentence, and the listener hears it without asking.
fn state_and_its_event(r: &Repo, m: &Mascc) {
    let a = m.begin(BeginOptions::new(r.wt("a")).agent("alice")).unwrap();
    let b = m.begin(BeginOptions::new(r.wt("b")).agent("bob")).unwrap();
    b.observe(ReadObservation::new("README.md")).unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    let tx = std::sync::Mutex::new(tx);
    let id = m.on("state", move |e| tx.lock().unwrap().send(e.clone()).unwrap()).unwrap();
    assert!(m.on("exploded", |_| {}).is_err(), "an unknown kind");
    let s = m.state(&StateOptions::work("b")).unwrap();
    assert_eq!((s.len(), s[0]["work"]["agent"].as_str(), s[0]["behind"]["count"].as_i64()), (1, Some("bob"), Some(0)), "{s:#?}");
    let new = "def foo(a):\n    return a + 1\n";
    write(r.wt("a"), "src/app.py", new);
    a.observe(WriteObservation { before: Some(APP.into()), after: Some(new.into()), ..WriteObservation::new("src/app.py") }).unwrap();
    common::git(r.wt("a"), &["commit", "-qam", "foo adds one"]);
    let landed = a.commit(&LandOptions::default()).unwrap();
    assert_eq!(landed.result, LandOutcome::Landed, "{landed:?}");
    let s = m.state(&StateOptions::work("b")).unwrap();
    let typed = m.typed_state(&StateOptions::work("b")).unwrap();
    assert_eq!(typed[0].work.agent.as_deref(), Some("bob"));
    assert_eq!(typed[0].behind.as_ref().unwrap().count, s[0]["behind"]["count"].as_u64().unwrap());
    let behind = &s[0]["behind"];
    assert!(behind["count"].as_i64().unwrap() >= 1, "{s:#?}");
    assert_eq!(behind["commits"][0]["landing"]["sentence"], "The changes landed in main.", "{s:#?}");
    // Every open work, without naming one.
    assert_eq!(m.state(&StateOptions::default()).unwrap().len(), 1, "alice's work landed: bob's is the open one");
    assert!(m.state(&StateOptions { level: Some("sideways".into()), ..Default::default() }).is_err());
    let until = Instant::now() + Duration::from_secs(10);
    let mut heard = None;
    while Instant::now() < until {
        if let Ok(e) = rx.recv_timeout(Duration::from_millis(100)) {
            if e["work"]["agent"] == "bob" {
                heard = Some(e);
                break;
            }
        }
    }
    let e = heard.expect("bob's state event after alice's landing");
    assert_eq!(e["kind"], "state");
    assert!(e["state"]["behind"]["count"].as_i64().unwrap() >= 1, "{e:#}");
    assert!(m.off(id));
    m.close().unwrap();
}

#[test]
fn in_process_state_and_its_event() {
    let r = Repo::new(&[("src/app.py", APP), ("README.md", "# demo\n")], &["a", "b"]);
    let m = open(&r.main, OpenOptions::default()).unwrap();
    state_and_its_event(&r, &m);
}

#[test]
fn through_a_server_state_and_its_event() {
    let (r, _s, m) = served();
    state_and_its_event(&r, &m);
}

#[test]
fn sdk_observations_replay_once_on_another_store() {
    use mascc_stig_hooks::log::{apply, export};
    use mascc_stig_store::{SqliteStore, Store, StoreOptions};
    let source = Repo::new(&[], &["a", "b"]);
    let dest = Repo::new(&[], &[]);
    let m = open(&source.main, OpenOptions::default()).unwrap();
    let peer = open(&dest.main, OpenOptions::default()).unwrap();
    let a = m.begin(BeginOptions::new(source.wt("a")).agent("alice")).unwrap();
    a.observe(ReadObservation { content: Some("private source text".into()), ..ReadObservation::new("README.md") }).unwrap();
    let db = SqliteStore::open(&source.ctx().db_path, StoreOptions::default()).unwrap();
    let other = SqliteStore::open(&dest.ctx().db_path, StoreOptions::default()).unwrap();
    other.set_meta("host", Some("peer")).unwrap();
    let (batch, _) = export(&source.ctx(), &db, None, 0, "metadata").unwrap();
    assert!(!batch.contains("private source text"));
    a.observe(WriteObservation { before: Some("old".into()), after: Some("private edit".into()), ..WriteObservation::new("src/app.py") }).unwrap();
    let first = apply(&dest.ctx(), &other, &batch).unwrap();
    let (next, _) = export(&source.ctx(), &db, None, first.last, "metadata").unwrap();
    assert!(!next.contains("private edit"));
    assert!(apply(&dest.ctx(), &other, &next).unwrap().applied > 0);
    for replay in [&batch, &next] {
        assert_eq!(apply(&dest.ctx(), &other, replay).unwrap().applied, 0);
    }
    let mut stream = peer.events(&EventsOptions::default().since(0).kinds(["read", "wrote"])).unwrap();
    let got = take(&mut stream, 2, Duration::from_secs(10));
    assert_eq!(kinds(&got), ["read", "wrote"], "{batch} {got:?}");
    assert_eq!(got[1]["files"][0]["path"], "src/app.py");
    assert_eq!(got[0]["files"][0]["path"], "README.md");
}

#[test]
fn typed_state_preserves_an_older_revision_and_future_fields() {
    let s: WorkState = serde_json::from_str(include_str!("../../../conformance/fixtures/state-forward.json")).unwrap();
    assert_eq!(s.as_of.revision, Some(7));
    assert!(s.behind.is_none() && s.work.txn.is_none());
    assert_eq!(s.private, ["ahead", "fits"]);
    assert_eq!(s.landing.status, "future-status");
    assert_eq!(s.landing.extra["futureDetail"], true);
    assert_eq!(s.extra["futureField"], "preserved");
}

/// An attached work's observations name its own files (scope `repo`, its workspace), as its hook events do: an
/// `external` access never leaves its host (spec/distributed.md §7), so another host would learn nothing of the work.
#[test]
fn an_attached_work_s_observations_are_logged_as_its_files() {
    use mascc_stig_check::attached::{attach, AttachArgs};
    use mascc_stig_hooks::log::export;
    use mascc_stig_store::{SqliteStore, StoreOptions};
    let r = Repo::new(&[("src/x.txt", "one\ntwo\n")], &[]);
    let dir = r.base.join("attempt");
    write(&dir, "src/x.txt", "one\ntwo\n");
    let base = common::git(&r.main, &["rev-parse", "main"]);
    // Opened before the attach (a host's long-lived server): its context has never heard of the directory.
    let m = open(&r.main, OpenOptions::default()).unwrap();
    let ctx = r.ctx();
    let db = SqliteStore::open(&ctx.db_path, StoreOptions::default()).unwrap();
    let args = AttachArgs {
        dir: Some(&dir), no_dir: false, start: None, base: Some(&base), task: "t/x", target: None, agent: Some("alice"), title: None,
        for_whom: None, max_per_delivery: None, interruptions_per_hour: None, lease_ttl_ms: 60_000, now: mascc_stig_core::clock::now_ms(), content: None,
    };
    let ws = attach(&db, &ctx, &args).unwrap().workspace;
    let t = m.begin(BeginOptions::new(ws.id.as_str()).agent("alice").task("t/x")).unwrap();
    t.observe(ReadObservation { content: Some("one\ntwo\n".into()), ..ReadObservation::new("src/x.txt") }).unwrap();
    write(&dir, "src/x.txt", "one\nTWO\n");
    t.observe(WriteObservation { before: Some("one\ntwo\n".into()), after: Some("one\nTWO\n".into()), ..WriteObservation::new("src/x.txt") }).unwrap();
    let (batch, _) = export(&ctx, &db, None, 0, "full").unwrap();
    let accesses: Vec<Value> = batch
        .lines()
        .skip(1)
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["kind"] == "hook")
        .flat_map(|e| e["body"]["capture"]["accesses"].as_array().cloned().unwrap_or_default())
        .collect();
    let modes: Vec<&str> = accesses.iter().map(|a| a["mode"].as_str().unwrap()).collect();
    assert_eq!(modes, ["read", "write"], "{batch}");
    for a in &accesses {
        assert_eq!((a["resource"]["scope"].as_str(), a["resource"]["path"].as_str()), (Some("repo"), Some("src/x.txt")), "{batch}");
        assert_eq!(a["workspaceId"].as_str(), Some(ws.id.as_str()), "{batch}");
    }
}
