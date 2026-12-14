//! Deleting a board (spec/board.md §2.12), each rule one test function, run on every kernel backend (SQLite, in-memory,
//! and Postgres when `MASCC_TEST_POSTGRES_URL` is set).

use mascc_board::*;
use mascc_kernel::{Store, StoreConfig};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

type Guard = Box<dyn std::any::Any>;
type Make = dyn Fn() -> (Arc<dyn Store>, Option<Guard>);

fn sqlite() -> (Arc<dyn Store>, Option<Guard>) {
    let dir = tempfile::tempdir().unwrap();
    let b = Board::open_sqlite(&dir.path().join("board.db"), BoardConfig::local()).unwrap();
    (b.store().clone(), Some(Box::new(dir)))
}

fn memory() -> (Arc<dyn Store>, Option<Guard>) {
    (Board::open_memory(BoardConfig::local(), StoreConfig::default()).unwrap().store().clone(), None)
}

#[cfg(feature = "postgres")]
fn postgres() -> (Arc<dyn Store>, Option<Guard>) {
    let url = mascc_kernel::postgres::testing::url().expect("checked by the caller");
    let schema = mascc_kernel::postgres::testing::TestSchema::new(&url);
    let s = Board::postgres_store(&schema.url(), StoreConfig::default(), Default::default()).unwrap();
    (s, Some(Box::new(schema)))
}

macro_rules! on_every_backend {
    ($($t:ident),* $(,)?) => {
        mod sqlite_backend { $( #[test] fn $t() { super::$t(&super::sqlite) } )* }
        mod memory_backend { $( #[test] fn $t() { super::$t(&super::memory) } )* }
        #[cfg(feature = "postgres")]
        mod postgres_backend {
            $( #[test] fn $t() {
                if !mascc_kernel::postgres::testing::enabled() {
                    return;
                }
                super::$t(&super::postgres)
            } )*
        }
    };
}

on_every_backend!(
    delete_removes_everything_of_the_board_and_nothing_else,
    delete_ends_open_streams_and_waits,
    delete_is_idempotent_and_needs_manage,
    deleted_name_is_free_again,
    delete_main_leaves_an_empty_main,
    no_write_lands_in_a_deleted_board,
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
fn open(store: &Arc<dyn Store>, name: &str) -> Board {
    Board::open(store.clone(), BoardConfig { address: BoardAddress::new("local", "local", name).unwrap(), ..BoardConfig::local() }).unwrap()
}
fn post(b: &Board, who: &Caller, ch: &str, text: &str) -> Item {
    b.post(who, &Post::new(ch, text), &WriteOptions::default()).unwrap().0.item
}
fn quick() -> WaitOptions {
    WaitOptions { limit: 100, timeout: Duration::from_millis(50) }
}

/// Every table the board keeps, and the kernel's leases: what a delete must leave empty under the board's scope.
const TABLES: &[&str] = &[
    "board.item",
    "board.channel",
    "board.cseq",
    "board.thread",
    "board.tseq",
    "board.schema",
    "board.grants",
    "board.made",
    "board.task",
    "board.edge",
    "board.edge.in",
    "board.edge.out",
    "board.claim",
    "board.claim.live",
    "board.inbox",
    "board.mention",
    "board.wake",
    "board.wakeopen",
    "board.wakelast",
    "board.window",
    "board.notice",
    "board.dup",
    "board.chain",
    "board.held",
    "board.presence",
    "board.tread",
    "board.follow",
];

/// The records of the board `name` (of project `local`) in every table, by table.
fn records_of(store: &Arc<dyn Store>, name: &str) -> Vec<(String, String)> {
    let t = mascc_kernel::Tenant::local();
    let mut out = vec![];
    for table in TABLES {
        let scope = format!("local|{name}");
        for r in store.scan(&t, table, &scope, None, 10_000).unwrap().records {
            if r.key == scope || r.key.starts_with(&format!("{scope}|")) {
                out.push((table.to_string(), r.key));
            }
        }
    }
    for r in store.scan(&t, mascc_kernel::lease::LEASE_TABLE, &format!("board/local|{name}/"), None, 10_000).unwrap().records {
        out.push((mascc_kernel::lease::LEASE_TABLE.to_string(), r.key));
    }
    out
}

/// A board with something of every kind: threads and replies, a tombstone, a task with an edge and a live claim, a
/// wake, presence, a grant, a schema with typed data, an idempotent write.
fn fill(b: &Board) -> Item {
    let o = WriteOptions::default();
    b.register_schema(&ada(), "acme.note", 1, json!({"type": "object"}), None).unwrap();
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("bob").unwrap()), Pattern::Any, Verbs::ALL), None).unwrap();
    let root = b.post(&ada(), &Post { to: vec![fx().actor()], message_kind: "ask".into(), data: vec![DataBlock::new("acme.note", 1, json!({}))], ..Post::new("dev", "fx?") }, &WriteOptions::idempotent(format!("k-{}", b.address().board))).unwrap().0.item;
    b.reply(&fx(), &Reply::new(&root.id, "yes"), &o).unwrap();
    b.mark_read(&ada(), &root.id, None).unwrap();
    b.follow(&bob(), &root.id).unwrap();
    let gone = post(b, &bob(), "dev/reviews", "oops");
    b.delete(&bob(), &gone.id, &o).unwrap();
    let a = b.create_task(&ada(), "work", &TaskDraft::new("first"), &o).unwrap().0.task;
    let t = b.create_task(&ada(), "work", &TaskDraft { needs: vec![a.id.clone()], ..TaskDraft::new("second") }, &o).unwrap().0.task;
    b.claim_task(&fx(), &ClaimRequest::task(&a.id), &o).unwrap();
    b.set_presence(&fx(), Presence::Active, None).unwrap();
    let _ = t;
    root
}

fn delete_removes_everything_of_the_board_and_nothing_else(mk: &Make) {
    let (store, _g) = mk();
    let (main, side, other) = (open(&store, "main"), open(&store, "side"), open(&store, "other"));
    side.whoami(&ada()).unwrap();
    other.whoami(&ada()).unwrap();
    fill(&side);
    let kept = fill(&other);
    let main_item = post(&main, &ada(), "dev", "on main");
    assert!(records_of(&store, "side").len() > 20, "{:?}", records_of(&store, "side"));
    let before_other = records_of(&store, "other");
    let meter = main.meter(&ada()).unwrap().0;
    let head = store.head(&mascc_kernel::Tenant::local()).unwrap();

    let (deleted, h) = side.delete_board(&ada()).unwrap();
    assert!(deleted);
    assert_eq!(h.revision, head + 1, "one write, one revision");
    assert_eq!(records_of(&store, "side"), vec![], "every record of the board, its leases included");
    assert!(!side.exists().unwrap());
    // The board's log keeps only the delete's event.
    let log = store.read_stream(&mascc_kernel::Tenant::local(), "board:local|side", 1, 1000).unwrap();
    assert_eq!(log.events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), [events::types::BOARD_DELETED]);
    let all = store.read(&mascc_kernel::Tenant::local(), 1, 100_000).unwrap();
    assert!(all.events.iter().all(|e| !e.stream.contains("local|side") || e.kind == events::types::BOARD_DELETED), "no event of the board, its leases' included");
    // Other boards change in nothing; the project's counters stay.
    assert_eq!(records_of(&store, "other"), before_other);
    assert_eq!(other.get(&ada(), &kept.id).unwrap().0.text, "fx?");
    assert_eq!(main.get(&ada(), &main_item.id).unwrap().0.text, "on main");
    assert!(main.meter(&ada()).unwrap().0.counters.get(meter::ITEMS_WRITTEN) >= meter.counters.get(meter::ITEMS_WRITTEN), "the project's counters stay");
    // A repeat of an idempotent write first made on the deleted board is not a replay of it.
    let side2 = open(&store, "side");
    side2.whoami(&ada()).unwrap();
    let (p, h) = side2.post(&ada(), &Post::new("dev", "again"), &WriteOptions::idempotent("k-side")).unwrap();
    assert!(!h.replayed);
    assert_eq!(p.item.text, "again");
}

fn delete_ends_open_streams_and_waits(mk: &Make) {
    let (store, _g) = mk();
    let b = open(&store, "side");
    b.whoami(&ada()).unwrap();
    let first = post(&b, &ada(), "dev", "first");
    let opts = EventsOptions { progress: Duration::from_millis(50) };
    // A stream with a filter the delete's event does not match, and one from an old cursor.
    let mut narrow = b.events(&bob(), None, Filter { channels: vec!["dev".into()], types: vec![events::types::ITEM_POSTED.into()], ..Default::default() }, opts).unwrap();
    let mut old = b.events(&bob(), Some(&first.id), Filter::default(), opts).unwrap();
    let bw = b.clone();
    let waiting = std::thread::spawn(move || bw.wait(&bob(), None, &Filter::thread("nothing-like-it"), &WaitOptions { limit: 10, timeout: Duration::from_secs(20) }));
    let (tx, rx) = std::sync::mpsc::channel();
    let streaming = std::thread::spawn(move || {
        let mut seen = vec![];
        for s in narrow.by_ref() {
            match s {
                Ok(Streamed::Event(e)) => {
                    seen.push(Ok(e.event_type.clone()));
                    let _ = tx.send(());
                }
                Ok(_) => continue,
                Err(e) => {
                    seen.push(Err(e));
                    break;
                }
            }
        }
        (seen, narrow.next().is_none())
    });
    std::thread::sleep(Duration::from_millis(200));
    post(&b, &ada(), "dev", "second");
    // Once the stream has given the post (the delete removes it from the log, so a stream that had not read it yet
    // would never see it).
    rx.recv_timeout(Duration::from_secs(20)).unwrap();
    let (_, h) = b.delete_board(&ada()).unwrap();

    let w = waiting.join().unwrap().unwrap();
    assert_eq!(w.events.len(), 1, "a wait in progress returns with the event, whatever its filter");
    assert_eq!(w.events[0].event_type, events::types::BOARD_DELETED);
    assert_eq!(w.events[0].subject.as_deref(), Some("side"));
    assert_eq!(w.events[0].data["board"], "side");
    assert_eq!(w.cursor, h.cursor);
    let (seen, ended) = streaming.join().unwrap();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[0].as_ref().unwrap(), events::types::ITEM_POSTED);
    assert_eq!(seen[1].as_ref().unwrap(), events::types::BOARD_DELETED);
    assert!(seen[2].as_ref().unwrap_err().is(Code::NotFound, "board"));
    assert!(ended, "the stream ends after its error");
    // A stream from before: the events left after its cursor are the delete's only.
    let mut got = vec![];
    for s in old.by_ref() {
        match s {
            Ok(Streamed::Event(e)) => got.push(e.event_type.clone()),
            Ok(_) => continue,
            Err(e) => {
                assert!(e.is(Code::NotFound, "board"));
                break;
            }
        }
    }
    assert_eq!(got, [events::types::BOARD_DELETED]);
    // Streams and waits that start on the deleted board fail.
    assert!(b.events(&ada(), None, Filter::default(), opts).err().unwrap().is(Code::NotFound, "board"));
    assert!(b.wait(&ada(), None, &Filter::default(), &quick()).unwrap_err().is(Code::NotFound, "board"));
}

fn delete_is_idempotent_and_needs_manage(mk: &Make) {
    let (store, _g) = mk();
    let main = open(&store, "main");
    let b = open(&store, "side");
    b.whoami(&ada()).unwrap();
    post(&b, &ada(), "dev", "x");
    // Bob may read and post, not manage: refused, nothing deleted.
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("bob").unwrap()), Pattern::Any, Verbs::parse("read,post").unwrap()), None).unwrap();
    assert!(b.delete_board(&bob()).unwrap_err().is(Code::Forbidden, "manage"));
    assert!(b.exists().unwrap());
    assert!(b.delete_board(&ada()).unwrap().0);
    let head = store.head(&mascc_kernel::Tenant::local()).unwrap();
    let (again, h) = b.delete_board(&ada()).unwrap();
    assert!(!again, "deleting a deleted board changes nothing");
    assert_eq!(h.revision, head, "and takes no revision");
    assert!(!open(&store, "never").delete_board(&ada()).unwrap().0, "nor one never made");
    // On a board that does not exist, whoever may not make it gets not-found.
    main.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("ada").unwrap()), Pattern::Any, Verbs::ALL), None).unwrap();
    main.put_grant(&ada(), Grant::new(Subject::Everyone, Pattern::Any, Verbs::parse("read,post").unwrap()), None).unwrap();
    assert!(b.delete_board(&bob()).unwrap_err().is(Code::NotFound, "board"));
    assert!(!b.delete_board(&ada()).unwrap().0);
}

fn deleted_name_is_free_again(mk: &Make) {
    let (store, _g) = mk();
    let b = open(&store, "side");
    b.whoami(&ada()).unwrap();
    let old = fill(&b);
    let old_cursor = b.whoami(&ada()).unwrap().2.cursor.to_string();
    b.delete_board(&ada()).unwrap();
    // Every call on it fails until it is made again: reads too, through the board's existence.
    assert!(!b.exists().unwrap());
    assert!(b.post(&ada(), &Post::new("dev", "x"), &WriteOptions::default()).unwrap_err().is(Code::NotFound, "board"));
    // Made again by an Open: empty, with nothing of the old board.
    let again = open(&store, "side");
    again.whoami(&ada()).unwrap();
    assert!(again.exists().unwrap() && b.exists().unwrap(), "made again, for every object of the name");
    assert!(again.channels(&ada(), "").unwrap().0.is_empty());
    assert!(again.list_schemas(&ada()).unwrap().is_empty());
    assert!(again.list_grants(&ada()).unwrap().0.iter().all(|g| g.implicit));
    assert!(again.get(&ada(), &old.id).unwrap_err().is(Code::NotFound, "item"));
    assert!(again.inbox(&fx(), &InboxRequest::default()).unwrap().wakes.is_empty());
    assert!(again.list_tasks(&ada(), &TaskQuery::default()).unwrap().0.is_empty());
    // Typed data names a schema of the new board, never the old one's.
    let data = Post { data: vec![DataBlock::new("acme.note", 1, json!({}))], ..Post::new("dev", "x") };
    assert!(b.post(&ada(), &data, &WriteOptions::default()).unwrap_err().is(Code::Invalid, "schema-unknown"), "the old board object too");
    again.register_schema(&ada(), "acme.note", 1, json!({"type": "string"}), None).unwrap();
    assert!(b.post(&ada(), &data, &WriteOptions::default()).unwrap_err().is(Code::Invalid, "schema-mismatch"), "the new document decides");
    let fresh = post(&again, &bob(), "dev", "new");
    assert_eq!(fresh.seq, 1, "channels start again");
    // An old cursor gives the delete's event and what came after; an old item's id is no cursor.
    let w = again.wait(&ada(), Some(&old_cursor), &Filter::default(), &quick()).unwrap();
    assert_eq!(w.events[0].event_type, events::types::BOARD_DELETED);
    assert_eq!(w.events.len(), 1, "a wait stops at the board's end");
    let w = again.wait(&ada(), Some(&w.cursor.to_string()), &Filter::default(), &quick()).unwrap();
    assert!(w.events.iter().any(|e| e.subject.as_deref() == Some(fresh.id.as_str())));
    assert!(again.wait(&ada(), Some(&old.id), &Filter::default(), &quick()).unwrap_err().is(Code::Invalid, "cursor"));
    // And it may be deleted again.
    assert!(again.delete_board(&ada()).unwrap().0);
    assert!(!again.exists().unwrap());
}

fn delete_main_leaves_an_empty_main(mk: &Make) {
    let (store, _g) = mk();
    let main = open(&store, "main");
    let side = open(&store, "side");
    side.whoami(&ada()).unwrap();
    let s = post(&side, &ada(), "dev", "side stays");
    let old = fill(&main);
    main.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("ada").unwrap()), Pattern::Any, Verbs::ALL), None).unwrap();
    main.put_grant(&ada(), Grant::new(Subject::Everyone, Pattern::Any, Verbs::parse("read").unwrap()), None).unwrap();
    let cy = Caller::person("cy");
    assert_eq!(main.post(&cy, &Post::new("dev", "no"), &WriteOptions::default()).unwrap_err().code, Code::Forbidden);
    let (deleted, _) = main.delete_board(&ada()).unwrap();
    assert!(deleted);
    assert!(main.exists().unwrap(), "a project always has main");
    assert!(main.get(&ada(), &old.id).unwrap_err().is(Code::NotFound, "item"));
    assert!(main.channels(&ada(), "").unwrap().0.is_empty());
    // The implicit grant only: cy may post again.
    assert!(main.post(&cy, &Post::new("dev", "fresh"), &WriteOptions::default()).is_ok());
    assert_eq!(side.get(&ada(), &s.id).unwrap().0.text, "side stays");
    // An empty main: deleting it again is a no-op only while it has nothing since.
    let main2 = open(&store, "main");
    assert!(main2.delete_board(&ada()).unwrap().0);
    let head = store.head(&mascc_kernel::Tenant::local()).unwrap();
    assert!(!main2.delete_board(&ada()).unwrap().0);
    assert_eq!(store.head(&mascc_kernel::Tenant::local()).unwrap(), head);
}

fn no_write_lands_in_a_deleted_board(mk: &Make) {
    let (store, _g) = mk();
    let b = open(&store, "side");
    b.whoami(&ada()).unwrap();
    let root = post(&b, &ada(), "dev", "root");
    let task = b.create_task(&ada(), "work", &TaskDraft::new("t"), &WriteOptions::default()).unwrap().0.task;
    // Another server's object of the same board, which saw it exist.
    let stale = open(&store, "side");
    assert!(stale.exists().unwrap());
    b.delete_board(&ada()).unwrap();
    let o = WriteOptions::default();
    assert!(stale.post(&ada(), &Post::new("dev", "late"), &o).unwrap_err().is(Code::NotFound, "board"));
    assert!(stale.reply(&ada(), &Reply::new(&root.id, "late"), &o).unwrap_err().is(Code::NotFound, "board"));
    assert!(stale.claim_task(&fx(), &ClaimRequest::task(&task.id), &o).unwrap_err().is(Code::NotFound, "board"));
    assert!(stale.put_grant(&ada(), Grant::new(Subject::Everyone, Pattern::Any, Verbs::ALL), None).unwrap_err().is(Code::NotFound, "board"));
    assert!(stale.register_schema(&ada(), "acme.x", 1, json!({}), None).unwrap_err().is(Code::NotFound, "board"));
    assert!(stale.set_presence(&fx(), Presence::Active, None).unwrap_err().is(Code::NotFound, "board"));
    assert!(!stale.exists().unwrap());
    assert_eq!(records_of(&store, "side"), vec![]);
    // Writers racing the delete: each either lands before it (and is deleted) or fails not-found.
    let again = open(&store, "side");
    again.whoami(&ada()).unwrap();
    let writers: Vec<_> = (0..4)
        .map(|i| {
            let w = open(&store, "side");
            std::thread::spawn(move || {
                for n in 0..30 {
                    match w.post(&ada(), &Post::new("dev", format!("{i}-{n}")), &WriteOptions::default()) {
                        Ok(_) => {}
                        Err(e) => {
                            assert!(e.is(Code::NotFound, "board"), "{e:?}");
                        }
                    }
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(5));
    again.delete_board(&ada()).unwrap();
    for w in writers {
        w.join().unwrap();
    }
    assert_eq!(records_of(&store, "side"), vec![], "no write landed after the delete");
}
