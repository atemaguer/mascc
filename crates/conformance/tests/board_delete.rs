//! The board: deleting a board (spec/board.md §2.12). Every test skips while `mascc board serve` is not built
//! (src/board.rs).
//!
//! `DeleteBoard` deletes the connection's board with everything in it, in one write that appends `board.deleted`;
//! streams and waits open on it see that event and end; later calls on it fail `not-found` reason `board`; deleting
//! again changes nothing; the name may be used again at once, for an empty board.

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;
use std::time::Duration;

fn delete(b: &Board, name: &str) -> Result<pb::DeleteBoardResponse, Fail> {
    let req = pb::DeleteBoardRequest { board: name.into() };
    b.call(|mut c| async move { c.delete_board(req).await })
}

/// A client of `board` without `Open` (which would make it again, §2.1).
fn unopened(s: &BoardServer, board: &str) -> Board {
    Board::try_connect(&s.socket, Some(pb::BoardOptions { board: Some(board.into()), ..Default::default() })).expect("connect")
}

fn channels(b: &Board) -> Result<pb::ChannelsResponse, Fail> {
    b.call(|mut c| async move { c.channels(pb::ChannelsRequest { prefix: String::new() }).await })
}

fn get(b: &Board, id: &str) -> Result<pb::GetItemResponse, Fail> {
    let req = pb::GetItemRequest { item: id.into() };
    b.call(|mut c| async move { c.get_item(req).await })
}

/// board.md §2.12: everything of the board goes in one write (one revision); calls on it then fail `not-found` reason
/// `board`; the project's other boards change in nothing; the name is free again, for an empty board in which no
/// item, task, grant or schema of the old one is found, and an id of an old item is no cursor (§8.3).
#[test]
fn delete_removes_everything_and_frees_the_name() {
    let s = board_or_skip!("tasks", "inbox", "grants");
    let main = s.person();
    let side = s.on_board("side", None).expect("Open side");
    let fx = s.on_board("side", Some("fx")).expect("Open side as fx");
    side.register_schema("acme.note", 1, serde_json::json!({"type": "object"})).expect("schema");
    side.put_grant(pb::Grant { principal: "*".into(), pattern: "private/".into(), verbs: vec!["read".into()], ..Default::default() }).expect("grant");
    let root = side.post("dev", pb::ItemDraft { to: vec![fx.actor()], message_kind_name: "ask".into(), ..note("fx?") }).expect("post").item.expect("item");
    fx.answer(&root.id, "on it");
    let task = side.new_task("work", "a task", &[]);
    fx.claim(&task.id, None).expect("claim");
    let on_main = main.say("dev", "on main");
    let before = side.now();

    let d = delete(&side, "side").expect("DeleteBoard");
    assert!(d.deleted);
    let h = d.header.expect("a header");
    assert_eq!(h.revision, before.revision + 1, "one write, one revision (§8.1)");
    // Every later call on the board fails not-found/board, on every connection to it.
    assert_fails(channels(&side), "not-found", "board");
    assert_fails(fx.reply(&root.id, note("late")), "not-found", "board");
    assert_fails(side.post("dev", note("late")), "not-found", "board");
    assert_fails(fx.claim(&task.id, None), "not-found", "board");
    assert_fails(side.wait(pb::WaitRequest { cursor: None, filter: None, timeout_ms: Some(10), limit: None }), "not-found", "board");
    assert_fails(side.events(pb::EventsRequest::default()).map(|_| ()), "not-found", "board");
    // Other boards change in nothing.
    assert_eq!(get(&main, &on_main.id).expect("main's item").item.expect("item").text, "on main");

    // The name is free again: an Open from a caller with manage makes an empty board.
    let again = s.on_board("side", None).expect("Open side again");
    assert!(channels(&again).expect("Channels").channels.is_empty(), "no channel of the old board");
    assert_fails(get(&again, &root.id), "not-found", "item");
    assert!(again.list_tasks(pb::ListTasksRequest::default()).expect("ListTasks").tasks.is_empty());
    let schemas = again.call(|mut c| async move { c.list_schemas(pb::ListSchemasRequest { prefix: String::new() }).await }).expect("ListSchemas");
    assert!(schemas.schemas.is_empty(), "no schema of the old board");
    let grants = again.call(|mut c| async move { c.list_grants(pb::ListGrantsRequest { principal: None }).await }).expect("ListGrants");
    assert!(grants.grants.iter().all(|g| g.pattern != "private/"), "no grant of the old board: {:?}", grants.grants);
    assert!(s.on_board("side", Some("fx")).expect("fx").inbox_all().wakes.is_empty(), "no wake of the old board");
    let fresh = again.say("dev", "new");
    assert_eq!(fresh.seq, 1, "channels start again");
    assert_fails(again.wait(pb::WaitRequest { cursor: Some(root.id.clone()), filter: None, timeout_ms: Some(10), limit: None }), "invalid", "cursor");
    // A cursor of the old board: the delete's event, then what came after; never an event of the old board.
    let w = again.wait(pb::WaitRequest { cursor: Some(before.cursor.clone()), filter: None, timeout_ms: Some(10), limit: None }).expect("Wait");
    assert_eq!(w.events.iter().map(|e| e.r#type.as_str()).collect::<Vec<_>>(), [ev::BOARD_DELETED], "a wait stops at the board's end");
    let rest = again.events_after(&w.cursor);
    assert!(rest.iter().any(|e| e.subject == fresh.id));
    assert!(rest.iter().all(|e| e.subject != root.id && e.subject != task.id));
}

/// board.md §2.12: an open `Events` stream gets `board.deleted` whatever its filter, then ends with `not-found`
/// reason `board`; a `Wait` in progress returns with it, whatever its filter.
#[test]
fn open_streams_and_waits_end_at_the_delete() {
    let s = board_or_skip!();
    let side = s.on_board("side", None).expect("Open side");
    side.say("dev", "first");
    let filter = pb::EventFilter { channels: vec!["dev".into()], types: vec![ev::ITEM_POSTED.into()], ..Default::default() };
    let mut stream = side.events(pb::EventsRequest { cursor: Some(side.now().cursor), filter: Some(filter), ..Default::default() }).expect("Events");
    let socket = s.socket.clone();
    let waiting = std::thread::spawn(move || {
        let w = Board::connect(&socket, Some(pb::BoardOptions { board: Some("side".into()), ..Default::default() })).expect("Open");
        let only = pb::EventFilter { threads: vec!["no-such-thread".into()], ..Default::default() };
        w.wait(pb::WaitRequest { cursor: Some(w.now().cursor), filter: Some(only), timeout_ms: Some(30_000), limit: None })
    });
    let p = side.say("dev", "seen by the stream");
    let got = stream.take(1, Duration::from_secs(10));
    assert_eq!(got.iter().map(|e| e.subject.as_str()).collect::<Vec<_>>(), [p.id.as_str()]);
    std::thread::sleep(Duration::from_millis(300));
    let d = delete(&side, "side").expect("DeleteBoard");
    let end = stream.take(1, Duration::from_secs(10));
    assert_eq!(end.len(), 1, "the stream gets the board's end");
    assert_eq!((end[0].r#type.as_str(), end[0].subject.as_str()), (ev::BOARD_DELETED, "side"));
    assert!(end[0].channel.as_deref().unwrap_or("").is_empty(), "an event of the board as a whole");
    assert_eq!(end[0].cursor, d.header.expect("header").cursor, "the delete's cursor is after its event");
    let rest = stream.until(Duration::from_secs(10), |_| false);
    assert!(stream.ended, "the stream ends: {rest:?}");
    let e = stream.error.as_ref().expect("with an error");
    assert_eq!((e.code(), e.reason()), ("not-found", "board"), "{e:?}");
    let w = waiting.join().expect("the waiter").expect("Wait returns");
    assert_eq!(w.events.iter().map(|e| e.r#type.as_str()).collect::<Vec<_>>(), [ev::BOARD_DELETED], "the wait returns with it, whatever its filter");
    assert!(!w.timed_out);
}

/// board.md §2.12: deleting is idempotent: a board deleted already, or never made, answers `deleted` false, takes no
/// revision and is not made by it; `board` must name the connection's board; it needs `manage`.
#[test]
fn delete_is_idempotent_named_and_needs_manage() {
    let s = board_or_skip!("grants");
    let main = s.person();
    let side = s.on_board("side", None).expect("Open side");
    side.say("dev", "x");
    assert_fails(delete(&side, "main"), "invalid", "field");
    assert_fails(delete(&side, ""), "invalid", "field");
    // A profile narrowed to read and post may not delete it.
    side.put_grant(pb::Grant { principal: actor_name(&side.actor()), profile: "ro".into(), pattern: "*".into(), verbs: vec!["read".into(), "post".into()], ..Default::default() })
        .expect("grant");
    let ro = s.on_board("side", Some("ro")).expect("Open as ro");
    let f = assert_fails(delete(&ro, "side"), "forbidden", "manage");
    assert_eq!(f.error.verb.as_deref(), Some("manage"));
    assert!(delete(&side, "side").expect("DeleteBoard").deleted);
    let head = main.now().revision;
    let again = delete(&side, "side").expect("again");
    assert!(!again.deleted, "deleted already: nothing to delete");
    assert_eq!(again.header.expect("header").revision, head, "and no revision taken");
    let never = unopened(&s, "never");
    assert!(!delete(&never, "never").expect("never made").deleted);
    assert_fails(channels(&never), "not-found", "board");
}

/// board.md §2.12: `main` is deleted like any other board but a project always has it: right after, it is empty,
/// with the implicit grant only, and calls on it go on; deleting an empty `main` again changes nothing.
#[test]
fn deleting_main_leaves_an_empty_main() {
    let s = board_or_skip!("grants");
    let main = s.person();
    let side = s.on_board("side", None).expect("Open side");
    let kept = side.say("dev", "side stays");
    let old = main.say("dev", "on main");
    main.put_grant(pb::Grant { principal: "*".into(), pattern: "dev".into(), verbs: vec!["read".into()], ..Default::default() }).expect("grant");
    assert!(delete(&main, "main").expect("DeleteBoard main").deleted);
    assert!(channels(&main).expect("main still answers").channels.is_empty());
    assert_fails(get(&main, &old.id), "not-found", "item");
    main.say("dev", "fresh: the grant on dev went with the board");
    assert_eq!(get(&side, &kept.id).expect("side's item").item.expect("item").text, "side stays");
    let main2 = unopened(&s, "main");
    assert!(delete(&main2, "main").expect("again").deleted, "something was posted since");
    let head = main.now().revision;
    assert!(!delete(&main2, "main").expect("once more").deleted, "an empty main: nothing to delete");
    assert_eq!(main.now().revision, head);
}
