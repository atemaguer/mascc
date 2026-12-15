//! Conformance: `mascc serve` (spec/grpc.md, proto/mascc/v1), through its socket grpc.sock: one server per store, its
//! socket's mode, starting and exiting, observations and invalidations, leases, watch from a revision (and
//! `compacted`), compare-and-swap on commit, unknown fields; the hook, served through the `Hook` call when a server
//! runs in its environment, and on the store within 50 ms when the socket doesn't answer; and the semantics that came
//! with the gRPC definition, one test each:
//!
//! - a handle is valid on any connection and after a server restart;
//! - a connection's options are checked when it opens (`Open`), an invalid policy with code `policy`;
//! - only work renews a session's lease; calls that only look do not;
//! - "not enabled" and "another server" have exit codes (`mascc serve` 4 and 3) and a JSON form (`store path`);
//! - a Watch without `from` starts at the store's revision when the request arrives, and says so.

use mascc_conformance::*;
use prost::Message;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

fn rev<T: HasHeader>(r: &T) -> i64 {
    r.header().unwrap_or_else(|| panic!("no header")).revision
}

trait HasHeader {
    fn header(&self) -> Option<&pb::ResponseHeader>;
}

macro_rules! has_header {
    ($($t:ty),*) => { $(impl HasHeader for $t { fn header(&self) -> Option<&pb::ResponseHeader> { self.header.as_ref() } })* };
}
has_header!(pb::OpenResponse, pb::BeginResponse, pb::ObserveResponse, pb::InvalidationsResponse, pb::LeaseGrantResponse, pb::CommitResponse, pb::PrepareResponse, pb::AbortResponse);

/// Where a git worktree is, for Begin.
fn locate(dir: &std::path::Path) -> pb::begin_request::Where {
    pb::begin_request::Where::Locate(pb::WorkspaceLocator { kind: "git-worktree".into(), locator: dir.to_string_lossy().into_owned() })
}

/// Alice (wt a) and bob (wt b): begin, and a read by bob of the file alice then writes.
fn two_agents(g: &GrpcConn, sb: &Sandbox) -> (pb::TxnHandle, pb::TxnHandle) {
    let a = g.begin(&sb.wt("a"), "alice", "s-alice");
    let b = g.begin(&sb.wt("b"), "bob", "s-bob");
    assert_eq!(a.id, None, "no transaction before the first observation: {a:?}");
    assert!(a.workspace_id.starts_with("ws-"), "the workspace, by its id: {a:?}");
    let content = sb.read_file(sb.wt("b"), "src/app.py");
    g.observe(&b, read_of("src/app.py", Some(content))).expect("bob reads");
    (a, b)
}

fn write_foo(g: &GrpcConn, sb: &Sandbox, a: &pb::TxnHandle, to: &str) -> pb::ObserveResponse {
    let before = sb.read_file(sb.wt("a"), "src/app.py");
    let after = before.replace("def foo(a):", to);
    sb.write_file(sb.wt("a"), "src/app.py", &after);
    g.observe(a, write_of("src/app.py", &before, &after)).expect("alice writes")
}

fn options(policy: Option<Value>) -> pb::ConnectionOptions {
    let policy = policy.map(|p| {
        let bytes = serde_json::to_vec(&p).unwrap();
        // A JSON object as a google.protobuf.Struct, through its proto3 JSON form (built by hand: the suite has no
        // JSON mapping for protobuf).
        struct_of(&serde_json::from_slice(&bytes).unwrap())
    });
    pb::ConnectionOptions { policy, client: "conformance".into(), ..Default::default() }
}

fn value_of(v: &Value) -> prost_types::Value {
    use prost_types::value::Kind;
    let kind = match v {
        Value::Null => Kind::NullValue(0),
        Value::Bool(b) => Kind::BoolValue(*b),
        Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap()),
        Value::String(s) => Kind::StringValue(s.clone()),
        Value::Array(a) => Kind::ListValue(prost_types::ListValue { values: a.iter().map(value_of).collect() }),
        Value::Object(_) => Kind::StructValue(struct_of(v)),
    };
    prost_types::Value { kind: Some(kind) }
}

fn struct_of(v: &Value) -> prost_types::Struct {
    prost_types::Struct { fields: v.as_object().unwrap().iter().map(|(k, v)| (k.clone(), value_of(v))).collect() }
}

fn open_call(g: &GrpcConn, o: pb::ConnectionOptions) -> Result<pb::OpenResponse, Failed> {
    g.call(|mut c| async move { c.open(pb::OpenRequest { options: Some(o) }).await })
}

#[test]
fn grpc_open_checks_the_options_when_the_connection_opens() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let h = open_call(&g, options(None)).expect("Open");
    assert!(regex::Regex::new(r"^\d+\.\d+\.\d+").unwrap().is_match(&h.version), "{h:?}");
    assert_eq!(h.server, format!("mascc/{}", h.version));
    assert_eq!(h.store, sb.store_path().s());
    assert!(h.pid > 0 && rev(&h) >= 0, "{h:?}");
    assert_eq!(g.status().version, h.version, "Status says the same version");
    // An invalid policy fails at Open, with code `policy`; and so does any call that carries it.
    let bad = options(Some(json!({ "warn": { "relevance": "everything" } })));
    let e = open_call(&g, bad.clone()).unwrap_err();
    assert_eq!((e.code(), e.status), ("policy", tonic::Code::InvalidArgument), "{e:?}");
    assert!(e.error.message.contains("warn.relevance"), "{e:?}");
    assert!(e.error.revision.is_some(), "every error carries the store's revision: {e:?}");
    let with_bad = GrpcConn::try_open(&s.grpc_socket(), Some(&bad)).unwrap();
    let req = pb::BeginRequest { r#where: Some(locate(&sb.wt("a"))), ..Default::default() };
    assert_eq!(with_bad.call(|mut c| async move { c.begin(req).await }).unwrap_err().code(), "policy");
    // Another repository's directory: invalid.
    let other = own_server_sandbox(RepoOptions::new());
    let e = open_call(&g, pb::ConnectionOptions { repo: Some(other.main.s().into()), ..Default::default() }).unwrap_err();
    assert_eq!(e.code(), "invalid", "{e:?}");
    // Not a directory of a git repository at all.
    let e = open_call(&g, pb::ConnectionOptions { repo: Some(sb.base.s().into()), ..Default::default() }).unwrap_err();
    assert_eq!(e.code(), "not-a-repository", "{e:?}");
    // The options apply to the calls that carry them: a policy without uncommitted reads.
    let off = options(Some(json!({ "warn": { "uncommitted": false } })));
    open_call(&g, off.clone()).expect("a valid policy opens");
    let g_off = GrpcConn::try_open(&s.grpc_socket(), Some(&off)).unwrap();
    let a = g_off.begin(&sb.wt("a"), "alice", "s-alice");
    let req = pb::ReadRequest { txn: Some(a.clone()), target: "src/app.py".into(), isolation: None };
    assert_eq!(g_off.call(|mut c| async move { c.read(req).await }).unwrap_err().code(), "uncommitted-off");
    let req = pb::ReadRequest { txn: Some(a), target: "src/app.py".into(), isolation: None };
    assert!(g.call(|mut c| async move { c.read(req).await }).is_ok(), "the default options read uncommitted changes");
}

#[test]
fn grpc_observations_and_invalidations() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let (a, b) = two_agents(&g, &sb);
    let r0 = g.revision();
    let w = write_foo(&g, &sb, &a, "def foo(a, b):");
    assert!(w.txn_id.is_some(), "{w:?}");
    assert!(rev(&w) > r0, "an observation advances the revision");
    let inv = g.invalidations(&b).unwrap();
    assert!(inv.warnings.iter().any(|w| w.path.as_deref() == Some("src/app.py")), "{inv:?}");
    let first = &inv.warnings[0];
    assert_eq!(first.source.as_ref().and_then(|s| s.agent.as_deref()), Some("alice"), "{first:?}");
    assert!(inv.as_of.is_some() && first.as_of == inv.as_of, "{inv:?}");
    // Delivered once.
    assert!(g.invalidations(&b).unwrap().warnings.is_empty());
    // Errors keep their SDK codes, with a gRPC code each.
    let req = pb::BeginRequest { r#where: Some(locate(std::path::Path::new("/"))), ..Default::default() };
    let e = g.call(|mut c| async move { c.begin(req).await }).unwrap_err();
    assert_eq!((e.code(), e.status), ("not-a-workspace", tonic::Code::InvalidArgument));
    let req = pb::BeginRequest { r#where: Some(pb::begin_request::Where::WorkspaceId("ws-0000000000000000".into())), ..Default::default() };
    let e = g.call(|mut c| async move { c.begin(req).await }).unwrap_err();
    assert_eq!((e.code(), e.status), ("not-a-workspace", tonic::Code::InvalidArgument));
    let req = pb::BeginRequest { r#where: None, ..Default::default() };
    assert_eq!(g.call(|mut c| async move { c.begin(req).await }).unwrap_err().code(), "invalid");
    let req = pb::ReadRequest { txn: Some(b.clone()), target: "foo".into(), isolation: Some("serializable".into()) };
    let e = g.call(|mut c| async move { c.read(req).await }).unwrap_err();
    assert_eq!((e.code(), e.status), ("unsupported", tonic::Code::Unimplemented));
    let req = pb::InvalidationsRequest { txn: None, ..Default::default() };
    assert_eq!(g.call(|mut c| async move { c.invalidations(req).await }).unwrap_err().code(), "invalid");
    let lease = g.txn_lease(&a).expect("a lease");
    assert_eq!(lease.state, pb::LeaseState::Active as i32, "{lease:?}");
}

#[test]
fn grpc_a_handle_is_valid_on_any_connection_and_after_a_server_restart() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let (a, b) = {
        let g1 = s.grpc();
        two_agents(&g1, &sb)
    };
    // Another connection: the handles from the first one name the same transactions.
    let g2 = s.grpc();
    write_foo(&g2, &sb, &a, "def foo(a, b):");
    let g3 = s.grpc();
    let inv = g3.invalidations(&b).unwrap();
    assert!(inv.warnings.iter().any(|w| w.path.as_deref() == Some("src/app.py")), "{inv:?}");
    // A new server: the old handles still work, no Begin again.
    assert_eq!(s.stop(), Some(0));
    let s = Server::start(&sb, &[]);
    let g4 = s.grpc();
    // Bob reads the file again (alice's version is not his: he reads his own workspace's), and alice changes it again.
    let content = sb.read_file(sb.wt("b"), "src/app.py");
    g4.observe(&b, read_of("src/app.py", Some(content))).expect("bob reads, with his old handle");
    let before = sb.read_file(sb.wt("a"), "src/app.py");
    let after = before.replace("def foo(a, b):", "def foo(a, b, c):");
    sb.write_file(sb.wt("a"), "src/app.py", &after);
    g4.observe(&a, write_of("src/app.py", &before, &after)).expect("alice writes, with her old handle");
    let inv = g4.invalidations(&b).unwrap();
    assert!(inv.warnings.iter().any(|w| w.path.as_deref() == Some("src/app.py")), "after a restart: {inv:?}");
    let txns = sb.sql("SELECT COUNT(*) AS n FROM txn WHERE status = 'open'", &[]);
    assert_eq!(txns[0]["n"], json!(2), "the same two transactions, none begun again");
}

#[test]
fn grpc_leases_grant_keepalive_revoke_and_expiry() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &["--tick", "20"]);
    let g = s.grpc();
    let grant = |session: &str, ttl: Option<f64>| {
        let req = pb::LeaseGrantRequest { session: session.into(), ttl };
        g.call(|mut c| async move { c.lease_grant(req).await })
    };
    let keepalive = |lease: i64| g.call(|mut c| async move { c.lease_keep_alive(pb::LeaseKeepAliveRequest { lease }).await });
    let revoke = |lease: i64| g.call(|mut c| async move { c.lease_revoke(pb::LeaseRevokeRequest { lease }).await });
    assert_eq!(grant("s-alice", Some(-1.0)).unwrap_err().code(), "invalid");
    let e = keepalive(999).unwrap_err();
    assert_eq!((e.code(), e.status), ("lease-expired", tonic::Code::NotFound));
    let (a, _b) = two_agents(&g, &sb);
    write_foo(&g, &sb, &a, "def foo(a, b):");
    let txn = g.begin(&sb.wt("a"), "alice", "s-alice").id.expect("an open transaction");
    let r0 = g.revision();
    // Kept alive past its TTL, every quarter of it: the server counts each TTL from its answer, and each keepalive
    // has 0.75 s to come (a 0.3 s TTL kept alive every 150 ms was too close for a loaded machine).
    let l = grant("s-alice", Some(1.0)).unwrap();
    assert!(rev(&l) > r0, "a grant advances the revision");
    assert_eq!((l.ttl, l.session.as_str()), (1.0, "s-alice"));
    for _ in 0..6 {
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(keepalive(l.lease).unwrap().ttl, 1.0);
    }
    assert_eq!(g.txn_lease(&a).unwrap().state, pb::LeaseState::Active as i32);
    // Not kept alive: it expires, and the session's transaction expires with it (not aborted).
    let mut w = g.watch(pb::WatchRequest { from_revision: Some(g.revision()), ..Default::default() }).unwrap();
    let evs = watch_events(&w.events(2, Duration::from_secs(10)));
    let kinds: Vec<&str> = evs.iter().map(|e| e.event.as_str()).collect();
    assert!(kinds.contains(&"expire") && kinds.contains(&"lease_expired"), "{evs:?}");
    let expired = evs.iter().find(|e| e.event == "lease_expired").unwrap();
    assert!(matches!(&expired.body, Some(pb::watch_event::Body::Lease(x)) if x.lease == l.lease), "{expired:?}");
    assert_eq!(g.txn_lease(&a).unwrap().state, pb::LeaseState::Expired as i32);
    assert_eq!(keepalive(l.lease).unwrap_err().code(), "lease-expired");
    assert_eq!(sb.sql("SELECT status FROM txn WHERE id = ?", &[json!(txn)])[0]["status"], json!("open"));
    // Its next activity makes it active again; a revoke expires it at once.
    g.observe(&a, read_of("README.md", None)).unwrap();
    assert_eq!(g.txn_lease(&a).unwrap().state, pb::LeaseState::Active as i32);
    let l2 = grant("s-alice", None).unwrap();
    assert_eq!(l2.ttl, 60.0);
    assert_eq!(revoke(l2.lease).unwrap().expired, vec![txn]);
    assert_eq!(g.txn_lease(&a).unwrap().state, pb::LeaseState::Expired as i32);
    assert_eq!(revoke(l2.lease).unwrap_err().code(), "lease-expired");
}

/// Seconds left of the server's lease `id` (None: gone).
fn left(g: &GrpcConn, id: i64) -> Option<f64> {
    g.status().leases.iter().find(|l| l.lease == id).map(|l| l.left)
}

#[test]
fn grpc_only_work_renews_a_sessions_lease_and_calls_that_only_look_do_not() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let (a, b) = two_agents(&g, &sb);
    write_foo(&g, &sb, &a, "def foo(a, b=0):");
    git(sb.wt("a"), &["commit", "-qam", "foo takes b"]);
    let req = pb::LeaseGrantRequest { session: "s-alice".into(), ttl: Some(600.0) };
    let id = g.ok("LeaseGrant", |mut c| async move { c.lease_grant(req).await }).lease;
    // Time passes on the lease; each step is measured against the one before, so load can only make it pass more.
    let step = || std::thread::sleep(Duration::from_millis(200));
    step();
    let before = left(&g, id).unwrap();
    // Calls that only look, with alice's handle: Begin, Invalidations, Validate, TxnLease, Watch, Status, Revision.
    g.begin(&sb.wt("a"), "alice", "s-alice");
    g.invalidations(&a).unwrap();
    let req = pb::ValidateRequest { txn: Some(a.clone()), ..Default::default() };
    g.ok("Validate", |mut c| async move { c.validate(req).await });
    g.txn_lease(&a);
    drop(g.watch(pb::WatchRequest::default()).unwrap());
    g.status();
    g.revision();
    let after_looking = left(&g, id).unwrap();
    assert!(after_looking < before, "looking renewed the lease: {before} s left, then {after_looking} s");
    // Work does: an observation.
    step();
    let before = left(&g, id).unwrap();
    g.observe(&a, read_of("README.md", None)).unwrap();
    let after_work = left(&g, id).unwrap();
    assert!(after_work > before, "an observation did not renew the lease: {before} s left, then {after_work} s");
    // And so do Read, Sync, Prepare (and Commit, Abort): each one after a step.
    for (what, call) in [("Read", 0), ("Sync", 1), ("Prepare", 2)] {
        step();
        let before = left(&g, id).unwrap();
        let a = a.clone();
        match call {
            0 => drop(g.ok(what, |mut c| async move { c.read(pb::ReadRequest { txn: Some(a.clone()), target: "src/app.py".into(), isolation: None }).await })),
            1 => drop(g.ok(what, |mut c| async move { c.sync(pb::SyncRequest { txn: Some(a.clone()) }).await })),
            _ => drop(g.ok(what, |mut c| async move { c.prepare(pb::PrepareRequest { txn: Some(a.clone()), target: None }).await })),
        }
        let after = left(&g, id).unwrap();
        assert!(after > before, "{what} did not renew the lease: {before} s left, then {after} s");
    }
    // Bob's work renews nothing of alice's.
    step();
    let before = left(&g, id).unwrap();
    g.observe(&b, read_of("README.md", None)).unwrap();
    assert!(left(&g, id).unwrap() < before);
}

#[test]
fn grpc_watch_from_a_revision_and_compacted() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &["--tick", "20", "--history", "3"]);
    let g = s.grpc();
    let (a, b) = two_agents(&g, &sb);
    let from = g.revision();
    write_foo(&g, &sb, &a, "def foo(a, b):");
    let mut w = g.watch(pb::WatchRequest { from_revision: Some(from), events: vec!["invalidate".into(), "prepare".into(), "abort".into()], ..Default::default() }).unwrap();
    assert_eq!((w.created.from_revision, w.created.from_current), (from, false));
    assert!(w.created.watch_id.starts_with('w'), "{:?}", w.created);
    let evs = watch_events(&w.events(1, Duration::from_secs(5)));
    let e = evs.first().expect("an event");
    assert_eq!(e.event, "invalidate", "{e:?}");
    let Some(pb::watch_event::Body::Invalidate(inv)) = &e.body else { panic!("an invalidate body: {e:?}") };
    assert_eq!((inv.session.as_str(), inv.path.as_deref()), ("s-bob", Some("src/app.py")), "{e:?}");
    assert!(e.revision > from);
    // A new event while watching: an abort of bob's work (filtered: only the kinds asked for).
    g.observe(&b, read_of("README.md", None)).unwrap();
    let req = pb::AbortRequest { txn: Some(b.clone()), reason: Some("test".into()), redo: false };
    g.ok("Abort", |mut c| async move { c.abort(req).await });
    let more = watch_events(&w.events(1, Duration::from_secs(5)));
    assert_eq!(more.iter().map(|e| e.event.as_str()).collect::<Vec<_>>(), ["abort"], "{more:?}");
    assert_eq!(more[0].txn, b.id.or(more[0].txn));
    let all: Vec<i64> = evs.iter().chain(more.iter()).map(|e| e.revision).collect();
    assert!(all.windows(2).all(|w| w[0] <= w[1]), "{all:?}");
    // The server keeps 3 events: a watch from the start is compacted, with where to start instead.
    let old = g.watch(pb::WatchRequest { from_revision: Some(0), ..Default::default() }).err().expect("compacted");
    assert_eq!((old.code(), old.status), ("compacted", tonic::Code::OutOfRange));
    let floor = old.error.compact_revision.expect("compactRevision");
    assert!(floor > 0);
    assert!(g.watch(pb::WatchRequest { from_revision: Some(floor), ..Default::default() }).is_ok());
    // Cancelling the stream ends the watch.
    let open = g.status().watches;
    drop(w);
    let until = Instant::now() + Duration::from_secs(10);
    while g.status().watches >= open && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(g.status().watches < open, "the cancelled watch is still counted");
}

#[test]
fn grpc_a_watch_without_from_starts_at_the_stores_revision_when_it_is_asked() {
    let sb = own_server_sandbox(RepoOptions::new());
    // A tick that never comes during the test: the server's event log is read only when a watch starts.
    let s = Server::start(&sb, &["--tick", "600000"]);
    let g = s.grpc();
    let (a, b) = two_agents(&g, &sb);
    write_foo(&g, &sb, &a, "def foo(a, b):");
    let store_rev = sb.sql("SELECT rev FROM revision WHERE id = 1", &[])[0]["rev"].as_i64().unwrap();
    let mut w = g.watch(pb::WatchRequest::default()).unwrap();
    assert!(w.created.from_current, "{:?}", w.created);
    assert_eq!(w.created.from_revision, store_rev, "a watch from now starts at the store's revision, not the server's last read");
    // Nothing from before: the invalidation of bob's read is at or below `from`. A new event comes (once the log is
    // read again: another watch's start reads it).
    let req = pb::AbortRequest { txn: Some(b.clone()), reason: None, redo: false };
    g.ok("Abort", |mut c| async move { c.abort(req).await });
    drop(g.watch(pb::WatchRequest::default()).unwrap());
    let evs = watch_events(&w.events(1, Duration::from_secs(5)));
    assert!(!evs.is_empty(), "the abort came");
    assert!(evs.iter().all(|e| e.revision > store_rev), "{evs:?}");
    assert_eq!(evs[0].event, "abort", "{evs:?}");
}

/// Alice's committed change that breaks nothing (foo gains an optional parameter).
fn harmless_commit(g: &GrpcConn, sb: &Sandbox) -> pb::TxnHandle {
    let (a, _b) = two_agents(g, sb);
    write_foo(g, sb, &a, "def foo(a, b=0):");
    git(sb.wt("a"), &["commit", "-qam", "foo takes b"]);
    a
}

fn commit_req(a: &pb::TxnHandle, tip: Option<String>, revision: Option<i64>) -> pb::CommitRequest {
    pb::CommitRequest { txn: Some(a.clone()), expect: Some(pb::CommitExpect { target_tip: tip, revision }), ..Default::default() }
}

fn landed(r: &pb::CommitResponse) -> &pb::LandResult {
    r.result.as_ref().expect("a landing result")
}

#[test]
fn grpc_commit_compare_and_swap() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let a = harmless_commit(&g, &sb);
    let main_tip = git(&sb.main, &["rev-parse", "main"]).trim().to_string();
    let req = pb::PrepareRequest { txn: Some(a.clone()), target: None };
    let p = g.ok("Prepare", |mut c| async move { c.prepare(req).await });
    assert!(p.prepared, "{p:?}");
    assert_eq!(p.base.as_deref(), Some(main_tip.as_str()));
    assert!(p.txn_id > 0);
    // main moves: a commit expecting the prepared tip is a conflict, with the current values; nothing landed.
    sb.write_file(&sb.main, "README.md", "# demo, moved\n");
    git(&sb.main, &["commit", "-qam", "move main"]);
    let moved = git(&sb.main, &["rev-parse", "main"]).trim().to_string();
    let req = commit_req(&a, Some(main_tip), None);
    let e = g.call(|mut c| async move { c.commit(req).await }).unwrap_err();
    assert_eq!((e.code(), e.status), ("conflict", tonic::Code::Aborted), "{e:?}");
    assert_eq!(e.error.target_tip.as_deref(), Some(moved.as_str()));
    assert_eq!(e.error.target.as_deref(), Some("main"));
    assert_eq!(git(&sb.main, &["rev-parse", "main"]).trim(), moved);
    // A stale store revision too.
    let req = commit_req(&a, Some(moved.clone()), Some(1));
    let stale = g.call(|mut c| async move { c.commit(req).await }).unwrap_err();
    assert_eq!(stale.code(), "conflict");
    assert!(stale.error.revision.unwrap() > 1);
    // With the current values: it lands.
    let now = g.revision();
    let req = commit_req(&a, Some(moved.clone()), Some(now));
    let r = g.ok("Commit", |mut c| async move { c.commit(req).await });
    assert_eq!(landed(&r).result, pb::LandOutcome::Landed as i32, "{r:?}");
    assert_eq!(landed(&r).attempts, 1);
    assert_eq!(landed(&r).validated_at, vec![moved]);
}

fn wait_for(path: &std::path::Path, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// The target moves while a conditional commit's landing check runs (after its validation, before its ref update),
/// by a commit no server lock sees (as `mascc land` from the command line makes): the commit is a `conflict` with the
/// current values, never a landing on the new tip, also when `maxAttempts` allows more attempts.
#[test]
fn grpc_commit_compare_and_swap_holds_until_the_target_ref_is_updated() {
    let pause = tempfile::tempdir().expect("a temp dir");
    let (paused, go) = (pause.path().join("paused"), pause.path().join("go"));
    let check = format!("touch '{}'; while [ ! -f '{}' ]; do sleep 0.02; done", paused.s(), go.s());
    let sb = own_server_sandbox(RepoOptions::new().policy(json!({ "version": 1, "landing": { "checks": [check] } })));
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let a = harmless_commit(&g, &sb);
    for (round, attempts) in [(1, Some(3)), (2, None)] {
        let _ = std::fs::remove_file(&paused);
        let _ = std::fs::remove_file(&go);
        let tip = git(&sb.main, &["rev-parse", "main"]).trim().to_string();
        let mut req = commit_req(&a, Some(tip), None);
        req.max_attempts = attempts;
        let mut stub = g.stub.clone();
        let pending = g.rt.spawn(async move { stub.commit(req).await });
        assert!(wait_for(&paused, Duration::from_secs(60)), "round {round}: the landing check did not run");
        sb.write_file(&sb.main, "README.md", &format!("# demo, moved {round}\n"));
        git(&sb.main, &["commit", "-qam", &format!("move main {round}")]);
        let moved = git(&sb.main, &["rev-parse", "main"]).trim().to_string();
        std::fs::write(&go, "").unwrap();
        let r = g.rt.block_on(pending).expect("the call ran");
        let e = failed(&r.expect_err("a conflict"));
        assert_eq!(e.code(), "conflict", "round {round}: {e:?}");
        assert_eq!(e.error.target.as_deref(), Some("main"));
        assert_eq!(e.error.target_tip.as_deref(), Some(moved.as_str()));
        assert!(e.error.revision.is_some());
        assert_eq!(git(&sb.main, &["rev-parse", "main"]).trim(), moved, "round {round}");
        assert!(g.begin(&sb.wt("a"), "alice", "s-alice").id.is_some(), "still open");
    }
    std::fs::write(&go, "").unwrap();
    let tip = git(&sb.main, &["rev-parse", "main"]).trim().to_string();
    let req = commit_req(&a, Some(tip.clone()), None);
    let r = g.ok("Commit", |mut c| async move { c.commit(req).await });
    assert_eq!(landed(&r).result, pb::LandOutcome::Landed as i32, "{r:?}");
    assert_eq!(landed(&r).validated_at, vec![tip]);
}

#[test]
fn grpc_the_hook_call_needs_the_servers_environment() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let req = pb::HookRequest { args: vec!["--agent".into(), "claude-code".into()], input: "{}".into(), cwd: sb.main.s().into(), env: "not-the-servers".into(), elapsed: 0.0, ..Default::default() };
    let e = g.call(|mut c| async move { c.hook(req).await }).unwrap_err();
    assert_eq!((e.code(), e.status), ("unsupported", tonic::Code::Unimplemented), "{e:?}");
    assert_eq!(g.status().hooks, 0);
    assert!(g.status().grpc_calls >= 2);
}

/// One server takes the hooks of several agents (an embedder's relay): the identity variables travel in the
/// request (`identity`), not in the environment digest. An SDK's call sends no digest (`env` empty) and runs in the
/// server's environment with its identity; a hook process with its own `MASCC_AGENT` and `MASCC_OWNER` is served too.
#[test]
fn grpc_the_hook_call_takes_the_callers_identity_so_one_server_serves_several_agents() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let start = |session: &str| json!({"hook_event_name": "SessionStart", "session_id": session, "cwd": sb.wt("a").s(), "source": "startup"}).to_string();
    let identity: std::collections::HashMap<String, String> = [("MASCC_AGENT".to_string(), "bob".to_string()), ("MASCC_OWNER".to_string(), "bob".to_string())].into();
    let req = pb::HookRequest { args: vec!["--agent".into(), "claude-code".into()], input: start("s-bob"), cwd: sb.wt("a").s().into(), env: String::new(), elapsed: 0.0, identity };
    let r = g.ok("Hook", |mut c| async move { c.hook(req).await });
    assert_eq!(r.exit, 0, "{r:?}");
    // A hook process whose environment names another agent and owner: served, with its identity.
    let run = sb.mascc_with(&["hook", "--agent", "claude-code"], sb.wt("a"), Some(&start("s-carol")), &[("MASCC_AGENT", "carol"), ("MASCC_OWNER", "carol")]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(g.status().hooks, 2, "both events ran in the server");
    let labels = sb.sql("SELECT id, label FROM session ORDER BY id", &[]);
    assert_eq!(labels, vec![json!({"id": "s-bob", "label": "bob"}), json!({"id": "s-carol", "label": "carol"})]);
    let owners = sb.sql("SELECT session_id, json_extract(detail_json, '$.owner') AS owner FROM lifecycle WHERE event = 'Owner' ORDER BY session_id", &[]);
    assert_eq!(owners, vec![json!({"session_id": "s-bob", "owner": "bob"}), json!({"session_id": "s-carol", "owner": "carol"})]);
}

#[test]
fn grpc_one_server_per_store_its_socket_private_and_the_exit_codes() {
    let sb = own_server_sandbox(RepoOptions::new());
    let grpc = grpc_socket(&sb);
    // A stale gRPC socket file (nobody listens) is replaced.
    stale_socket(&grpc);
    let s = Server::start(&sb, &[]);
    assert_eq!(std::fs::metadata(&grpc).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(grpc.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
    assert!(wait_grpc_answering(&grpc, Duration::from_secs(5)));
    // A second server for the same store: exit 3, and it says why.
    let second = sb.mascc(&["serve"], &sb.main);
    assert_eq!(second.code, 3, "{}", second.stderr);
    assert!(second.stderr.contains("another server"), "{}", second.stderr);
    assert!(wait_grpc_answering(&grpc, Duration::from_secs(2)));
    // Stopped: it removes its socket, the only one (the JSON protocol's serve.sock is gone).
    assert_eq!(s.stop(), Some(0));
    assert!(!grpc.exists());
    let dir = grpc.parent().unwrap();
    let left: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.file_type().is_ok_and(|t| std::os::unix::fs::FileTypeExt::is_socket(&t))).map(|e| e.file_name()).collect();
    assert!(left.is_empty(), "no socket left in the state directory: {left:?}");
    // Removing the socket stops a server.
    let mut s = Server::start(&sb, &["--tick", "20"]);
    std::fs::remove_file(&grpc).unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let code = loop {
        if let Some(st) = s.child.try_wait().unwrap() {
            break st.code();
        }
        assert!(Instant::now() < until, "the server did not exit when its gRPC socket was removed");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(code, Some(0));
    // One socket, one listener: while it serves, the state directory has that socket and no other.
    let s = Server::start(&sb, &[]);
    let socks: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.file_type().is_ok_and(|t| std::os::unix::fs::FileTypeExt::is_socket(&t))).map(|e| e.file_name()).collect();
    assert_eq!(socks, [std::ffi::OsString::from("grpc.sock")]);
    drop(s);
    // --grpc with an address it can't serve, or `off` (there is no other protocol to serve): wrong usage.
    assert_eq!(sb.mascc(&["serve", "--grpc", "tcp:127.0.0.1:7000"], &sb.main).code, 2);
    assert_eq!(sb.mascc(&["serve", "--grpc", "off"], &sb.main).code, 2);
    // Not enabled: 4. Not a git repository: 1.
    let off = own_server_sandbox(RepoOptions::new().no_setup());
    let r = off.mascc(&["serve"], &off.main);
    assert_eq!(r.code, 4, "{}", r.stderr);
    assert!(r.stderr.contains("not enabled"), "{}", r.stderr);
    assert_eq!(off.mascc(&["serve"], &off.base).code, 1);
}

#[test]
fn grpc_store_path_json_says_whether_mascc_is_enabled_and_where_the_server_listens() {
    let off = own_server_sandbox(RepoOptions::new().no_setup());
    let r = off.mascc(&["store", "path", "--json"], &off.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(v["enabled"], json!(false), "{v}");
    let sb = own_server_sandbox(RepoOptions::new());
    let v: Value = serde_json::from_str(&sb.mascc(&["store", "path", "--json"], &sb.main).stdout).unwrap();
    assert_eq!(v["enabled"], json!(true), "{v}");
    let dir = sb.store_path().parent().unwrap().to_path_buf();
    assert_eq!(v["store"], json!(sb.store_path().s()));
    assert_eq!(v["dir"], json!(dir.s()));
    // One socket: `socket`, and `grpcSocket` (the name the SDKs read) is the same.
    assert_eq!(v["socket"], json!(grpc_socket(&sb).s()));
    assert_eq!(v["grpcSocket"], json!(grpc_socket(&sb).s()));
    // Outside a git repository: 1, as without --json.
    assert_eq!(sb.mascc(&["store", "path", "--json"], &sb.base).code, 1);
}

/// What one gRPC connection attempt got: refused (no socket, or nobody listens), an answer to `Open`, or the
/// connection closed. Never a wait: an attempt that gets nothing within 2 s fails the test.
#[derive(Debug, PartialEq)]
enum Attempt {
    Refused,
    Answered,
    Closed,
}

fn attempt(socket: &std::path::Path) -> Attempt {
    let t = Instant::now();
    let Ok(g) = GrpcConn::try_open(socket, None) else { return Attempt::Refused };
    let r = g.call(|mut c| async move {
        let mut req = tonic::Request::new(pb::OpenRequest::default());
        req.set_timeout(Duration::from_secs(2));
        c.open(req).await
    });
    match r {
        Ok(_) => Attempt::Answered,
        Err(e) if e.code() != "transport" => panic!("Open failed: {e:?}"),
        Err(e) => {
            assert!(t.elapsed() < Duration::from_millis(2500), "Open got no answer within 2 s: the client hangs ({e:?})");
            Attempt::Closed
        }
    }
}

#[test]
fn grpc_a_client_connecting_while_the_server_starts_or_exits_is_answered_or_refused() {
    let sb = own_server_sandbox(RepoOptions::new());
    let grpc = grpc_socket(&sb);
    stale_socket(&grpc);
    let s = Server::spawn(&sb, &[]);
    let until = Instant::now() + Duration::from_secs(20);
    let mut seen = vec![];
    loop {
        let a = attempt(&grpc);
        let done = a == Attempt::Answered;
        seen.push(a);
        if done {
            break;
        }
        assert!(Instant::now() < until, "the server never answered: {seen:?}");
    }
    let hammer = std::thread::scope(|scope| {
        let h = scope.spawn(|| {
            let mut got = vec![];
            let until = Instant::now() + Duration::from_secs(20);
            while grpc.exists() && Instant::now() < until {
                got.push(attempt(&grpc));
            }
            got.push(attempt(&grpc));
            got
        });
        std::thread::sleep(Duration::from_millis(30));
        s.terminate();
        h.join().unwrap()
    });
    assert_eq!(hammer.last(), Some(&Attempt::Refused), "{hammer:?}");
    assert!(!grpc.exists());
    let mut s = s;
    assert_eq!(s.child.wait().unwrap().code(), Some(0));
}

/// A server started for a client's life exits with it, and its socket and lock are free for a new server at once.
#[test]
fn grpc_exit_with_a_gone_client_frees_the_socket_and_the_lock_for_a_new_server_at_once() {
    let sb = own_server_sandbox(RepoOptions::new());
    let grpc = grpc_socket(&sb);
    let mut client1 = std::process::Command::new("sleep").arg("600").spawn().expect("sleep");
    let pid1 = client1.id().to_string();
    let mut old = Server::start(&sb, &["--exit-with", &pid1, "--tick", "20"]);
    let g = GrpcConn::open(&grpc);
    let old_pid = open_call(&g, options(None)).unwrap().pid;
    // Client 2's open stream on the old server.
    let watcher = GrpcConn::open(&grpc);
    let mut w = watcher.watch(pb::WatchRequest::default()).unwrap();
    client1.kill().unwrap();
    client1.wait().unwrap();
    // The server exits: client 2's stream ends (it is not left waiting).
    let t = Instant::now();
    assert!(w.events(1, Duration::from_secs(10)).is_empty());
    assert!(t.elapsed() < Duration::from_secs(5), "the stream stayed open {:?}", t.elapsed());
    let until = Instant::now() + Duration::from_secs(10);
    while grpc.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!grpc.exists(), "the gRPC socket is still there");
    let new = Server::start(&sb, &[]);
    // The old connection's channel reconnects to the new server.
    let until = Instant::now() + Duration::from_secs(10);
    let new_pid = loop {
        if let Ok(r) = open_call(&g, options(None)) {
            break r.pid;
        }
        assert!(Instant::now() < until, "the channel did not reach the new server");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_ne!(new_pid, old_pid);
    assert_eq!(old.child.wait().unwrap().code(), Some(0));
    assert_eq!(new.stop(), Some(0));
}

/// A BeginRequest with a field this definition doesn't have (tag 99), as a newer client sends it.
#[derive(Clone, PartialEq, Message)]
struct BeginRequestPlus {
    #[prost(message, optional, tag = "6")]
    locate: Option<pb::WorkspaceLocator>,
    #[prost(string, optional, tag = "2")]
    agent: Option<String>,
    #[prost(string, optional, tag = "4")]
    session: Option<String>,
    #[prost(string, tag = "99")]
    future: String,
}

#[test]
fn grpc_requests_with_unknown_fields_are_answered_as_without_them() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let req = BeginRequestPlus { locate: Some(pb::WorkspaceLocator { kind: "git-worktree".into(), locator: sb.wt("a").s().into() }), agent: Some("alice".into()), session: Some("s-alice".into()), future: "from a newer client".into() };
    let path = tonic::codegen::http::uri::PathAndQuery::from_static("/mascc.v1.Mascc/Begin");
    let channel = g.channel.clone();
    let r: pb::BeginResponse = g
        .rt
        .block_on(async move {
            // The connection's channel, with a hand-made request type.
            let mut ch = tonic::client::Grpc::new(channel);
            ch.ready().await.map_err(|e| tonic::Status::unknown(e.to_string()))?;
            ch.unary(tonic::Request::new(req), path, tonic_prost::ProstCodec::<BeginRequestPlus, pb::BeginResponse>::default()).await
        })
        .map(tonic::Response::into_inner)
        .expect("Begin with an unknown field");
    let txn = r.txn.expect("a handle");
    assert!(txn.workspace_id.starts_with("ws-"), "{txn:?}");
    assert_eq!((txn.session.as_str(), txn.agent.as_deref()), ("s-alice", Some("alice")));
}

/// An HPACK string literal, not Huffman-coded (RFC 7541 §5.1, §5.2).
fn hpack_str(b: &mut Vec<u8>, s: &str) {
    let mut n = s.len();
    if n < 127 {
        b.push(n as u8);
    } else {
        b.push(127);
        n -= 127;
        while n >= 128 {
            b.push((n % 128) as u8 | 0x80);
            n /= 128;
        }
        b.push(n as u8);
    }
    b.extend_from_slice(s.as_bytes());
}

fn h2_frame(b: &mut Vec<u8>, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
    b.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    b.extend_from_slice(&[kind, flags]);
    b.extend_from_slice(&stream.to_be_bytes());
    b.extend_from_slice(payload);
}

/// A Status call on `stream`, by hand: HEADERS (`authority` added to the client's dynamic table on stream 1, named by
/// its index 62 after) and the request message in one DATA frame.
fn raw_status_call(b: &mut Vec<u8>, stream: u32, authority: &str) {
    let mut h = vec![0x83, 0x86]; // :method POST, :scheme http
    h.push(0x04); // :path, literal without indexing
    hpack_str(&mut h, "/mascc.v1.Mascc/Status");
    if stream == 1 {
        h.push(0x41); // :authority, literal with incremental indexing
        hpack_str(&mut h, authority);
    } else {
        h.push(0xbe); // dynamic index 62: the newest entry, the authority
    }
    for (n, v) in [("content-type", "application/grpc"), ("te", "trailers")] {
        h.push(0x00);
        hpack_str(&mut h, n);
        hpack_str(&mut h, v);
    }
    h2_frame(b, 0x1, 0x4, stream, &h);
    h2_frame(b, 0x0, 0x1, stream, &[0, 0, 0, 0, 0]); // an empty StatusRequest
}

#[test]
fn grpc_any_authority_is_accepted_on_the_unix_socket() {
    // grpcio sends the socket's path, percent-encoded, as :authority for a `unix:<absolute path>` target. It is not a
    // valid URI authority; the server answers anyway (spec/grpc.md, "Transport"). Two calls: the second names the
    // authority by its index in the dynamic table, as grpcio's encoder does.
    use std::io::{Read, Write};
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let path = grpc_socket(&sb);
    assert!(wait_grpc_answering(&path, Duration::from_secs(5)));
    let authority = path.to_string_lossy().trim_start_matches('/').replace('/', "%2F");
    let mut c = connect_socket(&path).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    h2_frame(&mut out, 0x4, 0, 0, &[]);
    raw_status_call(&mut out, 1, &authority);
    raw_status_call(&mut out, 3, &authority);
    c.write_all(&out).unwrap();
    // Read frames until both streams end; collect the DATA of each.
    let (mut got, mut data, mut ended) = (Vec::new(), std::collections::HashMap::<u32, Vec<u8>>::new(), 0);
    while ended < 2 {
        let mut chunk = [0u8; 8192];
        let n = c.read(&mut chunk).unwrap_or_else(|e| panic!("no answer: {e}"));
        assert!(n > 0, "the server closed the connection");
        got.extend_from_slice(&chunk[..n]);
        while got.len() >= 9 {
            let len = (usize::from(got[0]) << 16) | (usize::from(got[1]) << 8) | usize::from(got[2]);
            if got.len() < 9 + len {
                break;
            }
            let (kind, flags, stream) = (got[3], got[4], u32::from_be_bytes([got[5], got[6], got[7], got[8]]));
            assert_ne!(kind, 0x3, "RST_STREAM on stream {stream}: the authority was refused");
            assert_ne!(kind, 0x7, "GOAWAY");
            if kind == 0x0 {
                data.entry(stream).or_default().extend_from_slice(&got[9..9 + len]);
            }
            if stream != 0 && flags & 0x1 != 0 {
                ended += 1;
            }
            got.drain(..9 + len);
        }
    }
    for stream in [1, 3] {
        let d = &data[&stream];
        assert!(d.len() >= 5, "a gRPC message on stream {stream}");
        let st = pb::StatusResponse::decode(&d[5..]).unwrap();
        assert_eq!(st.pid, i64::from(s.child.id()), "stream {stream}");
    }
}

#[test]
fn grpc_a_client_that_sends_an_empty_data_frame_with_every_call_keeps_its_connection() {
    // Bun's HTTP/2 client (grpc-js under Bun: an embedder's relay) sends every call as HEADERS, DATA with the message,
    // an empty DATA that does not end the stream, and an empty DATA with END_STREAM. h2 ends a connection after 100
    // such empty frames (GOAWAY, ENHANCE_YOUR_CALM, "too_many_data_frames"): the relay's 101st call, a `commit` after
    // a turn of 88 hook events, lost its connection, and the server logged nothing. The server drops those frames
    // before h2 sees them: 300 calls on one connection, one after the other, are all answered.
    use std::io::{Read, Write};
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let path = grpc_socket(&sb);
    assert!(wait_grpc_answering(&path, Duration::from_secs(5)));
    let mut c = connect_socket(&path).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    h2_frame(&mut out, 0x4, 0, 0, &[]);
    c.write_all(&out).unwrap();
    let mut got = Vec::new();
    for i in 0..300u32 {
        let stream = 2 * i + 1;
        let mut call = Vec::new();
        let mut h = vec![0x83, 0x86]; // :method POST, :scheme http
        for (n, v) in [(":path", "/mascc.v1.Mascc/Revision"), (":authority", "localhost"), ("content-type", "application/grpc"), ("te", "trailers")] {
            h.push(0x00);
            hpack_str(&mut h, n);
            hpack_str(&mut h, v);
        }
        h2_frame(&mut call, 0x1, 0x4, stream, &h);
        h2_frame(&mut call, 0x0, 0x0, stream, &[0, 0, 0, 0, 0]); // an empty RevisionRequest
        h2_frame(&mut call, 0x0, 0x0, stream, &[]); // empty, ends nothing
        h2_frame(&mut call, 0x0, 0x1, stream, &[]); // empty, END_STREAM
        c.write_all(&call).unwrap_or_else(|e| panic!("call {}: the connection is gone: {e}", i + 1));
        let (mut data, mut ended) = (Vec::new(), false);
        while !ended {
            while got.len() >= 9 {
                let len = (usize::from(got[0]) << 16) | (usize::from(got[1]) << 8) | usize::from(got[2]);
                if got.len() < 9 + len {
                    break;
                }
                let (kind, flags, st) = (got[3], got[4], u32::from_be_bytes([got[5], got[6], got[7], got[8]]));
                assert_ne!(kind, 0x7, "GOAWAY at call {}: {:?}", i + 1, String::from_utf8_lossy(&got[17.min(9 + len)..9 + len]));
                assert_ne!(kind, 0x3, "RST_STREAM at call {}", i + 1);
                if st == stream && kind == 0x0 {
                    data.extend_from_slice(&got[9..9 + len]);
                }
                ended |= st == stream && flags & 0x1 != 0;
                got.drain(..9 + len);
                if ended {
                    break;
                }
            }
            if ended {
                break;
            }
            let mut chunk = [0u8; 8192];
            let n = c.read(&mut chunk).unwrap_or_else(|e| panic!("call {}: no answer: {e}", i + 1));
            assert!(n > 0, "call {}: the server closed the connection", i + 1);
            got.extend_from_slice(&chunk[..n]);
        }
        assert!(data.len() >= 5, "call {}: a RevisionResponse", i + 1);
        pb::RevisionResponse::decode(&data[5..]).unwrap_or_else(|e| panic!("call {}: {e}", i + 1));
    }
    drop(s);
}

#[test]
fn grpc_a_handler_that_panics_is_answered_with_an_error_and_logged() {
    // A call the server cannot finish is answered with an error that says why, and the reason goes to errors.log and
    // serve.log with the call's name (spec/grpc.md "A call the server cannot finish"); the connection and the server go
    // on. MASCC_TEST_SERVE_PANIC makes Commit's handler panic in the blocking pool, as a bug would.
    use std::io::Read;
    let sb = own_server_sandbox(RepoOptions::new());
    let mut s = Server::start_env(&sb, &[], &[(names::env::TEST_SERVE_PANIC, "Commit")]);
    let g = s.grpc();
    let t = Instant::now();
    let e = g.call(|mut c| async move { c.commit(pb::CommitRequest::default()).await }).expect_err("an error, not an answer");
    assert!(t.elapsed() < Duration::from_secs(10));
    assert_eq!((e.status, e.code()), (tonic::Code::Internal, "internal"), "{e:?}");
    assert!(e.error.message.contains("could not finish 'Commit'") && e.error.message.contains("panicked"), "{}", e.error.message);
    assert!(e.error.message.contains("MASCC_TEST_SERVE_PANIC"), "the panic's own message: {}", e.error.message);
    // The connection and the server go on.
    let r0 = g.revision();
    assert_eq!(g.revision(), r0);
    let log = sb.errors_log().expect("errors.log");
    assert!(log.lines().any(|l| l.contains("'Commit' failed") && l.contains("panicked")), "{log}");
    drop(g);
    s.terminate();
    let _ = s.child.wait();
    let mut serve_log = String::new();
    s.child.stderr.take().expect("its stderr").read_to_string(&mut serve_log).unwrap();
    assert!(serve_log.lines().any(|l| l.contains("'Commit' failed") && l.contains("panicked")), "{serve_log}");
}

#[test]
fn grpc_a_connection_that_ends_with_an_error_is_logged() {
    // A connection the HTTP/2 layer ends (here a client's protocol error: a DATA frame on stream 0) is not dropped
    // without a word: errors.log and serve.log say why (spec/grpc.md "A call the server cannot finish").
    use std::io::{Read, Write};
    let sb = own_server_sandbox(RepoOptions::new());
    let mut s = Server::start(&sb, &[]);
    let path = grpc_socket(&sb);
    let mut c = connect_socket(&path).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    h2_frame(&mut out, 0x4, 0, 0, &[]);
    h2_frame(&mut out, 0x0, 0x0, 0, b"x");
    c.write_all(&out).unwrap();
    let mut rest = Vec::new();
    let _ = c.read_to_end(&mut rest);
    let until = Instant::now() + Duration::from_secs(10);
    while !sb.errors_log().is_some_and(|l| l.contains("a connection ended with an error")) {
        assert!(Instant::now() < until, "errors.log: {:?}", sb.errors_log());
        std::thread::sleep(Duration::from_millis(20));
    }
    s.terminate();
    let _ = s.child.wait();
    let mut serve_log = String::new();
    s.child.stderr.take().expect("its stderr").read_to_string(&mut serve_log).unwrap();
    assert!(serve_log.contains("a connection ended with an error"), "{serve_log}");
}

#[test]
fn grpc_status_counts_the_open_connections() {
    // `connections` and `grpcConnections` both count the socket's open connections (two names since the JSON
    // protocol's socket was removed).
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let other = s.grpc();
    // (Start-up's own connections, closed, may still be counted for a moment.)
    let counts = |want: i64| {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let st = g.status();
            if (st.connections, st.grpc_connections) == (want, want) {
                break;
            }
            assert!(Instant::now() < until, "want connections = grpcConnections = {want}: {st:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    counts(2);
    drop(other);
    counts(1);
}

#[test]
fn grpc_the_hook_is_served_in_the_servers_environment() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    alice.start();
    bob.start();
    bob.read("src/app.py");
    alice.edit("src/app.py", "def foo(a):", "def foo(a, b):");
    let ctx = bob.read("README.md").context;
    assert!(ctx.contains("src/app.py"), "bob is warned through the server: {ctx}");
    let g = s.grpc();
    let served = g.status().hooks;
    assert!(served >= 8, "served {served} hook events");
    let calls = sb.sql("SELECT COUNT(*) AS n FROM call WHERE status = 'ok'", &[]);
    assert_eq!(calls[0]["n"], json!(3));
    // Another environment: the server declines, and the hook works on the store itself. (An identity variable,
    // MASCC_AGENT, MASCC_OWNER, MASCC_TASK, MASCC_WORKSPACE, MASCC_SYNC or MASCC_HARNESS, travels in the request
    // instead, and is served.)
    sb.set_env("LC_MESSAGES", "mascc-test");
    alice.read("README.md");
    assert_eq!(g.status().hooks, served);
    assert_eq!(sb.sql("SELECT COUNT(*) AS n FROM call WHERE status = 'ok'", &[])[0]["n"], json!(4));
    sb.unset_env("LC_MESSAGES");
    sb.set_env("MASCC_TASK", "t-1");
    alice.read("README.md");
    assert_eq!(g.status().hooks, served + 2, "an identity variable of its own: served");
    // MASCC_SERVE=off: the hook doesn't try the socket.
    sb.unset_env("MASCC_TASK");
    sb.set_env("MASCC_SERVE", "off");
    alice.read("README.md");
    assert_eq!(g.status().hooks, served + 2);
    assert_eq!(sb.sql("SELECT COUNT(*) AS n FROM call WHERE status = 'ok'", &[])[0]["n"], json!(6));
}

/// A server that accepts every connection, reads what comes and never answers: how long each client kept its
/// connection open (accept to the client's close), in order. Measured at the socket, so a slow hook process (a busy
/// machine) doesn't count, only the wait.
struct SilentServer {
    held: std::sync::Arc<std::sync::Mutex<Vec<Duration>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SilentServer {
    fn start(sock: &std::path::Path) -> SilentServer {
        use std::io::Read;
        use std::sync::atomic::Ordering;
        let l = silent_socket(sock);
        l.set_nonblocking(true).unwrap();
        let held = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (h, st) = (held.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let mut open: Vec<(std::os::unix::net::UnixStream, Instant)> = Vec::new();
            while !st.load(Ordering::SeqCst) {
                if let Ok((c, _)) = l.accept() {
                    c.set_nonblocking(true).unwrap();
                    open.push((c, Instant::now()));
                }
                open.retain_mut(|(c, t)| {
                    let mut buf = [0u8; 4096];
                    loop {
                        match c.read(&mut buf) {
                            Ok(0) => {
                                h.lock().unwrap().push(t.elapsed());
                                return false;
                            }
                            Ok(_) => continue, // the HTTP/2 preface and the first call: read, never answered
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
                            Err(_) => {
                                h.lock().unwrap().push(t.elapsed());
                                return false;
                            }
                        }
                    }
                });
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        SilentServer { held, stop, thread: Some(thread) }
    }

    fn held(&self) -> Vec<Duration> {
        self.held.lock().unwrap().clone()
    }
}

impl Drop for SilentServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// The hook's contract (spec/grpc.md "What the hook does with a server"): it waits at most 50 ms for a socket that
// doesn't answer, then works on the store itself. Each hook event's wait is measured at the socket (above), and
// bounded with slack for a busy machine (1 s; a hook that waited for the event's own answer, or for ever, would not
// pass). The 50 ms itself is mascc-stig-hooks's `CONNECT_BUDGET`, whose unit tests check that a silent socket is given
// up no earlier than it and within the same slack after it.
#[test]
fn grpc_the_hook_falls_back_within_50_ms_when_the_socket_does_not_answer() {
    let sb = own_server_sandbox(RepoOptions::new());
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    alice.start();
    let sock = grpc_socket(&sb);
    let silent = SilentServer::start(&sock);
    for _ in 0..3 {
        alice.read("README.md");
    }
    // Each call is two hook events (Pre and Post): each tried the socket once, and gave up.
    let until = Instant::now() + Duration::from_secs(10);
    while silent.held().len() < 6 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    let held = silent.held();
    assert_eq!(held.len(), 6, "one attempt per hook event: {held:?}");
    assert!(held.iter().all(|d| *d < Duration::from_secs(1)), "a hook waited too long for a silent socket: {held:?}");
    // And worked on the store: every call recorded.
    assert_eq!(sb.sql("SELECT COUNT(*) AS n FROM call WHERE status = 'ok'", &[])[0]["n"], json!(3));
    // A stale socket file (no listener): refused at once (no timer to wait on), and the hook works on the store.
    drop(silent);
    assert!(sock.exists());
    assert_eq!(connect_socket(&sock).map_err(|e| e.kind()).err(), Some(std::io::ErrorKind::ConnectionRefused));
    alice.read("README.md");
    assert_eq!(sb.sql("SELECT COUNT(*) AS n FROM call WHERE status = 'ok'", &[])[0]["n"], json!(4));
}

// A speed check, as hook_record.rs's `hook_latency_stays_within_budget` is for the hook without a server: a busy
// machine makes it fail without a regression, so it is not in the default run. Run it on a quiet machine:
// `--test serve_grpc -- --ignored hook_latency` (crates/README.md, "Tests that measure speed").
#[test]
#[ignore = "speed: run on a quiet machine with --ignored"]
fn hook_latency_with_a_server_stays_within_budget() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    alice.start();
    let served = g.status().hooks;
    let mut times: Vec<f64> = Vec::new();
    for i in 0..15 {
        let t0 = Instant::now();
        sb.hook(&json!({"hook_event_name": "PreToolUse", "session_id": "alice", "transcript_path": alice.transcript.s(), "cwd": sb.wt("a").s(),
            "tool_name": "Read", "tool_input": {"file_path": sb.wt("a").join("src").join("app.py").s()}, "tool_use_id": format!("toolu_perf_{i}")}));
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    assert_eq!(g.status().hooks, served + 15, "every event was served by the server");
    times.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let p50 = times[times.len() / 2];
    let p95 = times[(times.len() as f64 * 0.95).floor() as usize];
    println!("hook PreToolUse latency with a server (spawn + run): p50={p50:.1}ms p95={p95:.1}ms");
    assert!(p50 < 250.0, "p50 {p50}ms");
}
