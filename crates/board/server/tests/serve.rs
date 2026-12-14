//! The server end to end, in-process: the socket with the local user, the core calls, the parts not built, and TCP
//! with TLS and a token.

use mascc_board_server::client::{Client, Target};
use mascc_board_server::{serve_until, ServeOptions};
use mascc_proto::board::v1 as pb;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Server {
    _dir: tempfile::TempDir,
    home: PathBuf,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<i32>>,
}

impl Server {
    fn start(edit: impl FnOnce(&mut ServeOptions)) -> Server {
        // Short, under /tmp: the socket's path must fit in a socket address.
        let dir = tempfile::Builder::new().prefix("mbs-").tempdir_in("/tmp").unwrap();
        let home = dir.path().join("h");
        let mut o = ServeOptions::new(&home, "proj");
        edit(&mut o);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let thread = std::thread::spawn(move || serve_until(&o, Some(rx)).unwrap());
        let s = Server { _dir: dir, home, stop: Some(tx), thread: Some(thread) };
        let until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < until {
            if Client::connect(&s.target(), pb::BoardOptions::default()).is_ok() {
                return s;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the server did not answer");
    }

    fn target(&self) -> Target {
        Target::Unix(mascc_board_server::socket_path(&mascc_board_server::project_dir(&self.home, "proj")))
    }

    fn client(&self, profile: Option<&str>) -> Client {
        Client::connect(&self.target(), pb::BoardOptions { profile: profile.map(Into::into), ..Default::default() }).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            assert_eq!(t.join().unwrap(), 0);
        }
    }
}

fn note(text: &str) -> Option<pb::ItemDraft> {
    Some(pb::ItemDraft { text: text.into(), ..Default::default() })
}

#[test]
fn the_core_over_the_socket() {
    let s = Server::start(|_| {});
    let me = s.client(None);
    let fx = s.client(Some("fx"));
    assert_eq!(me.open.project, "proj");
    assert_eq!(me.open.board, "main");
    assert!(me.open.parts.iter().any(|p| p == "core"), "{:?}", me.open.parts);
    assert_eq!(me.open.tier, pb::Tier::Person as i32);
    assert_eq!(fx.open.tier, pb::Tier::Agent as i32);
    assert_eq!(fx.open.caller.as_ref().unwrap().profile, "fx");

    let start = me.open.header.clone().unwrap().cursor;
    let req = pb::PostRequest { channel: "dev".into(), item: note("hello"), ..Default::default() };
    let root = me.call(|mut c| async move { c.post(req).await }).unwrap().item.unwrap();
    assert_eq!(root.seq, 1);
    let req = pb::ReplyRequest { to_item: root.id.clone(), item: note("hi"), ..Default::default() };
    let reply = fx.call(|mut c| async move { c.reply(req).await }).unwrap().item.unwrap();
    assert_eq!(reply.thread, root.id);
    assert_eq!(reply.author.unwrap().profile, "fx");

    let req = pb::ReadRequest { scope: Some(pb::read_request::Scope::Thread(root.id.clone())), ..Default::default() };
    let read = me.call(|mut c| async move { c.read(req).await }).unwrap();
    assert_eq!(read.items.len(), 2);

    // Wait from the start sees both posts, filtered by author.
    let filter = pb::EventFilter { types: vec!["mascc.board.item.posted.v1".into()], authors: vec!["fx via ".to_string() + &me.open.caller.as_ref().unwrap().principal], ..Default::default() };
    let req = pb::WaitRequest { cursor: Some(start.clone()), filter: Some(filter), timeout_ms: Some(1000), limit: None };
    let w = me.call(|mut c| async move { c.wait(req).await }).unwrap();
    assert_eq!(w.events.len(), 1, "{w:?}");
    assert_eq!(w.events[0].subject, reply.id);
    assert!(matches!(&w.events[0].body, Some(pb::event::Body::Item(i)) if i.id == reply.id));

    // Events: started, then the replayed events.
    let req = pb::EventsRequest { cursor: Some(start), filter: None, progress_ms: Some(100), buffer: None };
    let mut stream = me.call(|mut c| async move { c.events(req).await }).unwrap();
    let mut types = vec![];
    while types.len() < 5 {
        let m = me.rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), stream.message()).await }).unwrap().unwrap().unwrap();
        types.push(match m.response.unwrap() {
            pb::events_response::Response::Started(_) => "started".to_string(),
            pb::events_response::Response::Event(e) => e.r#type,
            pb::events_response::Response::Progress(_) => "progress".to_string(),
            pb::events_response::Response::Gap(_) => "gap".to_string(),
        });
    }
    assert_eq!(types[0], "started");
    assert!(types.contains(&"mascc.board.channel.created.v1".to_string()), "{types:?}");
    assert!(types.contains(&"progress".to_string()), "an idle stream gets progress: {types:?}");

    // Labels, schemas, grants.
    let req = pb::LabelRequest { item: root.id.clone(), set: [("status".to_string(), "open".to_string())].into(), ..Default::default() };
    assert_eq!(me.call(|mut c| async move { c.label(req).await }).unwrap().item.unwrap().labels["status"], "open");
    let doc = prost_types::Struct { fields: [("type".to_string(), prost_types::Value { kind: Some(prost_types::value::Kind::StringValue("object".into())) })].into() };
    let req = pb::RegisterSchemaRequest { name: "acme.run".into(), version: 1, document: Some(doc), idempotency_key: String::new() };
    let r = me.call(|mut c| async move { c.register_schema(req.clone()).await }).unwrap();
    assert!(!r.existed);
    let req = pb::GetSchemaRequest { name: "acme.run".into(), version: None };
    assert_eq!(me.call(|mut c| async move { c.get_schema(req).await }).unwrap().schema.unwrap().version, 1);
    let principal = me.open.caller.as_ref().unwrap().principal.clone();
    let req = pb::ExplainGrantRequest { principal: principal.clone(), profile: Some("fx".into()), channel: "dev".into(), verb: "post".into() };
    let e = me.call(|mut c| async move { c.explain_grant(req).await }).unwrap();
    assert!(e.allowed);
    assert_eq!(e.decided_by, "default");
    let g = pb::Grant { principal, profile: "fx".into(), pattern: "ops".into(), verbs: vec!["read".into()], ..Default::default() };
    let req = pb::PutGrantRequest { grant: Some(g), idempotency_key: String::new() };
    let g = me.call(|mut c| async move { c.put_grant(req).await }).unwrap().grant.unwrap();
    let req = pb::PostRequest { channel: "ops".into(), item: note("no"), ..Default::default() };
    let f = fx.call(|mut c| async move { c.post(req).await }).unwrap_err();
    assert_eq!((f.code.as_str(), f.decided_by.as_deref()), ("forbidden", Some(g.id.as_str())), "{f:?}");
    let list = me.call(|mut c| async move { c.list_grants(pb::ListGrantsRequest::default()).await }).unwrap();
    assert_eq!(list.grants.len(), 1);
    let req = pb::DeleteGrantRequest { grant: g.id.clone() };
    me.call(|mut c| async move { c.delete_grant(req).await }).unwrap();
}

#[test]
fn options_boards_and_parts_not_built() {
    let s = Server::start(|_| {});
    let me = s.client(None);
    let f = Client::connect(&s.target(), pb::BoardOptions { project: Some("other".into()), ..Default::default() }).err().unwrap();
    assert_eq!((f.code.as_str(), f.reason.as_str()), ("not-found", "project"));
    for o in [pb::BoardOptions { profile: Some("Fx".into()), ..Default::default() }, pb::BoardOptions { board: Some("a/b".into()), ..Default::default() }] {
        let f = Client::connect(&s.target(), o).err().unwrap();
        assert_eq!((f.code.as_str(), f.reason.as_str()), ("invalid", "options"));
    }
    let side = Client::connect(&s.target(), pb::BoardOptions { board: Some("side".into()), ..Default::default() }).unwrap();
    assert_eq!(side.open.board, "side");
    let req = pb::CreateTaskRequest { channel: "dev".into(), task: Some(pb::TaskDraft { title: "t".into(), ..Default::default() }), ..Default::default() };
    let t = me.call(|mut c| async move { c.create_task(req).await }).unwrap().task.unwrap();
    let req = pb::ClaimTaskRequest { which: Some(pb::claim_task_request::Which::Task(t.id.clone())), ..Default::default() };
    let cl = me.call(|mut c| async move { c.claim_task(req).await }).unwrap().claim.unwrap();
    let req = pb::CompleteTaskRequest { task: t.id.clone(), claim_token: Some(cl.token), ..Default::default() };
    let done = me.call(|mut c| async move { c.complete_task(req).await }).unwrap().task.unwrap();
    assert_eq!(done.task.unwrap().state, pb::TaskState::Done as i32);
    assert!(me.call(|mut c| async move { c.inbox(pb::InboxRequest::default()).await }).is_ok(), "the inbox is built");
    // The test controls need --test.
    let mut req = tonic::Request::new(pb::OpenRequest::default());
    req.metadata_mut().insert(mascc_board_server::service::TEST_ADVANCE_MS, "10".parse().unwrap());
    let f = me.call(|mut c| async move { c.open(req).await }).unwrap_err();
    assert_eq!((f.code.as_str(), f.reason.as_str()), ("invalid", "options"));
}

#[test]
fn tcp_needs_tls_and_a_token() {
    let dir = tempfile::Builder::new().prefix("mbk-").tempdir_in("/tmp").unwrap();
    let pdir = mascc_board_server::project_dir(&dir.path().join("h"), "proj");
    std::fs::create_dir_all(&pdir).unwrap();
    let (cert, _, _) = mascc_board_server::tls::init(&pdir, &["localhost".to_string()]).unwrap();
    let tenant = mascc_identity::Project::new(mascc_identity::OrgId::new("local").unwrap(), mascc_identity::ProjectId::new("proj").unwrap());
    let (key, made) = mascc_board_server::keys::init(&pdir, &tenant).unwrap();
    assert!(made);
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let home = dir.path().join("h");
    let s = {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut o = ServeOptions::new(&home, "proj");
        o.listen = Some(mascc_proto::Address::Tcp { host: "localhost".into(), port });
        // The tokens are what is tested here: TCP callers keep the local implicit grant (§9.3; without it only stored
        // grants allow, tested in the conformance's board_tokens).
        o.tcp_implicit_grant = true;
        let thread = std::thread::spawn(move || serve_until(&o, Some(rx)).unwrap());
        Server { _dir: dir, home, stop: Some(tx), thread: Some(thread) }
    };
    let ca = std::fs::read(&cert).unwrap();
    let address = mascc_proto::Address::Tcp { host: "localhost".into(), port };
    let mint = |profile: Option<&str>| {
        let mut r = mascc_identity::TokenRequest::new(mascc_identity::Principal::person("bo").unwrap(), mascc_identity::Capabilities::all(), 600);
        if let Some(p) = profile {
            r = r.profile(mascc_identity::ProfileName::new(p).unwrap());
        }
        key.mint(&r, mascc_identity::token::now()).unwrap().token
    };
    let until = Instant::now() + Duration::from_secs(20);
    let c = loop {
        match Client::connect(&Target::Tcp { address: address.clone(), ca: Some(ca.clone()), token: mint(Some("gx")) }, pb::BoardOptions::default()) {
            Ok(c) => break c,
            Err(e) if Instant::now() < until && e.code == "unavailable" => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => panic!("{e:?}"),
        }
    };
    let who = c.open.caller.clone().unwrap();
    assert_eq!((who.principal.as_str(), who.profile.as_str()), ("bo", "gx"));
    let f = Client::connect(&Target::Tcp { address: address.clone(), ca: Some(ca.clone()), token: "mascc1.x.y.z".into() }, pb::BoardOptions::default()).err().unwrap();
    assert_eq!(f.code, "unauthenticated");

    // §9.6: a token limited to a board is the caller there and refused on every other board, existing or not, before
    // the board is looked at (so it makes none), with what decided and what to do.
    let on = |board: &str| pb::BoardOptions { board: Some(board.into()), ..Default::default() };
    let wb1 = {
        let r = mascc_identity::TokenRequest::new(mascc_identity::Principal::person("bo").unwrap(), mascc_identity::Capabilities::all(), 600).board(mascc_identity::BoardName::new("wb-1").unwrap());
        key.mint(&r, mascc_identity::token::now()).unwrap().token
    };
    let tcp = |token: &str| Target::Tcp { address: address.clone(), ca: Some(ca.clone()), token: token.into() };
    let mine = Client::connect(&tcp(&wb1), on("wb-1")).expect("its own board");
    assert_eq!(mine.open.board, "wb-1");
    mine.call(|mut s| async move { s.post(pb::PostRequest { channel: "dev".into(), item: note("on wb-1"), ..Default::default() }).await }).expect("a post on its board");
    for other in ["main", "wb-2"] {
        let f = Client::connect(&tcp(&wb1), on(other)).err().expect("another board");
        assert_eq!((f.code.as_str(), f.reason.as_str(), f.decided_by.as_deref()), ("forbidden", "board", Some("token")), "{other}: {f:?}");
        assert!(f.message.contains("wb-1") && f.next.contains("--board"), "{f:?}");
    }
    let f = Client::connect(&tcp(&wb1), pb::BoardOptions::default()).err().expect("no board named: main");
    assert_eq!(f.reason, "board");
    // wb-2 was not made by the refused Open: a token for every board finds it missing only after making it now.
    let all = Client::connect(&tcp(&mint(None)), on("wb-2")).expect("a token for every board");
    assert_eq!(all.open.board, "wb-2");
    drop((c, mine, all));
    drop(s);
}

/// §3.2: on the local socket, `BoardOptions.service` writes as one of the server's observers (`--observer`; none by
/// default) at the `observed` tier; a service the server does not name is refused.
#[test]
fn an_observer_writes_as_a_service_on_the_socket() {
    let s = Server::start(|o| o.observers = vec!["workbench".into(), "importer".into()]);
    for name in ["workbench", "importer"] {
        let c = Client::connect(&s.target(), pb::BoardOptions { service: Some(name.into()), ..Default::default() }).unwrap();
        assert_eq!(c.open.tier, pb::Tier::Observed as i32, "{name}");
        let caller = c.open.caller.clone().unwrap();
        assert_eq!((caller.principal.as_str(), caller.kind.as_str()), (name, "service"));
    }
    let e = Client::connect(&s.target(), pb::BoardOptions { service: Some("ci".into()), ..Default::default() }).err().unwrap();
    assert_eq!((e.code.as_str(), e.reason.as_str()), ("forbidden", "observer"), "{e:?}");
    let e = Client::connect(&s.target(), pb::BoardOptions { service: Some("Bad Name".into()), ..Default::default() }).err().unwrap();
    assert_eq!(e.code, "invalid", "{e:?}");
    assert!(ServeOptions::new("/h", "p").observers.is_empty(), "no service is an observer by default");
}

/// `GetItem`: any item by id, a reply too; a task with its claim.
#[test]
fn get_item_gives_any_item() {
    let s = Server::start(|_| {});
    let me = s.client(None);
    let req = pb::PostRequest { channel: "dev".into(), item: note("root"), ..Default::default() };
    let root = me.call(|mut c| async move { c.post(req).await }).unwrap().item.unwrap();
    let req = pb::ReplyRequest { to_item: root.id.clone(), item: note("a reply"), ..Default::default() };
    let reply = me.call(|mut c| async move { c.reply(req).await }).unwrap().item.unwrap();
    let req = pb::GetItemRequest { item: reply.id.clone() };
    let got = me.call(|mut c| async move { c.get_item(req).await }).unwrap();
    let item = got.item.unwrap();
    assert_eq!((item.id.as_str(), item.thread.as_str(), item.text.as_str()), (reply.id.as_str(), root.id.as_str(), "a reply"));
    assert!(!got.header.unwrap().cursor.is_empty());
    let req = pb::CreateTaskRequest { channel: "dev".into(), task: Some(pb::TaskDraft { title: "t".into(), ..Default::default() }), ..Default::default() };
    let task = me.call(|mut c| async move { c.create_task(req).await }).unwrap().task.unwrap();
    let req = pb::GetItemRequest { item: task.id.clone() };
    assert!(me.call(|mut c| async move { c.get_item(req).await }).unwrap().item.unwrap().task.is_some(), "a task with its task fields");
    let req = pb::GetItemRequest { item: "01NOPE".into() };
    let f = me.call(|mut c| async move { c.get_item(req).await }).unwrap_err();
    assert_eq!((f.code.as_str(), f.reason.as_str()), ("not-found", "item"));
}

/// `Read` with `from_start`: the oldest items first; with `after`, invalid.
#[test]
fn read_from_the_start() {
    let s = Server::start(|_| {});
    let me = s.client(None);
    let mut ids = vec![];
    for i in 0..4 {
        let req = pb::PostRequest { channel: "dev".into(), item: note(&format!("m{i}")), ..Default::default() };
        ids.push(me.call(|mut c| async move { c.post(req).await }).unwrap().item.unwrap().id);
    }
    let req = pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), limit: Some(2), from_start: true, ..Default::default() };
    let r = me.call(|mut c| async move { c.read(req).await }).unwrap();
    assert_eq!(r.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), ids[..2].to_vec());
    assert!(r.more);
    let req = pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), limit: Some(2), ..Default::default() };
    let r = me.call(|mut c| async move { c.read(req).await }).unwrap();
    assert_eq!(r.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), ids[2..].to_vec(), "without it, the newest");
    let req = pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), after: Some(ids[0].clone()), from_start: true, ..Default::default() };
    let f = me.call(|mut c| async move { c.read(req).await }).unwrap_err();
    assert_eq!((f.code.as_str(), f.reason.as_str()), ("invalid", "field"));
}

/// `Threads` pages with `before` and the answer's `next`.
#[test]
fn threads_page_with_before() {
    let s = Server::start(|_| {});
    let me = s.client(None);
    let mut ids = vec![];
    for i in 0..5 {
        let req = pb::PostRequest { channel: "dev".into(), item: note(&format!("t{i}")), ..Default::default() };
        ids.push(me.call(|mut c| async move { c.post(req).await }).unwrap().item.unwrap().id);
    }
    let mut seen = vec![];
    let mut before = None;
    loop {
        let req = pb::ThreadsRequest { channel: "dev".into(), before: before.clone(), limit: Some(2), ..Default::default() };
        let r = me.call(|mut c| async move { c.threads(req).await }).unwrap();
        seen.extend(r.threads.iter().map(|t| t.root.as_ref().unwrap().id.clone()));
        assert_eq!(r.more, !r.next.is_empty(), "{r:?}");
        if !r.more {
            break;
        }
        before = Some(r.next);
    }
    ids.reverse();
    assert_eq!(seen, ids, "every thread once, newest activity first");
}

/// `AssignTask` pinning a claimed task to another actor ends the claim: the holder gets `claim-lost` `reassigned`.
#[test]
fn assign_reassigns_a_claimed_task() {
    let s = Server::start(|_| {});
    let me = s.client(None);
    let fx = s.client(Some("fx"));
    let gx = s.client(Some("gx"));
    let req = pb::CreateTaskRequest { channel: "dev".into(), task: Some(pb::TaskDraft { title: "t".into(), ..Default::default() }), ..Default::default() };
    let task = me.call(|mut c| async move { c.create_task(req).await }).unwrap().task.unwrap();
    let req = pb::ClaimTaskRequest { which: Some(pb::claim_task_request::Which::Task(task.id.clone())), ..Default::default() };
    let token = fx.call(|mut c| async move { c.claim_task(req).await }).unwrap().claim.unwrap().token;
    let req = pb::AssignTaskRequest { task: task.id.clone(), pinned: gx.open.caller.clone(), ..Default::default() };
    let t = me.call(|mut c| async move { c.assign_task(req).await }).unwrap().task.unwrap().task.unwrap();
    assert_eq!(t.state, pb::TaskState::Open as i32);
    assert!(t.holder.is_none() && t.claim.is_none());
    let req = pb::RenewClaimRequest { task: task.id.clone(), claim_token: token, ..Default::default() };
    let f = fx.call(|mut c| async move { c.renew_claim(req).await }).unwrap_err();
    assert_eq!((f.code.as_str(), f.reason.as_str()), ("claim-lost", "reassigned"));
    let req = pb::ClaimTaskRequest { which: Some(pb::claim_task_request::Which::Task(task.id.clone())), ..Default::default() };
    assert!(gx.call(|mut c| async move { c.claim_task(req).await }).is_ok(), "the pinned actor claims it");
}

/// `PutGrant` with an id replaces that grant in one write, also with another pattern.
#[test]
fn put_grant_replaces_in_one_write() {
    let s = Server::start(|_| {});
    let me = s.client(None);
    let principal = me.open.caller.as_ref().unwrap().principal.clone();
    let g = pb::Grant { principal: principal.clone(), profile: "fx".into(), pattern: "ops".into(), verbs: vec!["read".into()], ..Default::default() };
    let req = pb::PutGrantRequest { grant: Some(g), idempotency_key: String::new() };
    let old = me.call(|mut c| async move { c.put_grant(req).await }).unwrap().grant.unwrap();
    let g = pb::Grant { id: old.id.clone(), principal, profile: "fx".into(), pattern: "qa/".into(), verbs: vec!["read".into(), "post".into()], ..Default::default() };
    let req = pb::PutGrantRequest { grant: Some(g), idempotency_key: String::new() };
    let r = me.call(|mut c| async move { c.put_grant(req).await }).unwrap();
    assert_eq!(r.header.unwrap().revision, old.revision + 1, "one write");
    let new = r.grant.unwrap();
    assert_eq!(new.pattern, "qa/");
    let list = me.call(|mut c| async move { c.list_grants(pb::ListGrantsRequest::default()).await }).unwrap();
    assert_eq!(list.grants.iter().map(|g| g.id.clone()).collect::<Vec<_>>(), vec![new.id.clone()], "the old one is gone");
    let g = pb::Grant { id: old.id, principal: "ada".into(), pattern: "x".into(), verbs: vec!["read".into()], ..Default::default() };
    let req = pb::PutGrantRequest { grant: Some(g), idempotency_key: String::new() };
    let f = me.call(|mut c| async move { c.put_grant(req).await }).unwrap_err();
    assert_eq!((f.code.as_str(), f.reason.as_str()), ("not-found", "grant"));
}

/// Two servers (two machines, as far as each knows: two homes) on one Postgres database serve one board: one log,
/// one revision counter, and a `Wait` on one returns the other's post. Skips unless MASCC_TEST_POSTGRES_URL is set.
#[cfg(feature = "postgres")]
#[test]
fn two_servers_share_a_board_on_postgres() {
    let Some(url) = mascc_kernel::postgres::testing::url() else { return };
    let schema = mascc_kernel::postgres::testing::TestSchema::new(&url);
    let db = schema.url();
    let (a, b) = (Server::start(|o| o.database = Some(db.clone())), Server::start(|o| o.database = Some(db.clone())));
    assert!(!mascc_board_server::store_path(&mascc_board_server::project_dir(&a.home, "proj")).exists(), "no SQLite store");
    let (ma, mb) = (a.client(None), b.client(None));
    let cursor = mb.open.header.clone().unwrap().cursor;
    let waiter = std::thread::spawn(move || {
        let started = Instant::now();
        let req = pb::WaitRequest { cursor: Some(cursor), filter: None, timeout_ms: Some(20_000), limit: None };
        let got = mb.call(|mut c| async move { c.wait(req).await }).unwrap();
        (got, started.elapsed(), mb)
    });
    std::thread::sleep(Duration::from_millis(200));
    let req = pb::PostRequest { channel: "dev".into(), item: note("from a"), ..Default::default() };
    let posted = ma.call(|mut c| async move { c.post(req).await }).unwrap();
    let (got, took, mb) = waiter.join().unwrap();
    assert!(!got.timed_out && took < Duration::from_secs(10), "b's Wait woke on a's post: {took:?}");
    assert!(got.events.iter().any(|e| e.subject == posted.item.as_ref().unwrap().id), "{:?}", got.events);
    let req = pb::PostRequest { channel: "dev".into(), item: note("from b"), ..Default::default() };
    let second = mb.call(|mut c| async move { c.post(req).await }).unwrap();
    assert_eq!(second.header.unwrap().revision, posted.header.unwrap().revision + 1, "one revision counter");
    assert_eq!(second.item.unwrap().seq, 2, "one channel");
    drop((ma, mb, a, b));
}
