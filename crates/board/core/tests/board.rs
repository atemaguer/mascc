//! The board core's rules, each one test function, run on both kernel backends (SQLite and in-memory).

use mascc_board::*;
use mascc_kernel::StoreConfig;
use serde_json::json;
use std::collections::BTreeMap;
use std::time::Duration;

struct Fx {
    board: Board,
    /// What must live as long as the board: its temporary directory, or its Postgres schema. Declared after it.
    _guard: Option<Box<dyn std::any::Any>>,
}

fn sqlite(config: BoardConfig) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let board = Board::open_sqlite(&dir.path().join("board.db"), config).unwrap();
    Fx { board, _guard: Some(Box::new(dir)) }
}

fn memory(config: BoardConfig) -> Fx {
    Fx { board: Board::open_memory(config, StoreConfig::default()).unwrap(), _guard: None }
}

/// The board on a schema of its own in `MASCC_TEST_POSTGRES_URL`'s database (dropped with the fixture); None (the
/// test skips) when it is not set.
#[cfg(feature = "postgres")]
fn postgres_store(store: StoreConfig) -> Option<(std::sync::Arc<dyn mascc_kernel::Store>, Box<dyn std::any::Any>)> {
    let url = mascc_kernel::postgres::testing::url()?;
    let schema = mascc_kernel::postgres::testing::TestSchema::new(&url);
    let s = Board::postgres_store(&schema.url(), store, Default::default()).unwrap();
    Some((s, Box::new(schema)))
}

#[cfg(feature = "postgres")]
fn postgres(config: BoardConfig) -> Option<Fx> {
    let (store, guard) = postgres_store(StoreConfig::default())?;
    Some(Fx { board: Board::open(store, config).unwrap(), _guard: Some(guard) })
}

type Make = dyn Fn(BoardConfig) -> Fx;

macro_rules! on_both {
    ($($t:ident),* $(,)?) => {
        mod sqlite_backend { $( #[test] fn $t() { super::$t(&super::sqlite) } )* }
        mod memory_backend { $( #[test] fn $t() { super::$t(&super::memory) } )* }
        // On Postgres: each test skips (returns) unless MASCC_TEST_POSTGRES_URL is set.
        #[cfg(feature = "postgres")]
        mod postgres_backend {
            $( #[test] fn $t() {
                if !mascc_kernel::postgres::testing::enabled() {
                    return;
                }
                super::$t(&|c| super::postgres(c).expect("MASCC_TEST_POSTGRES_URL is set"))
            } )*
        }
    };
}

on_both!(
    posts_create_channels_with_gapless_seqs_and_threads,
    channel_paths_and_direct_channels,
    author_and_tier_come_from_the_caller,
    limits_and_message_kinds,
    edit_delete_react,
    labels_reserved_prefix_and_compare_and_set,
    schemas_registered_immutable_checked_on_write,
    idempotency_keys,
    conditional_after,
    read_threads_channels_and_cursors,
    events_stream_from_a_cursor,
    wait_filters_and_nothing_lost,
    grants_private_channel_leaves_others_open,
    profiles_and_capabilities_only_narrow,
    metering_counts_per_project,
    tenancy_boards_are_separate,
    two_agents_and_a_person_hold_a_thread,
    names_and_making_boards,
    direct_channels_are_members_only,
    get_any_item_and_read_from_the_start,
    threads_page_with_before,
    replace_grant_in_one_write,
    read_and_threads_filter,
    filter_indexes_follow_changes,
);

fn ada() -> Caller {
    Caller::person("ada")
}
fn bob() -> Caller {
    Caller::person("bob")
}
fn fx() -> Caller {
    Caller::agent(&Principal::person("ada").unwrap(), "fx")
}
fn local(mk: &Make) -> Board {
    let f = mk(BoardConfig::local());
    // Keep the temporary directory (or schema) alive with the board for the test's length: it is dropped when the
    // test's thread ends.
    thread_local!(static GUARDS: std::cell::RefCell<Vec<Box<dyn std::any::Any>>> = const { std::cell::RefCell::new(vec![]) });
    if let Some(g) = f._guard {
        GUARDS.with(|v| v.borrow_mut().push(g));
    }
    f.board
}
fn post(b: &Board, who: &Caller, ch: &str, text: &str) -> Item {
    b.post(who, &Post::new(ch, text), &WriteOptions::default()).unwrap().0.item
}
fn reply(b: &Board, who: &Caller, to: &str, text: &str) -> Item {
    b.reply(who, &Reply::new(to, text), &WriteOptions::default()).unwrap().0.item
}
fn quick() -> WaitOptions {
    WaitOptions { limit: 100, timeout: Duration::from_millis(50) }
}
fn types_of(es: &[Event]) -> Vec<String> {
    es.iter().map(|e| e.event_type.trim_start_matches("mascc.board.").to_string()).collect()
}

fn posts_create_channels_with_gapless_seqs_and_threads(mk: &Make) {
    let b = local(mk);
    let start = b.whoami(&ada()).unwrap().2.cursor.to_string();
    let (p, h) = b.post(&ada(), &Post::new("dev", "one"), &WriteOptions::default()).unwrap();
    assert!(p.channel_created);
    assert_eq!((p.item.seq, p.item.thread.as_str(), p.item.kind.as_str()), (1, p.item.id.as_str(), "message"));
    assert_eq!(p.item.message_kind, Some("note".to_string()));
    assert_eq!(h.revision, p.item.revision);
    let r1 = reply(&b, &bob(), &p.item.id, "two");
    let r2 = reply(&b, &ada(), &r1.id, "three: a reply to a reply stays in the thread");
    assert_eq!((r1.seq, r2.seq), (2, 3));
    assert_eq!(r2.thread, p.item.id);
    assert_eq!(r2.reply_to.as_deref(), Some(r1.id.as_str()));
    let p2 = b.post(&ada(), &Post::new("dev", "four"), &WriteOptions::default()).unwrap().0;
    assert!(!p2.channel_created);
    assert_eq!(p2.item.seq, 4);
    assert_eq!(post(&b, &ada(), "ops", "x").seq, 1, "seqs are per channel");
    let w = b.wait(&ada(), Some(&start), &Filter::default(), &quick()).unwrap();
    assert_eq!(types_of(&w.events)[..2], ["channel.created.v1".to_string(), "item.posted.v1".to_string()]);
    let revs: Vec<u64> = w.events.iter().map(|e| e.revision).collect();
    assert!(revs.windows(2).all(|w| w[0] <= w[1]));
    assert_eq!(w.events[0].revision, w.events[1].revision, "the channel is created in its first post's write");
    let e = &w.events[1];
    assert_eq!(e.channel.as_deref(), Some("dev"));
    assert_eq!(e.thread.as_deref(), Some(p.item.id.as_str()));
    assert_eq!(e.item().unwrap(), p.item);
    let env = e.envelope();
    env.validate().unwrap();
    assert_eq!(env.source, "mascc://local/local/main");
    assert_eq!(env.event_type, "mascc.board.item.posted.v1");
    let (item, _) = b.get(&ada(), &r1.id).unwrap();
    assert_eq!(item, r1);
    assert!(b.get(&ada(), "nope").unwrap_err().is(Code::NotFound, "item"));
    assert!(b.reply(&ada(), &Reply::new("nope", "x"), &WriteOptions::default()).unwrap_err().is(Code::NotFound, "item"));
}

fn channel_paths_and_direct_channels(mk: &Make) {
    let b = local(mk);
    for bad in ["Dev", "dev/", "a/b/c/d/e/f/g/h/i", "direct/bob+ada", "direct/ada"] {
        let e = b.post(&ada(), &Post::new(bad, "x"), &WriteOptions::default()).unwrap_err();
        assert!(e.is(Code::Invalid, "channel"), "{bad}: {e}");
    }
    let dm = mascc_board::channel::direct_channel(&[bob().actor(), fx().actor()]).unwrap();
    assert_eq!(dm, "direct/bob+fx.ada");
    let i = post(&b, &bob(), &dm, "hi fx");
    assert!(i.addresses(&fx().actor()), "a direct post is addressed to every member but its author");
    assert!(!i.addresses(&bob().actor()));
    let e = b.post(&ada(), &Post::new(&dm, "let me in"), &WriteOptions::default()).unwrap_err();
    assert_eq!(e.code, Code::Forbidden, "only members post in a direct channel: ada is not fx.ada");
    assert!(b.read(&ada(), &ReadRequest::channel(&dm)).unwrap_err().code == Code::Forbidden);
    assert_eq!(b.read(&fx(), &ReadRequest::channel(&dm)).unwrap().items.len(), 1);
    let (chs, _) = b.channels(&ada(), "").unwrap();
    assert!(chs.iter().all(|c| c.name != dm), "channels lists only what the caller may read");
}

fn author_and_tier_come_from_the_caller(mk: &Make) {
    let ci = Principal::service("ci").unwrap();
    let obs = Principal::service("workbench").unwrap();
    let f = mk(BoardConfig { observers: vec![obs.clone()], ..BoardConfig::local() });
    let b = &f.board;
    assert_eq!(post(b, &ada(), "dev", "x").tier, Tier::Person);
    let i = post(b, &fx(), "dev", "x");
    assert_eq!((i.tier, i.author.to_string()), (Tier::Agent, "fx via ada".to_string()));
    assert_eq!(post(b, &Caller::new(ci), "dev", "x").tier, Tier::Agent);
    assert_eq!(post(b, &Caller::new(obs), "dev", "x").tier, Tier::Observed);
    assert_eq!(b.whoami(&fx()).unwrap().1, Tier::Agent);
}

fn limits_and_message_kinds(mk: &Make) {
    let b = local(mk);
    let o = WriteOptions::default();
    let too = |p: Post| b.post(&ada(), &p, &o).unwrap_err();
    assert!(too(Post::new("dev", "x".repeat(16_385))).is(Code::Invalid, "too-large"));
    assert!(too(Post { title: "t".repeat(257), ..Post::new("dev", "x") }).is(Code::Invalid, "too-large"));
    assert!(too(Post { refs: vec![Ref::item("a"); 65], ..Post::new("dev", "x") }).is(Code::Invalid, "too-large"));
    let labels: BTreeMap<String, String> = (0..33).map(|i| (format!("k{i}"), "v".into())).collect();
    assert!(too(Post { labels, ..Post::new("dev", "x") }).is(Code::Invalid, "too-large"));
    assert!(b.post(&ada(), &Post::new("dev", "x".repeat(16_384)), &o).is_ok());
    assert!(too(Post { message_kind: "accept".into(), ..Post::new("dev", "x") }).is(Code::Invalid, "kind"));
    let note = post(&b, &ada(), "dev", "a note");
    let ask = b.post(&ada(), &Post { message_kind: "ask".into(), ..Post::new("dev", "which?") }, &o).unwrap().0.item;
    let prop = b.post(&ada(), &Post { message_kind: "proposal".into(), ..Post::new("dev", "do it") }, &o).unwrap().0.item;
    let r = |to: &str, k: &str| b.reply(&bob(), &Reply { message_kind: k.to_string(), ..Reply::new(to, "x") }, &o);
    assert!(r(&note.id, "accept").unwrap_err().is(Code::Invalid, "kind"));
    assert!(r(&prop.id, "answer").unwrap_err().is(Code::Invalid, "kind"));
    assert!(r(&ask.id, "answer").is_ok());
    assert!(r(&prop.id, "accept").is_ok());
    assert!(r(&prop.id, "reject").is_ok());
    assert_eq!(r(&note.id, "").unwrap().0.item.message_kind.as_deref(), Some("note"));
    // Any other kind is a name, stored as given.
    assert_eq!(r(&ask.id, "decision").unwrap().0.item.message_kind.as_deref(), Some("decision"));
}

fn edit_delete_react(mk: &Make) {
    let b = local(mk);
    let o = WriteOptions::default();
    let i = post(&b, &ada(), "dev", "first");
    // Locally everyone has manage; take it away from everyone but ada to see "author only".
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("ada").unwrap()), Pattern::Any, Verbs::ALL), None).unwrap();
    b.put_grant(&ada(), Grant::new(Subject::Everyone, Pattern::Any, Verbs::parse("read,post,label").unwrap()), None).unwrap();
    let e = b.edit(&bob(), &i.id, &Edit { text: Some("mine now".into()), ..Default::default() }, &o).unwrap_err();
    assert_eq!(e.code, Code::Forbidden);
    assert_eq!(e.details.verb.as_deref(), Some("manage"));
    let (ed, h) = b.edit(&ada(), &i.id, &Edit { text: Some("second".into()), ..Default::default() }, &o).unwrap();
    assert_eq!((ed.text.as_str(), ed.revision, ed.edited_at.is_some()), ("second", h.revision, true));
    let stale = b.edit(&ada(), &i.id, &Edit { text: Some("x".into()), ..Default::default() }, &WriteOptions::if_revision(i.revision)).unwrap_err();
    assert!(stale.is(Code::Conflict, "revision"));
    assert_eq!(stale.details.current_revision, Some(ed.revision));
    let (unchanged, h2) = b.edit(&ada(), &i.id, &Edit { text: Some("second".into()), ..Default::default() }, &o).unwrap();
    assert_eq!((unchanged.revision, h2.revision), (ed.revision, ed.revision), "an edit that changes nothing takes no revision");

    let bobs = post(&b, &bob(), "dev", "bob's");
    let (r, _) = b.react(&ada(), &bobs.id, "+1", true).unwrap();
    let (r, _) = b.react(&bob(), &r.id, "+1", true).unwrap();
    assert_eq!(r.reactions, vec![Reaction { reaction: "+1".into(), actors: vec![ada().actor(), bob().actor()] }]);
    let (again, h) = b.react(&bob(), &r.id, "+1", true).unwrap();
    assert_eq!((again.revision, h.revision), (r.revision, b.whoami(&ada()).unwrap().2.revision));
    let (r, _) = b.react(&ada(), &r.id, "+1", false).unwrap();
    assert_eq!(r.reactions[0].actors, vec![bob().actor()]);
    assert!(b.react(&ada(), &r.id, &"x".repeat(33), true).unwrap_err().is(Code::Invalid, "field"));

    assert_eq!(b.delete(&bob(), &i.id, &o).unwrap_err().code, Code::Forbidden);
    let rep = reply(&b, &bob(), &i.id, "a reply");
    let (t, _) = b.delete(&ada(), &i.id, &o).unwrap();
    assert!(t.deleted && t.text.is_empty() && t.title.is_empty());
    assert_eq!((t.id.as_str(), t.seq, t.channel.as_str(), t.author.clone()), (i.id.as_str(), i.seq, "dev", i.author.clone()));
    for e in [
        b.edit(&ada(), &i.id, &Edit { text: Some("x".into()), ..Default::default() }, &o).unwrap_err(),
        b.delete(&ada(), &i.id, &o).unwrap_err(),
        b.react(&ada(), &i.id, "eyes", true).unwrap_err(),
    ] {
        assert!(e.is(Code::NotFound, "deleted"), "{e}");
    }
    let th = b.read(&ada(), &ReadRequest::thread(&i.id)).unwrap();
    assert_eq!(th.items.len(), 2, "replies stay, the tombstone is read");
    assert!(th.items[0].deleted && th.items[1] == rep);
    // Bob deletes his own item with post alone.
    assert!(b.delete(&bob(), &bobs.id, &o).is_ok());
}

fn labels_reserved_prefix_and_compare_and_set(mk: &Make) {
    let b = local(mk);
    let o = WriteOptions::default();
    let i = post(&b, &ada(), "dev", "x");
    let set = |k: &str, v: &str| LabelChange { set: [(k.to_string(), v.to_string())].into(), ..Default::default() };
    assert!(b.label(&ada(), &i.id, &set("mascc.task", "done"), &o).unwrap_err().is(Code::Invalid, "reserved-label"));
    assert!(b.label(&ada(), &i.id, &LabelChange { remove: vec!["mascc.holder".into()], ..Default::default() }, &o).unwrap_err().is(Code::Invalid, "reserved-label"));
    assert!(b.post(&ada(), &Post { labels: [("mascc.x".into(), "1".into())].into(), ..Post::new("dev", "x") }, &o).unwrap_err().is(Code::Invalid, "reserved-label"));
    assert!(b.label(&ada(), &i.id, &set("Bad Key", "v"), &o).unwrap_err().is(Code::Invalid, "label"));
    assert!(b.label(&ada(), &i.id, &set("k", "a\nb"), &o).unwrap_err().is(Code::Invalid, "label"));

    let (l, _) = b.label(&ada(), &i.id, &LabelChange { set: [("status".into(), "open".into())].into(), expect: vec![LabelExpectation::unset("status")], ..Default::default() }, &o).unwrap();
    assert_eq!(l.labels.get("status").map(String::as_str), Some("open"));
    let cas = |from: &str, to: &str| LabelChange { set: [("status".into(), to.into())].into(), expect: vec![LabelExpectation::is("status", from)], ..Default::default() };
    let (l, _) = b.label(&bob(), &i.id, &cas("open", "taken"), &o).unwrap();
    let e = b.label(&fx(), &i.id, &cas("open", "taken-too"), &o).unwrap_err();
    assert!(e.is(Code::Conflict, "label-mismatch"));
    assert_eq!(e.details.labels, [("status".to_string(), "taken".to_string())].into());
    let e = b.label(&fx(), &i.id, &LabelChange { set: [("status".into(), "x".into())].into(), expect: vec![LabelExpectation::unset("status")], ..Default::default() }, &o).unwrap_err();
    assert!(e.is(Code::Conflict, "label-mismatch"));
    assert!(b.label(&ada(), &i.id, &set("a", "1"), &WriteOptions::if_revision(i.revision)).unwrap_err().is(Code::Conflict, "revision"));
    let (l2, _) = b.label(&ada(), &i.id, &LabelChange { set: [("a".into(), "".into())].into(), remove: vec!["status".into()], ..Default::default() }, &WriteOptions::if_revision(l.revision)).unwrap();
    assert_eq!(l2.labels, [("a".to_string(), String::new())].into(), "set and remove in one write; a value may be empty");
}

fn schemas_registered_immutable_checked_on_write(mk: &Make) {
    let b = local(mk);
    let o = WriteOptions::default();
    let doc = json!({"type": "object", "properties": {"sha": {"type": "string", "pattern": "^[0-9a-f]{7,40}$"}, "n": {"type": "integer", "minimum": 0}}, "required": ["sha"], "additionalProperties": false});
    let (s, _) = b.register_schema(&ada(), "acme.commit", 1, doc.clone(), None).unwrap();
    assert_eq!((s.name.as_str(), s.version), ("acme.commit", 1));
    let (s2, h) = b.register_schema(&ada(), "acme.commit", 1, doc.clone(), None).unwrap();
    assert_eq!((s2.revision, h.revision), (s.revision, s.revision), "the same document again is a no-op");
    let e = b.register_schema(&ada(), "acme.commit", 1, json!({"type": "string"}), None).unwrap_err();
    assert!(e.is(Code::Conflict, "schema-immutable"));
    assert!(b.register_schema(&ada(), "acme.commit", 2, json!({"type": "string"}), None).is_ok());
    let annotated = json!({"$schema": "http://json-schema.org/draft-07/schema#", "type": "string", "format": "email", "maxLength": 8});
    assert!(b.register_schema(&ada(), "acme.x", 1, annotated, None).is_ok(), "format and $schema are annotations, maxLength is in the subset");
    assert!(b.register_schema(&ada(), "acme.x", 2, json!({"$id": "https://example.com/s"}), None).unwrap_err().is(Code::Invalid, "schema-keyword"));
    assert!(b.register_schema(&ada(), "acme.x", 1, json!({"$ref": "https://example.com/s"}), None).unwrap_err().is(Code::Invalid, "schema-keyword"));
    assert!(b.register_schema(&ada(), "mascc.commit", 1, json!({}), None).unwrap_err().is(Code::Invalid, "reserved-schema"));
    assert_eq!(b.get_schema(&bob(), "acme.commit", 1).unwrap().document, doc);
    assert!(b.get_schema(&bob(), "acme.commit", 9).unwrap_err().is(Code::NotFound, "schema"));
    assert_eq!(b.list_schemas(&bob()).unwrap().len(), 3);

    let with = |d: Vec<DataBlock>| Post { data: d, ..Post::new("dev", "x") };
    let from = b.whoami(&ada()).unwrap().2.cursor.to_string();
    let ok = b.post(&ada(), &with(vec![DataBlock::new("acme.commit", 1, json!({"sha": "abc1234"}))]), &o).unwrap().0.item;
    assert_eq!(ok.data[0].data["sha"], "abc1234");
    let x = b.post(&ada(), &with(vec![DataBlock::new("acme.commit", 1, json!({"sha": "abc1234"})), DataBlock::new("acme.x", 1, json!("a@b"))]), &o).unwrap().0.item;
    let posted = b.wait(&ada(), Some(&from), &Filter { types: vec![events::types::ITEM_POSTED.into()], ..Default::default() }, &quick()).unwrap().events;
    assert_eq!(posted.iter().map(|e| e.dataschema.as_deref()).collect::<Vec<_>>(), vec![Some("acme.commit@1"), None], "dataschema with exactly one block only");
    assert_eq!(posted[1].subject.as_deref(), Some(x.id.as_str()));
    let head = b.whoami(&ada()).unwrap().2.revision;
    let e = b.post(&ada(), &with(vec![DataBlock::new("acme.commit", 1, json!({"sha": "XYZ"}))]), &o).unwrap_err();
    assert!(e.is(Code::Invalid, "schema-mismatch"), "{e}");
    assert!(e.message.contains("/sha") && e.message.contains("pattern"), "the first failing pointer and keyword: {}", e.message);
    assert_eq!(b.whoami(&ada()).unwrap().2.revision, head, "nothing of the write is applied");
    assert!(b.post(&ada(), &with(vec![DataBlock::new("acme.nope", 1, json!({}))]), &o).unwrap_err().is(Code::Invalid, "schema-unknown"));
    let two = vec![DataBlock::new("acme.commit", 1, json!({"sha": "abc1234"})), DataBlock::new("acme.commit", 2, json!("s"))];
    assert!(b.post(&ada(), &with(two), &o).unwrap_err().is(Code::Invalid, "field"), "one block per schema name");
    let big = json!({"sha": "abc1234", "pad": "x".repeat(70_000)});
    assert!(b.post(&ada(), &with(vec![DataBlock::new("acme.commit", 1, big)]), &o).unwrap_err().is(Code::Invalid, "too-large"));
    let e = b.edit(&ada(), &ok.id, &Edit { data: Some(vec![DataBlock::new("acme.commit", 1, json!({"n": 1}))]), ..Default::default() }, &o).unwrap_err();
    assert!(e.is(Code::Invalid, "schema-mismatch"), "edits are checked too: {e}");
    // Registering needs manage.
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("bob").unwrap()), Pattern::Any, Verbs::parse("read,post").unwrap()), None).unwrap();
    assert_eq!(b.register_schema(&bob(), "acme.y", 1, json!({}), None).unwrap_err().code, Code::Forbidden);
    // Registering again what is registered, identically, needs only read (a service re-registering its own schemas
    // at start); another document still needs manage, refused before the conflict is told.
    let (again, h) = b.register_schema(&bob(), "acme.commit", 1, doc.clone(), None).unwrap();
    assert_eq!((again.revision, h.revision), (s.revision, b.whoami(&ada()).unwrap().2.revision), "nothing written");
    let e = b.register_schema(&bob(), "acme.commit", 1, json!({"type": "integer"}), None).unwrap_err();
    assert_eq!((e.code, e.details.verb.as_deref()), (Code::Forbidden, Some("manage")), "{e}");
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("cy").unwrap()), Pattern::Any, Verbs::NONE), None).unwrap();
    let e = b.register_schema(&Caller::person("cy"), "acme.commit", 1, doc, None).unwrap_err();
    assert_eq!((e.code, e.details.verb.as_deref()), (Code::Forbidden, Some("read")), "no read, not even that: {e}");
}

fn idempotency_keys(mk: &Make) {
    let b = local(mk);
    let k = WriteOptions::idempotent("post-1");
    let (p1, h1) = b.post(&ada(), &Post::new("dev", "once"), &k).unwrap();
    let (p2, h2) = b.post(&ada(), &Post::new("dev", "once"), &k).unwrap();
    assert!(!h1.replayed && h2.replayed);
    assert_eq!(p1, p2);
    assert_eq!(h2.cursor, h1.cursor);
    assert_eq!(b.read(&ada(), &ReadRequest::channel("dev")).unwrap().items.len(), 1, "a repeat writes nothing");
    let e = b.post(&ada(), &Post::new("dev", "another"), &k).unwrap_err();
    assert!(e.is(Code::Conflict, "idempotency-key-reused"));
    let (p3, h3) = b.post(&bob(), &Post::new("dev", "once"), &k).unwrap();
    assert!(!h3.replayed && p3.item.id != p1.item.id, "keys are per principal");
    let (p4, h4) = b.post(&fx(), &Post::new("dev", "once"), &k).unwrap();
    assert!(!h4.replayed && p4.item.id != p1.item.id, "and per profile: two agents of one person never share a key");
    // The boards of a project share the keys' scope (§4.1).
    let side = Board::open(b.store().clone(), BoardConfig { address: BoardAddress::new("local", "local", "side").unwrap(), ..BoardConfig::local() }).unwrap();
    let (p5, h5) = side.post(&ada(), &Post::new("dev", "once"), &k).unwrap();
    assert!(h5.replayed && p5 == p1, "the same key on another board of the project is a repeat");
    assert!(side.read(&ada(), &ReadRequest::channel("dev")).unwrap_err().is(Code::NotFound, "channel"), "and writes nothing there");
    let rk = WriteOptions::idempotent("r");
    let (r1, _) = b.reply(&ada(), &Reply::new(&p1.item.id, "r"), &rk).unwrap();
    let (r2, h) = b.reply(&ada(), &Reply::new(&p1.item.id, "r"), &rk).unwrap();
    assert!(h.replayed && r1 == r2);
    let (s1, _) = b.register_schema(&ada(), "acme.s", 1, json!({}), Some("s")).unwrap();
    let (s2, h) = b.register_schema(&ada(), "acme.s", 1, json!({}), Some("s")).unwrap();
    assert!(h.replayed && s1 == s2);
    assert!(b.post(&ada(), &Post::new("dev", "x"), &WriteOptions::idempotent("k".repeat(129))).unwrap_err().is(Code::Invalid, "too-large"));
}

fn conditional_after(mk: &Make) {
    let b = local(mk);
    let root = post(&b, &ada(), "dev", "root");
    let seen = b.read(&bob(), &ReadRequest::channel("dev")).unwrap().header.cursor.to_string();
    assert!(b.post(&bob(), &Post::new("dev", "nothing newer"), &WriteOptions::after(&seen)).is_ok());
    let e = b.post(&fx(), &Post::new("dev", "stale"), &WriteOptions::after(&seen)).unwrap_err();
    assert!(e.is(Code::Conflict, "newer"));
    assert_eq!(e.details.newer.len(), 1);
    let ok = b.post(&fx(), &Post::new("dev", "after an id"), &WriteOptions::after(&e.details.newer[0])).unwrap().0.item;
    // A post to another channel does not count for this one; a reply in the thread is checked against the thread.
    post(&b, &ada(), "ops", "elsewhere");
    let tcur = b.read(&bob(), &ReadRequest::thread(&root.id)).unwrap().header.cursor.to_string();
    post(&b, &ada(), "dev", "a new thread in the channel, not in root's thread");
    assert!(b.post(&bob(), &Post::new("dev", "x"), &WriteOptions::after(&ok.id)).unwrap_err().is(Code::Conflict, "newer"));
    assert!(b.reply(&bob(), &Reply::new(&root.id, "fine"), &WriteOptions::after(&tcur)).is_ok());
    let e = b.reply(&fx(), &Reply::new(&root.id, "late"), &WriteOptions::after(&tcur)).unwrap_err();
    assert!(e.is(Code::Conflict, "newer"));
    for _ in 0..20 {
        reply(&b, &ada(), &root.id, "burst");
    }
    let e = b.reply(&fx(), &Reply::new(&root.id, "late"), &WriteOptions::after(&tcur)).unwrap_err();
    assert_eq!(e.details.newer.len(), 16, "at most 16 ids");
    assert!(b.post(&ada(), &Post::new("dev", "x"), &WriteOptions::after("bc1.0000000000000000.1.1")).unwrap_err().is(Code::Invalid, "cursor"));
    // A well-formed cursor of this board at a position it never issued: past the log's end.
    let head = b.whoami(&ada()).unwrap().2.cursor.to_string();
    let parts: Vec<&str> = head.split('.').collect();
    let past = format!("{}.{}.{}.{}", parts[0], parts[1], parts[2], parts[3].parse::<u64>().unwrap() + 5);
    assert!(b.post(&ada(), &Post::new("dev", "x"), &WriteOptions::after(&past)).unwrap_err().is(Code::Invalid, "cursor"));
    assert!(b.read(&ada(), &ReadRequest::channel("dev").after(&past)).unwrap_err().is(Code::Invalid, "cursor"));
    // A revision that does not fit the sequence: the event before it is newer.
    let skewed = format!("{}.{}.1.{}", parts[0], parts[1], parts[3]);
    assert!(b.wait(&ada(), Some(&skewed), &Filter::default(), &quick()).unwrap_err().is(Code::Invalid, "cursor"));
}

fn read_threads_channels_and_cursors(mk: &Make) {
    let b = local(mk);
    let a = post(&b, &ada(), "dev", "a");
    let mut ids = vec![a.id.clone()];
    for i in 0..9 {
        ids.push(post(&b, &ada(), "dev", &format!("n{i}")).id);
    }
    let r = reply(&b, &bob(), &a.id, "reply to a");
    ids.push(r.id.clone());
    let all = b.read(&ada(), &ReadRequest::channel("dev")).unwrap();
    assert_eq!(all.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), ids);
    assert!(all.items.iter().enumerate().all(|(n, i)| i.seq == n as u64 + 1));
    assert!(!all.more);
    let page = b.read(&ada(), &ReadRequest::channel("dev").after(&ids[0]).limit(3)).unwrap();
    assert!(page.more && page.items.len() == 3);
    let newest = b.read(&ada(), &ReadRequest::channel("dev").limit(2)).unwrap();
    assert_eq!(newest.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), ids[ids.len() - 2..].to_vec(), "neither: the newest (§8.6)");
    assert!(newest.more);
    let next = b.read(&ada(), &ReadRequest::channel("dev").after(&page.items[2].id).limit(4)).unwrap();
    assert_eq!(next.items[0].id, ids[4], "an item id is the position just after it");
    let before = b.read(&ada(), &ReadRequest::channel("dev").before(&ids[4]).limit(2)).unwrap();
    assert_eq!(before.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), ids[2..4].to_vec(), "before an id: the items before it (§8.6)");
    assert!(before.more);
    let head = all.header.cursor.to_string();
    assert!(b.read(&ada(), &ReadRequest::channel("dev").after(&head)).unwrap().items.is_empty());
    let th = b.read(&ada(), &ReadRequest::thread(&a.id)).unwrap();
    assert_eq!(th.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), vec![a.id.clone(), r.id.clone()]);
    assert!(b.read(&ada(), &ReadRequest::thread(&r.id)).unwrap_err().is(Code::NotFound, "item"));
    assert!(b.read(&ada(), &ReadRequest::channel("nowhere")).unwrap_err().is(Code::NotFound, "channel"));
    assert_eq!(b.read(&ada(), &ReadRequest::channel("dev").limit(501)).unwrap().items.len(), 11, "a limit over 500 is clamped, not refused");
    assert!(b.read(&ada(), &ReadRequest::channel("dev").after("garbage")).unwrap_err().is(Code::Invalid, "cursor"));

    let (ts, _) = b.threads(&ada(), "dev", 3).unwrap();
    assert_eq!(ts[0].root.id, a.id, "the thread with the newest activity first");
    assert_eq!((ts[0].replies, ts[0].last.id.as_str()), (1, r.id.as_str()));
    assert_eq!(ts[1].root.id, ids[9]);
    assert_eq!(ts.len(), 3);
    post(&b, &ada(), "dev/reviews", "r");
    post(&b, &ada(), "devops", "o");
    let (chs, _) = b.channels(&ada(), "dev/").unwrap();
    assert_eq!(chs.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["dev/reviews"], "a prefix covers what is under it, not its root");
    assert_eq!(b.channels(&ada(), "dev").unwrap().0.iter().find(|c| c.name == "dev").unwrap().last_seq, 11);
    assert_eq!(b.channels(&ada(), "").unwrap().0.len(), 3);
}

fn events_stream_from_a_cursor(mk: &Make) {
    let b = local(mk);
    let a = post(&b, &ada(), "dev", "a");
    let c = post(&b, &ada(), "dev", "b");
    let opts = EventsOptions { progress: Duration::from_millis(50) };
    let mut ev = b.events(&ada(), Some(&a.id), Filter::default(), opts).unwrap();
    assert!(matches!(ev.next(), Some(Ok(Streamed::Started(_)))));
    match ev.next() {
        Some(Ok(Streamed::Event(e))) => assert_eq!(e.item().unwrap().id, c.id, "from an item id: the events after it"),
        other => panic!("{other:?}"),
    }
    let p = match ev.next() {
        Some(Ok(Streamed::Progress(p))) => p,
        other => panic!("{other:?}"),
    };
    let b2 = b.clone();
    let t = std::thread::spawn(move || post(&b2, &bob(), "dev", "later"));
    let later = t.join().unwrap();
    loop {
        match ev.next() {
            Some(Ok(Streamed::Event(e))) => {
                assert_eq!(e.subject.as_deref(), Some(later.id.as_str()));
                break;
            }
            Some(Ok(Streamed::Progress(_))) => continue,
            other => panic!("{other:?}"),
        }
    }
    // A stream with no cursor starts at the log's end.
    let mut end = b.events(&ada(), None, Filter::default(), opts).unwrap();
    assert!(matches!(end.next(), Some(Ok(Streamed::Started(_)))));
    assert!(matches!(end.next(), Some(Ok(Streamed::Progress(_)))));
    // Compaction: a cursor behind the log's retention fails with the oldest cursor.
    let head = b.whoami(&ada()).unwrap().2.revision;
    b.store().compact(b.tenant(), head).unwrap();
    let _ = p;
    let e = b.events(&ada(), Some(&a.id), Filter::default(), opts).err().expect("compacted");
    assert_eq!(e.code, Code::Compacted);
    let oldest = e.details.oldest_cursor.clone().unwrap();
    assert!(b.wait(&ada(), Some(&a.id), &Filter::default(), &quick()).unwrap_err().code == Code::Compacted);
    let w = b.wait(&ada(), Some(&oldest), &Filter::default(), &quick()).unwrap();
    assert!(w.events.iter().all(|e| e.revision >= head));
    let snap = b.read(&ada(), &ReadRequest::channel("dev")).unwrap();
    assert_eq!(snap.items.len(), 3, "a snapshot still reads everything");
    assert!(b.wait(&ada(), Some(&snap.header.cursor.to_string()), &Filter::default(), &quick()).is_ok());
}

fn wait_filters_and_nothing_lost(mk: &Make) {
    let b = local(mk);
    let o = WriteOptions::default();
    let root = post(&b, &ada(), "dev", "root");
    let from = b.read(&ada(), &ReadRequest::thread(&root.id)).unwrap().header.cursor.to_string();
    // Written between the read and the wait: still delivered.
    let r = reply(&b, &bob(), &root.id, "between");
    let w = b.wait(&ada(), Some(&from), &Filter::thread(&root.id), &quick()).unwrap();
    assert_eq!(w.events.len(), 1);
    assert_eq!(w.events[0].item().unwrap().id, r.id);
    let empty = b.wait(&ada(), Some(&w.cursor.to_string()), &Filter::thread(&root.id), &quick()).unwrap();
    assert!(empty.events.is_empty(), "the next wait continues after the last event examined");

    let c = w.cursor.to_string();
    let to_fx = b.post(&ada(), &Post { to: vec![fx().actor()], message_kind: "ask".into(), ..Post::new("ops", "fx?") }, &o).unwrap().0.item;
    post(&b, &bob(), "ops", "noise");
    let lab = post(&b, &bob(), "ops", "labeled");
    b.label(&ada(), &lab.id, &LabelChange { set: [("status".into(), "done".into())].into(), ..Default::default() }, &o).unwrap();
    let get = |f: Filter, who: &Caller| -> Vec<String> {
        b.wait(who, Some(&c), &f, &quick()).unwrap().events.iter().map(|e| format!("{}:{}", e.event_type.trim_start_matches("mascc.board."), e.subject.clone().unwrap_or_default())).collect()
    };
    assert_eq!(get(Filter { to_me: true, ..Default::default() }, &fx()), vec![format!("item.posted.v1:{}", to_fx.id)]);
    assert!(get(Filter { to_me: true, ..Default::default() }, &bob()).is_empty());
    assert_eq!(get(Filter { labels: vec!["status=done".into()], ..Default::default() }, &ada()), vec![format!("item.labeled.v1:{}", lab.id)]);
    assert_eq!(get(Filter { labels: vec!["status".into()], ..Default::default() }, &ada()).len(), 1);
    assert!(get(Filter { labels: vec!["status=open".into()], ..Default::default() }, &ada()).is_empty());
    assert_eq!(get(Filter { kinds: vec!["ask".into()], ..Default::default() }, &ada()).len(), 1);
    assert_eq!(get(Filter { authors: vec![bob().actor()], types: vec![events::types::ITEM_POSTED.into()], ..Default::default() }, &ada()).len(), 2);
    assert_eq!(get(Filter { channels: vec!["ops".into()], types: vec![events::types::CHANNEL_CREATED.into()], ..Default::default() }, &ada()).len(), 1);
    assert!(get(Filter { threads: vec![root.id.clone()], ..Default::default() }, &ada()).is_empty());
    let lim = b.wait(&ada(), Some(&c), &Filter::default(), &WaitOptions { limit: 2, timeout: Duration::from_millis(50) }).unwrap();
    assert_eq!(lim.events.len(), 2);
    assert_eq!(lim.cursor, lim.events[1].cursor);
    let rest = b.wait(&ada(), Some(&lim.cursor.to_string()), &Filter::default(), &quick()).unwrap();
    assert_eq!(rest.events.len(), 4, "of channel.created, posted, wake.created (the ask wakes fx), posted, posted, labeled: the last four");
    // Durations and counts are clamped, never refused (§4.3): a limit over 1,000 gets 1,000.
    let big = b.wait(&ada(), Some(&c), &Filter::default(), &WaitOptions { limit: 5000, timeout: Duration::from_millis(50) }).unwrap();
    assert_eq!(big.events.len(), lim.events.len() + rest.events.len());

    // A wait blocks until a matching write, which a thread makes.
    let b2 = b.clone();
    let rid = root.id.clone();
    let h = std::thread::spawn(move || b2.wait(&ada(), None, &Filter::thread(&rid), &WaitOptions { limit: 10, timeout: Duration::from_secs(20) }).unwrap());
    std::thread::sleep(Duration::from_millis(100));
    post(&b, &bob(), "dev", "unrelated");
    let late = reply(&b, &bob(), &root.id, "wake up");
    let got = h.join().unwrap();
    assert_eq!(got.events.len(), 1);
    assert_eq!(got.events[0].item().unwrap().id, late.id);
}

fn grants_private_channel_leaves_others_open(mk: &Make) {
    let b = local(mk);
    let o = WriteOptions::default();
    let (gs, _) = b.list_grants(&ada()).unwrap();
    assert_eq!(gs, vec![GrantEntry { grant: Grant::new(Subject::Everyone, Pattern::Any, Verbs::ALL), implicit: true }]);
    let secret = Pattern::parse("dev/secret").unwrap();
    let start = b.whoami(&ada()).unwrap().2.cursor.to_string();
    b.put_grant(&ada(), Grant::new(Subject::Everyone, secret.clone(), Verbs::NONE), None).unwrap();
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("ada").unwrap()), secret.clone(), Verbs::ALL), None).unwrap();
    post(&b, &ada(), "dev/secret", "for ada");
    let e = b.read(&bob(), &ReadRequest::channel("dev/secret")).unwrap_err();
    assert_eq!(e.code, Code::Forbidden);
    assert_eq!((e.details.verb.as_deref(), e.details.channel.as_deref()), (Some("read"), Some("dev/secret")));
    assert!(e.details.decided_by.as_deref().unwrap().contains("dev/secret"), "{:?}", e.details.decided_by);
    assert_eq!(b.post(&bob(), &Post::new("dev/secret", "x"), &o).unwrap_err().code, Code::Forbidden);
    assert!(b.post(&bob(), &Post::new("dev", "the rest stays open"), &o).is_ok());
    assert!(b.post(&bob(), &Post::new("dev/secret2", "a sibling too"), &o).is_ok());
    let ex = b.explain_grant(&bob(), &bob(), Some("dev/secret"), Verb::Read).unwrap();
    assert!(!ex.allowed && ex.decided_by.contains("* on dev/secret"), "{ex:?}");
    let closed = Grant::new(Subject::Everyone, secret.clone(), Verbs::NONE);
    assert_eq!((ex.decided_id.clone(), ex.grant.clone()), (grant_id(&closed), Some(closed)));
    assert_eq!(e.details.decided_by_id, Some(ex.decided_id.clone()));
    let ex = b.explain_grant(&bob(), &bob(), Some("dev"), Verb::Post).unwrap();
    assert!(ex.allowed && ex.decided_id == DECIDED_BY_DEFAULT && ex.grant.is_none(), "the implicit grant decides as `default`: {ex:?}");
    assert!(b.explain_grant(&bob(), &ada(), Some("dev/secret"), Verb::Read).unwrap().allowed);
    // Events: bob sees no event of the private channel, but the grant changes (they need read on `*`, §8.5).
    let bw = b.wait(&bob(), Some(&start), &Filter::default(), &quick()).unwrap();
    assert!(bw.events.iter().all(|e| e.channel.as_deref() != Some("dev/secret")));
    assert_eq!(bw.events.iter().filter(|e| e.event_type == events::types::GRANT_CHANGED).count(), 2);
    // An exact channel filter it may not read is refused, by Wait and Events alike; a prefix just leaves it out.
    let exact = Filter { channels: vec!["dev/secret".into()], ..Default::default() };
    assert_eq!(b.wait(&bob(), Some(&start), &exact, &quick()).unwrap_err().code, Code::Forbidden);
    assert_eq!(b.events(&bob(), Some(&start), exact, EventsOptions::default()).err().unwrap().code, Code::Forbidden);
    let under = b.wait(&bob(), Some(&start), &Filter { channels: vec!["dev/".into()], ..Default::default() }, &quick()).unwrap();
    assert!(under.events.iter().all(|e| e.channel.as_deref() == Some("dev/secret2")), "{:?}", types_of(&under.events));
    // Grant patterns under direct/ are refused: direct channels are their members' only.
    for p in ["direct/", "direct/ada+bob"] {
        let e = b.put_grant(&ada(), Grant::new(Subject::Everyone, Pattern::parse(p).unwrap(), Verbs::ALL), None).unwrap_err();
        assert!(e.is(Code::Invalid, "field"), "{p}: {e}");
    }
    // A prefix grant covers the channels under it, not its root.
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("bob").unwrap()), Pattern::parse("qa/").unwrap(), Verbs::parse("read").unwrap()), None).unwrap();
    assert_eq!(b.post(&bob(), &Post::new("qa/x", "x"), &o).unwrap_err().code, Code::Forbidden);
    assert!(b.post(&bob(), &Post::new("qa", "the root is not under qa/"), &o).is_ok());
    let aw = b.wait(&ada(), Some(&start), &Filter::default(), &quick()).unwrap();
    assert_eq!(aw.events.iter().filter(|e| e.event_type == events::types::GRANT_CHANGED).count(), 3);
    // The stored grants replace the implicit one only when one is to everyone on *.
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("ada").unwrap()), Pattern::Any, Verbs::ALL), None).unwrap();
    b.put_grant(&ada(), Grant::new(Subject::Everyone, Pattern::Any, Verbs::parse("read").unwrap()), None).unwrap();
    let (gs, _) = b.list_grants(&ada()).unwrap();
    assert!(gs.iter().all(|g| !g.implicit));
    assert_eq!(b.post(&bob(), &Post::new("dev", "x"), &o).unwrap_err().code, Code::Forbidden);
    assert_eq!(b.list_grants(&bob()).unwrap_err().code, Code::Forbidden);
    b.delete_grant(&ada(), &Subject::Everyone, &Pattern::Any).unwrap();
    assert!(b.post(&bob(), &Post::new("dev", "the implicit grant is back"), &o).is_ok());
    assert!(b.delete_grant(&ada(), &Subject::Everyone, &Pattern::Any).unwrap_err().is(Code::NotFound, "grant"));
    // A hosted board allows nothing until a grant does.
    let h = mk(BoardConfig::hosted(BoardAddress::new("acme", "web", "main").unwrap()));
    assert_eq!(h.board.post(&ada(), &Post::new("dev", "x"), &o).unwrap_err().code, Code::Forbidden);
    // A view with no implicit grant (a server's TCP callers) shares the board's stored grants and items.
    let view = b.with_implicit_grant(Verbs::NONE);
    assert_eq!((b.implicit_grant(), view.implicit_grant()), (Verbs::ALL, Verbs::NONE));
    let e = view.post(&bob(), &Post::new("ops", "x"), &o).unwrap_err();
    assert_eq!((e.code, e.details.decided_by.as_deref()), (Code::Forbidden, Some("the board's implicit grant (default)")));
    assert!(b.post(&bob(), &Post::new("ops", "the board itself keeps its implicit grant"), &o).is_ok());
    let (gs, _) = view.list_grants(&ada()).unwrap();
    assert!(gs.iter().any(|g| g.implicit && g.grant.verbs == Verbs::NONE), "{gs:?}");
    view.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("bob").unwrap()), Pattern::parse("ops").unwrap(), Verbs::parse("read,post").unwrap()), None).unwrap();
    assert!(view.post(&bob(), &Post::new("ops", "a stored grant allows it"), &o).is_ok());
    assert!(b.read(&bob(), &ReadRequest::channel("ops")).unwrap().items.len() >= 2, "one board");
}

fn profiles_and_capabilities_only_narrow(mk: &Make) {
    let b = local(mk);
    let o = WriteOptions::default();
    let ada_p = Principal::person("ada").unwrap();
    b.put_grant(&ada(), Grant::new(Subject::Profile(ada_p.clone(), ProfileName::new("fx").unwrap()), Pattern::parse("ops/").unwrap(), Verbs::parse("read").unwrap()), None).unwrap();
    assert!(b.post(&ada(), &Post::new("ops/a", "ada herself"), &o).is_ok());
    assert_eq!(b.post(&fx(), &Post::new("ops/a", "fx"), &o).unwrap_err().code, Code::Forbidden, "the profile's grant narrows");
    assert!(b.read(&fx(), &ReadRequest::channel("ops/a")).is_ok());
    let e = b.post(&fx(), &Post::new("dev", "a profile with grants has no verb where none matches"), &o).unwrap_err();
    assert_eq!(e.code, Code::Forbidden);
    assert!(e.details.decided_by.unwrap().contains("none covers"), "decided by the profile's grants");
    assert!(b.post(&Caller::agent(&ada_p, "gx"), &Post::new("dev", "a profile with no grants is not narrowed"), &o).is_ok());
    // A profile's grant cannot widen: give fx manage on dev while ada has only read there.
    b.put_grant(&ada(), Grant::new(Subject::Principal(ada_p.clone()), Pattern::parse("qa").unwrap(), Verbs::parse("read").unwrap()), None).unwrap();
    b.put_grant(&ada(), Grant::new(Subject::Profile(ada_p, ProfileName::new("fx").unwrap()), Pattern::parse("qa").unwrap(), Verbs::ALL), None).unwrap();
    assert_eq!(b.post(&fx(), &Post::new("qa", "x"), &o).unwrap_err().code, Code::Forbidden);
    let caps = Capabilities::parse("dev/=read,post").unwrap();
    let capped = bob().with_capabilities(caps);
    assert!(b.post(&capped, &Post::new("dev/x", "within the token"), &o).is_ok());
    let e = b.post(&capped, &Post::new("ops", "outside"), &o).unwrap_err();
    assert!(e.code == Code::Forbidden && e.details.decided_by.unwrap().contains("capabilities"));
    assert_eq!(b.register_schema(&capped, "acme.z", 1, json!({}), None).unwrap_err().code, Code::Forbidden);

    // A token limited to boards (§9.6): allowed on its board, refused on another, by the token, and Explain says so.
    let name = b.address().board.clone();
    let here = bob().with_boards([BoardName::new(name.as_str()).unwrap()]);
    assert!(b.post(&here, &Post::new("dev", "on its board"), &o).is_ok());
    assert!(check_board(&here, &name).is_ok());
    let elsewhere = bob().with_boards([BoardName::new("wb-9").unwrap()]);
    let e = b.post(&elsewhere, &Post::new("dev", "on another board"), &o).unwrap_err();
    assert_eq!((e.code, e.details.decided_by_id.as_deref()), (Code::Forbidden, Some(DECIDED_BY_TOKEN)), "{e}");
    assert!(e.details.decided_by.unwrap().contains("wb-9"));
    let e = check_board(&elsewhere, &name).unwrap_err();
    assert!(e.is(Code::Forbidden, "board"), "{e}");
    assert!(e.message.contains("wb-9") && e.next().contains("--board"), "a next of its own: {}", e.next());
    let ex = b.explain_grant(&ada(), &elsewhere, Some("dev"), Verb::Post).unwrap();
    assert!(!ex.allowed && ex.decided_id == DECIDED_BY_TOKEN);
    assert!(ex.steps.iter().any(|s| s.starts_with("board") && s.contains("deny") && s.contains("wb-9")), "{:?}", ex.steps);
    let ex = b.explain_grant(&ada(), &here, Some("dev"), Verb::Post).unwrap();
    assert!(ex.allowed && ex.steps.iter().any(|s| s.starts_with("board") && s.contains("allow")), "{:?}", ex.steps);
    assert!(b.explain_grant(&ada(), &bob(), Some("dev"), Verb::Post).unwrap().steps.iter().all(|s| !s.starts_with("board")), "no limit, no step");
}

fn metering_counts_per_project(mk: &Make) {
    let b = local(mk);
    let i = post(&b, &ada(), "dev", "hello");
    post(&b, &fx(), "dev", "hey");
    reply(&b, &fx(), &i.id, "again");
    b.read(&ada(), &ReadRequest::channel("dev")).unwrap();
    b.wait(&ada(), None, &Filter::default(), &WaitOptions { limit: 1, timeout: Duration::from_millis(1) }).unwrap();
    let (m, _) = b.meter(&ada()).unwrap();
    let c = |k: &str| m.counters.get(k).copied().unwrap_or(0);
    assert_eq!(c(meter::ITEMS_WRITTEN), 3);
    assert_eq!((c(meter::ACTIVE_PEOPLE), c(meter::ACTIVE_AGENTS)), (1, 1));
    assert_eq!(c(meter::BYTES_STORED), 13);
    assert_eq!(c(meter::WAITS), 1);
    assert!(c(meter::CALLS) >= 5, "{m:?}");
    // What reads counted is recorded with the next write, and survives a reopen.
    post(&b, &bob(), "dev", "x");
    let again = Board::open(b.store().clone(), BoardConfig::local()).unwrap();
    let (m2, _) = again.meter(&ada()).unwrap();
    assert_eq!(m2.counters.get(meter::WAITS), Some(&1));
    assert_eq!(m2.counters.get(meter::ACTIVE_PEOPLE), Some(&2));
}

fn tenancy_boards_are_separate(mk: &Make) {
    let f = mk(BoardConfig::local());
    let store = f.board.store().clone();
    let web = Board::open(store.clone(), BoardConfig { address: BoardAddress::new("local", "web", "main").unwrap(), ..BoardConfig::local() }).unwrap();
    let acme = Board::open(store, BoardConfig { address: BoardAddress::new("acme", "local", "main").unwrap(), ..BoardConfig::local() }).unwrap();
    let a = post(&f.board, &ada(), "dev", "local");
    let w = post(&web, &ada(), "dev", "web");
    assert_eq!((a.seq, w.seq), (1, 1));
    assert_eq!(f.board.read(&ada(), &ReadRequest::channel("dev")).unwrap().items, vec![a.clone()]);
    assert!(web.get(&ada(), &a.id).unwrap_err().is(Code::NotFound, "item"));
    let c = f.board.whoami(&ada()).unwrap().2.cursor.to_string();
    assert!(web.wait(&ada(), Some(&c), &Filter::default(), &quick()).unwrap_err().is(Code::Invalid, "cursor"));
    let x = post(&acme, &ada(), "dev", "another organisation");
    assert_eq!(x.revision, 1, "revisions are per tenant (organisation)");
    assert_eq!(w.revision, 2);
    let ws = web.wait(&ada(), Some(&web.whoami(&ada()).unwrap().2.cursor.to_string()), &Filter::default(), &quick()).unwrap();
    assert!(ws.events.is_empty(), "another organisation's writes are not this board's events");
    assert!(Board::open(f.board.store().clone(), BoardConfig { address: BoardAddress { board: "Bad".into(), ..BoardAddress::local() }, ..BoardConfig::local() }).is_err());
}

/// Board step 1's done criterion: two agents and a person hold a thread and wait on each other, on a board in a
/// temporary directory with no git repository.
fn two_agents_and_a_person_hold_a_thread(mk: &Make) {
    let b = local(mk);
    let lead = Principal::person("ada").unwrap();
    let (fx, gx, ada) = (Caller::agent(&lead, "fx"), Caller::agent(&lead, "gx"), ada());
    let root = b.post(&ada, &Post { to: vec![fx.actor(), gx.actor()], message_kind: "ask".into(), ..Post::new("dev", "fx: write the parser; gx: review it. Tell me when it is done.") }, &WriteOptions::default()).unwrap().0.item;
    let since = b.read(&ada, &ReadRequest::thread(&root.id)).unwrap().header.cursor.to_string();
    let long = WaitOptions { limit: 10, timeout: Duration::from_secs(20) };

    let (bf, bg) = (b.clone(), b.clone());
    let (rf, rg) = (root.id.clone(), root.id.clone());
    let s1 = since.clone();
    let worker = std::thread::spawn(move || {
        // fx: the ask is addressed to it; it works, posts, then waits for the review.
        let mine = bf.wait(&fx, Some(&s1), &Filter { to_me: true, ..Default::default() }, &WaitOptions { limit: 10, timeout: Duration::from_millis(10) });
        assert!(mine.unwrap().events.is_empty(), "the ask was before the cursor");
        let done = bf.reply(&fx, &Reply { to: vec![gx_actor()], ..Reply::new(&rf, "parser written, see the ref") }, &WriteOptions::idempotent("fx-1")).unwrap().0.item;
        let w = bf.wait(&fx, Some(&done.id), &Filter { threads: vec![rf.clone()], authors: vec![gx_actor()], ..Default::default() }, &long).unwrap();
        let review = w.events[0].item().unwrap();
        assert!(review.text.contains("approve"));
        bf.reply(&fx, &Reply { to: vec![ada_actor()], ..Reply::new(&rf, "done, reviewed") }, &WriteOptions::default()).unwrap().0.item
    });
    let reviewer = std::thread::spawn(move || {
        // gx waits for an item addressed to it in the thread, then reviews.
        let w = bg.wait(&gx, Some(&since), &Filter { threads: vec![rg.clone()], to_me: true, ..Default::default() }, &long).unwrap();
        let ask = w.events[0].item().unwrap();
        assert_eq!(ask.author.to_string(), "fx via ada");
        assert_eq!(ask.tier, Tier::Agent);
        bg.reply(&gx, &Reply::new(&ask.id, "approve: looks right"), &WriteOptions::default()).unwrap().0.item
    });
    // The person waits for the item addressed to her in the thread.
    let w = b.wait(&ada, Some(&root.id), &Filter { threads: vec![root.id.clone()], to_me: true, ..Default::default() }, &WaitOptions { limit: 10, timeout: Duration::from_secs(30) }).unwrap();
    let last = worker.join().unwrap();
    let review = reviewer.join().unwrap();
    assert_eq!(w.events.len(), 1);
    assert_eq!(w.events[0].item().unwrap(), last);
    let th = b.read(&ada, &ReadRequest::thread(&root.id)).unwrap();
    let texts: Vec<&str> = th.items.iter().map(|i| i.text.as_str()).collect();
    assert_eq!(texts.len(), 4);
    assert_eq!(th.items[2], review);
    assert_eq!(th.items[3].tier, Tier::Agent);
    assert_eq!(th.items[0].tier, Tier::Person);
    let (ts, _) = b.threads(&ada, "dev", 10).unwrap();
    assert_eq!(ts[0].replies, 3);
}

fn gx_actor() -> Actor {
    Caller::agent(&Principal::person("ada").unwrap(), "gx").actor()
}
fn ada_actor() -> Actor {
    Actor::person("ada")
}

/// §2.1: project, board and profile names are channel segments of at most 64 bytes (`invalid` reason `options`); a
/// board other than `main` is made by the first `Open` (whoami) from a caller with `manage`, writing nothing.
fn names_and_making_boards(mk: &Make) {
    let b = local(mk);
    for bad in ["Web", "a+b", "", &"a".repeat(65)] {
        assert!(BoardAddress::new("local", bad, "main").unwrap_err().is(Code::Invalid, "options"), "project {bad:?}");
        assert!(BoardAddress::new("local", "web", bad).unwrap_err().is(Code::Invalid, "options"), "board {bad:?}");
    }
    assert!(BoardAddress::new("local", "web", "directory").is_ok(), "a name that starts with direct is a name");
    assert!(BoardAddress::new("local", &"a".repeat(64), "main").is_ok());
    let bad_profile = Caller { profile: Some(ProfileName::new("Fx").unwrap()), ..ada() };
    assert!(b.whoami(&bad_profile).unwrap_err().is(Code::Invalid, "options"));
    assert!(b.post(&bad_profile, &Post::new("dev", "x"), &WriteOptions::default()).unwrap_err().is(Code::Invalid, "options"));

    // Locally anyone has manage, so anyone makes a board; making it writes nothing.
    let head = b.whoami(&ada()).unwrap().2.revision;
    let open = |name: &str| Board::open(b.store().clone(), BoardConfig { address: BoardAddress::new("local", "local", name).unwrap(), ..BoardConfig::local() }).unwrap();
    assert!(open("side").whoami(&fx()).is_ok());
    assert_eq!(b.whoami(&ada()).unwrap().2.revision, head, "making a board writes nothing");
    // Without manage on the project's main board, an Open of a board that does not exist fails not-found/board.
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("ada").unwrap()), Pattern::Any, Verbs::ALL), None).unwrap();
    b.put_grant(&ada(), Grant::new(Subject::Everyone, Pattern::Any, Verbs::parse("read,post").unwrap()), None).unwrap();
    assert!(open("other").whoami(&bob()).unwrap_err().is(Code::NotFound, "board"));
    assert!(b.whoami(&bob()).is_ok(), "main always exists");
    let made = open("made");
    assert!(made.whoami(&ada()).is_ok(), "ada has manage");
    assert!(made.whoami(&bob()).is_ok(), "once made, anyone may open it");
    let used = open("used");
    post(&used, &ada(), "dev", "a board with events exists");
    assert!(open("used").whoami(&bob()).is_ok());
}

/// §2.2, §9.3: a direct channel is its members' only, whatever the grants: members read, post and label; nobody else
/// has any verb, `manage` and the default included; `decided_by` is `direct`.
fn direct_channels_are_members_only(mk: &Make) {
    let b = local(mk);
    let o = WriteOptions::default();
    let ch = channel::direct_channel(&[ada().actor(), fx().actor()]).unwrap();
    let it = post(&b, &fx(), &ch, "between us");
    assert!(b.read(&ada(), &ReadRequest::channel(&ch)).is_ok());
    assert!(b.label(&ada(), &it.id, &LabelChange { set: [("seen".into(), "1".into())].into(), ..Default::default() }, &o).is_ok());
    // A member may not do what needs another verb there, even with every verb on `*`.
    let e = b.edit(&ada(), &it.id, &Edit { text: Some("not mine".into()), ..Default::default() }, &o).unwrap_err();
    assert_eq!((e.code, e.details.decided_by_id.as_deref()), (Code::Forbidden, Some(DECIDED_BY_DIRECT)));
    // A member whose grants refuse it elsewhere still reads, posts and labels here.
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("ada").unwrap()), Pattern::Any, Verbs::NONE), None).unwrap();
    assert_eq!(b.post(&ada(), &Post::new("dev", "x"), &o).unwrap_err().code, Code::Forbidden);
    assert!(b.post(&ada(), &Post::new(&ch, "still here"), &o).is_ok());
    assert!(b.read(&fx(), &ReadRequest::channel(&ch)).is_ok());
    for who in [bob(), Caller::agent(&Principal::person("ada").unwrap(), "gx")] {
        assert_eq!(b.read(&who, &ReadRequest::channel(&ch)).unwrap_err().code, Code::Forbidden);
        assert_eq!(b.post(&who, &Post::new(&ch, "let me in"), &o).unwrap_err().code, Code::Forbidden);
        let w = b.wait(&who, None, &Filter::default(), &WaitOptions { limit: 10, timeout: Duration::from_millis(10) }).unwrap();
        assert!(w.events.iter().all(|e| e.channel.as_deref() != Some(ch.as_str())));
    }
    for verb in [Verb::Read, Verb::Manage] {
        let ex = b.explain_grant(&bob(), &bob(), Some(&ch), verb).unwrap();
        assert_eq!((ex.allowed, ex.decided_id.as_str()), (false, DECIDED_BY_DIRECT));
    }
    assert!(!b.explain_grant(&bob(), &ada(), Some(&ch), Verb::Manage).unwrap().allowed, "not even a member has manage there");
    assert!(b.explain_grant(&bob(), &fx(), Some(&ch), Verb::Post).unwrap().allowed);
}

/// §8.6: `get` gives any item by id (a reply too, and a tombstone); `Read` from the start gives the oldest items.
fn get_any_item_and_read_from_the_start(mk: &Make) {
    let b = local(mk);
    let root = post(&b, &ada(), "dev", "root");
    let r = reply(&b, &fx(), &root.id, "a reply");
    let (got, h) = b.get(&ada(), &r.id).unwrap();
    assert_eq!((got.id.as_str(), got.thread.as_str(), got.text.as_str()), (r.id.as_str(), root.id.as_str(), "a reply"));
    assert!(h.revision >= r.revision);
    b.delete(&fx(), &r.id, &WriteOptions::default()).unwrap();
    assert!(b.get(&ada(), &r.id).unwrap().0.deleted, "a tombstone");
    assert!(b.get(&ada(), "01NOPE").unwrap_err().is(Code::NotFound, "item"));
    // A channel's items are its roots and their replies, in seq order.
    let mut ids = vec![root.id.clone(), r.id.clone()];
    for i in 0..5 {
        ids.push(post(&b, &ada(), "dev", &format!("m{i}")).id);
    }
    let first = b.read(&ada(), &ReadRequest::channel("dev").from_start().limit(2)).unwrap();
    assert_eq!(first.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), ids[..2].to_vec(), "the oldest, in seq order");
    assert!(first.more, "newer ones");
    let next = b.read(&ada(), &ReadRequest::channel("dev").after(&first.items[1].id).limit(10)).unwrap();
    assert_eq!(next.items.len(), 5);
    assert!(!next.more);
    let all = b.read(&ada(), &ReadRequest::channel("dev").from_start()).unwrap();
    assert_eq!(all.items.len(), 7);
    assert!(!all.more);
    let th = b.read(&ada(), &ReadRequest::thread(&root.id).from_start().limit(1)).unwrap();
    assert_eq!(th.items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), vec![root.id.clone()], "a thread from its root");
    assert!(th.more);
    let e = b.read(&ada(), &ReadRequest::channel("dev").from_start().after(&ids[0])).unwrap_err();
    assert!(e.is(Code::Invalid, "field"), "{e}");
}

/// §8.6: `Threads` pages with `before`: each page newest activity first, `next` continues with older activity,
/// and a thread is on one page only.
fn threads_page_with_before(mk: &Make) {
    let b = local(mk);
    let mut roots = vec![];
    for i in 0..5 {
        roots.push(post(&b, &ada(), "dev", &format!("t{i}")).id);
    }
    // Activity: t1 gets a reply, so it is the newest.
    reply(&b, &fx(), &roots[1], "bump");
    let order = vec![roots[1].clone(), roots[4].clone(), roots[3].clone(), roots[2].clone(), roots[0].clone()];
    let mut seen = vec![];
    let mut before: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut q = ThreadsRequest::new("dev").limit(2);
        q.before = before.clone();
        let a = b.threads_page(&ada(), &q).unwrap();
        pages += 1;
        seen.extend(a.threads.iter().map(|t| t.root.id.clone()));
        assert_eq!(a.more, a.next.is_some());
        match a.next {
            Some(n) => before = Some(n.to_string()),
            None => break,
        }
    }
    assert_eq!((seen, pages), (order.clone(), 3));
    // Before an item id: the threads whose last item is older than it.
    let a = b.threads_page(&ada(), &ThreadsRequest::new("dev").before(&roots[3])).unwrap();
    assert_eq!(a.threads.iter().map(|t| t.root.id.clone()).collect::<Vec<_>>(), vec![roots[2].clone(), roots[0].clone()]);
    assert!(!a.more && a.next.is_none());
    // A snapshot's cursor: everything before it.
    let h = b.whoami(&ada()).unwrap().2.cursor.to_string();
    post(&b, &ada(), "dev", "after the cursor");
    assert_eq!(b.threads_page(&ada(), &ThreadsRequest::new("dev").before(&h)).unwrap().threads.len(), 5);
    assert!(b.threads_page(&ada(), &ThreadsRequest::new("dev").before("garbage")).unwrap_err().is(Code::Invalid, "cursor"));
}

/// §9.3: a grant replaced by its id in one write, also with another subject or pattern; not-found for an unknown id.
fn replace_grant_in_one_write(mk: &Make) {
    let b = local(mk);
    let bob_p = Principal::person("bob").unwrap();
    let old = Grant::new(Subject::Principal(bob_p.clone()), Pattern::parse("qa/").unwrap(), Verbs::parse("read").unwrap());
    b.put_grant(&ada(), old.clone(), None).unwrap();
    let id = grant_id(&old);
    let ids = |b: &Board| b.list_grants(&ada()).unwrap().0.iter().filter(|e| !e.implicit).map(|e| grant_id(&e.grant)).collect::<Vec<_>>();
    assert_eq!(ids(&b), vec![id.clone()]);
    let cursor = b.whoami(&ada()).unwrap().2.cursor.to_string();
    let rev = b.whoami(&ada()).unwrap().2.revision;
    // Another pattern: the old grant goes, the new one comes, in one revision.
    let new = Grant::new(Subject::Principal(bob_p.clone()), Pattern::parse("ops/").unwrap(), Verbs::parse("read,post").unwrap());
    let (g, h) = b.replace_grant(&ada(), &id, new.clone(), None).unwrap();
    assert_eq!(g, new);
    assert_eq!(h.revision, rev + 1, "one write");
    assert_eq!(ids(&b), vec![grant_id(&new)]);
    let evs = b.wait(&ada(), Some(&cursor), &Filter::default(), &quick()).unwrap().events;
    assert_eq!(types_of(&evs), vec!["grant.changed.v1", "grant.changed.v1"]);
    assert_eq!((evs[0].data["removed"].as_bool(), evs[1].data["removed"].as_bool()), (Some(true), Some(false)));
    assert!(evs.iter().all(|e| e.revision == h.revision));
    // The same subject and pattern: only the verbs change.
    let narrower = Grant::new(Subject::Principal(bob_p), Pattern::parse("ops/").unwrap(), Verbs::parse("read").unwrap());
    b.replace_grant(&ada(), &grant_id(&new), narrower.clone(), None).unwrap();
    let all = b.list_grants(&ada()).unwrap().0;
    assert_eq!(all.iter().filter(|e| !e.implicit).map(|e| e.grant.clone()).collect::<Vec<_>>(), vec![narrower]);
    assert!(b.replace_grant(&ada(), &id, new, None).unwrap_err().is(Code::NotFound, "grant"), "the old id is gone");
}

fn labeled(b: &Board, who: &Caller, ch: &str, text: &str, labels: &[(&str, &str)], refs: Vec<Ref>) -> Item {
    let mut p = Post::new(ch, text);
    p.labels = labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    p.refs = refs;
    b.post(who, &p, &WriteOptions::default()).unwrap().0.item
}

fn ids(items: &[Item]) -> Vec<&str> {
    items.iter().map(|i| i.id.as_str()).collect()
}

fn read_and_threads_filter(mk: &Make) {
    let b = local(mk);
    let a = labeled(&b, &ada(), "dev", "a: open, on a.rs", &[("epic", "board")], vec![Ref::new("file", "src/a.rs")]);
    let r = labeled(&b, &bob(), "dev", "r: resolved", &[("resolved", "yes"), ("epic", "board")], vec![Ref::new("url", "https://x.test/1")]);
    let c = labeled(&b, &fx(), "dev", "c: by the agent", &[("epic", "keys"), ("sync.slack", "C1:17.2")], vec![]);
    let other = labeled(&b, &ada(), "ops", "in another channel", &[("epic", "board")], vec![]);
    let reply_a = reply(&b, &bob(), &a.id, "a reply on a.rs");
    let mut q = Reply::new(&r.id, "an ask with a label");
    q.message_kind = "ask".into();
    q.labels = [("epic".to_string(), "board".to_string())].into();
    let ask = b.reply(&ada(), &q, &WriteOptions::default()).unwrap().0.item;
    let read = |f: ItemFilter| b.read(&ada(), &ReadRequest::channel("dev").filter(f)).unwrap();

    // Labels: key=value and key, all must match; the channel is the read's.
    assert_eq!(ids(&read(ItemFilter::default().label("epic=board")).items), vec![&a.id, &r.id, &ask.id]);
    assert_eq!(ids(&read(ItemFilter::default().label("resolved")).items), vec![&r.id]);
    assert_eq!(ids(&read(ItemFilter::default().label("epic=board").label("resolved=yes")).items), vec![&r.id]);
    assert_eq!(ids(&read(ItemFilter::default().label("sync.slack=C1:17.2")).items), vec![&c.id], "a bridge finds its external id");
    assert!(read(ItemFilter::default().label("epic=none")).items.is_empty());
    // Refs: kind:value (the value may hold ':'), or the kind alone.
    assert_eq!(ids(&read(ItemFilter::default().reference("url:https://x.test/1")).items), vec![&r.id]);
    assert_eq!(ids(&read(ItemFilter::default().reference("file")).items), vec![&a.id]);
    // Authors: exactly (ada is not fx via ada); any of several.
    assert_eq!(ids(&read(ItemFilter::default().author(Actor::person("ada"))).items), vec![&a.id, &ask.id]);
    assert_eq!(ids(&read(ItemFilter::default().author(fx().actor()).author(Actor::person("bob"))).items), vec![&r.id, &c.id, &reply_a.id]);
    // Kinds: an item kind or a message kind; with a label, both must match.
    assert_eq!(ids(&read(ItemFilter::default().kind("ask")).items), vec![&ask.id]);
    assert_eq!(ids(&read(ItemFilter::default().kind("message").label("epic=keys")).items), vec![&c.id]);
    // A thread's read filters too.
    let th = b.read(&ada(), &ReadRequest::thread(&r.id).filter(ItemFilter::default().label("epic=board"))).unwrap();
    assert_eq!(ids(&th.items), vec![&r.id, &ask.id]);
    // Pages count the matches: newest, from the start, after and before, with `more`.
    let f = || ItemFilter::default().label("epic=board");
    let page = b.read(&ada(), &ReadRequest::channel("dev").filter(f()).limit(2)).unwrap();
    assert_eq!((ids(&page.items), page.more), (vec![r.id.as_str(), ask.id.as_str()], true));
    let page = b.read(&ada(), &ReadRequest::channel("dev").filter(f()).limit(2).from_start()).unwrap();
    assert_eq!((ids(&page.items), page.more), (vec![a.id.as_str(), r.id.as_str()], true));
    let page = b.read(&ada(), &ReadRequest::channel("dev").filter(f()).after(&a.id).limit(5)).unwrap();
    assert_eq!((ids(&page.items), page.more), (vec![r.id.as_str(), ask.id.as_str()], false));
    let page = b.read(&ada(), &ReadRequest::channel("dev").filter(f()).before(&ask.id).limit(1)).unwrap();
    assert_eq!((ids(&page.items), page.more), (vec![r.id.as_str()], true));
    let page = b.read(&ada(), &ReadRequest::channel("dev").filter(ItemFilter::default().kind("message")).before(&ask.id).limit(2)).unwrap();
    assert_eq!((ids(&page.items), page.more), (vec![c.id.as_str(), reply_a.id.as_str()], true), "a walk of the channel without an index pages the same");
    // Malformed filters.
    assert!(b.read(&ada(), &ReadRequest::channel("dev").filter(ItemFilter::default().label("=x"))).unwrap_err().is(Code::Invalid, "field"));
    assert!(b.read(&ada(), &ReadRequest::channel("dev").filter(ItemFilter::default().reference(":x"))).unwrap_err().is(Code::Invalid, "field"));
    let many = (0..33).fold(ItemFilter::default(), |f, i| f.label(format!("k{i}")));
    assert!(b.read(&ada(), &ReadRequest::channel("dev").filter(many)).unwrap_err().is(Code::Invalid, "too-large"));

    // Threads: the filters apply to the root.
    let threads = |f: ItemFilter| -> Vec<String> { b.threads_page(&ada(), &ThreadsRequest::new("dev").filter(f)).unwrap().threads.into_iter().map(|t| t.root.id).collect() };
    assert_eq!(threads(ItemFilter::default().label("epic=board")), vec![r.id.clone(), a.id.clone()], "newest activity first; the ask is a reply");
    assert_eq!(threads(ItemFilter::default().label("resolved=yes")), vec![r.id.clone()]);
    assert_eq!(threads(ItemFilter::default().author(Actor::person("bob"))), vec![r.id.clone()], "bob's reply in a's thread does not make it his");
    assert_eq!(threads(ItemFilter::default().reference("file:src/a.rs")), vec![a.id.clone()]);
    assert_eq!(threads(ItemFilter::default().kind("task")), Vec::<String>::new());
    let page = b.threads_page(&ada(), &ThreadsRequest::new("dev").filter(ItemFilter::default().label("epic")).limit(1)).unwrap();
    assert!(page.more);
    assert_eq!(page.threads[0].root.id, r.id);
    let next = b.threads_page(&ada(), &ThreadsRequest::new("dev").filter(ItemFilter::default().label("epic")).limit(5).before(page.next.unwrap().to_string())).unwrap();
    assert_eq!(next.threads.iter().map(|t| t.root.id.as_str()).collect::<Vec<_>>(), vec![a.id.as_str(), c.id.as_str()], "a has a newer reply than c");
    assert!(!next.more);

    // Tasks: by kind, and by state through the work layer.
    let t1 = b.create_task(&ada(), "dev", &TaskDraft { title: "one".into(), labels: [("epic".into(), "board".into())].into(), ..Default::default() }, &WriteOptions::default()).unwrap().0.task;
    let t2 = b.create_task(&ada(), "dev", &TaskDraft { title: "two".into(), ..Default::default() }, &WriteOptions::default()).unwrap().0.task;
    b.cancel_task(&ada(), &t2.id, Some("not needed"), None).unwrap();
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    assert_eq!(sorted(threads(ItemFilter::default().kind("task"))), sorted(vec![t1.id.clone(), t2.id.clone()]));
    let by_state = |s: Vec<TaskState>, f: ItemFilter| -> Vec<String> {
        let mut req = ThreadsRequest::new("dev").filter(f);
        req.task_states = s;
        sorted(b.threads_page(&ada(), &req).unwrap().threads.into_iter().map(|t| t.root.id).collect())
    };
    assert_eq!(by_state(vec![TaskState::Open], ItemFilter::default()), vec![t1.id.clone()]);
    assert_eq!(by_state(vec![TaskState::Canceled, TaskState::Open], ItemFilter::default()), sorted(vec![t1.id.clone(), t2.id.clone()]));
    assert_eq!(by_state(vec![TaskState::Open], ItemFilter::default().label("epic=board")), vec![t1.id.clone()]);
    assert_eq!(threads(ItemFilter::default().label("mascc.task=canceled")), vec![t2.id.clone()], "the work layer's label finds tasks too");
    let _ = other;
}

fn filter_indexes_follow_changes(mk: &Make) {
    let b = local(mk);
    let a = labeled(&b, &ada(), "dev", "first", &[("resolved", "no")], vec![Ref::new("file", "a|b%c.rs")]);
    let f = |l: &str| b.read(&ada(), &ReadRequest::channel("dev").filter(ItemFilter::default().label(l))).unwrap().items;
    assert_eq!(f("resolved=no").len(), 1);
    // A label change moves the item from one value to the other.
    b.label(&ada(), &a.id, &LabelChange { set: [("resolved".into(), "yes".into())].into(), ..Default::default() }, &WriteOptions::default()).unwrap();
    assert!(f("resolved=no").is_empty());
    assert_eq!(f("resolved=yes").len(), 1);
    // Separators in values do not leak into other keys.
    let refs = |r: &str| b.read(&ada(), &ReadRequest::channel("dev").filter(ItemFilter::default().reference(r))).unwrap().items;
    assert_eq!(refs("file:a|b%c.rs").len(), 1);
    assert!(refs("file:a").is_empty());
    // A removed label, and a tombstone's cleared refs, leave the index.
    b.label(&ada(), &a.id, &LabelChange { remove: vec!["resolved".into()], ..Default::default() }, &WriteOptions::default()).unwrap();
    assert!(f("resolved").is_empty());
    b.delete(&ada(), &a.id, &WriteOptions::default()).unwrap();
    assert!(refs("file").is_empty());
    assert_eq!(b.read(&ada(), &ReadRequest::channel("dev").filter(ItemFilter::default().author(Actor::person("ada")))).unwrap().items.len(), 1, "a tombstone keeps its author");
}
