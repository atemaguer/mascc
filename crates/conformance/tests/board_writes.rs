//! The board: idempotency and conditional writes (spec/board.md §4.1, §4.2). Every test skips while
//! `mascc board serve` is not built (src/board.rs).

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;

fn keyed(channel: &str, text: &str, key: &str) -> pb::PostRequest {
    pb::PostRequest { channel: channel.into(), item: Some(note(text)), idempotency_key: key.into(), ..Default::default() }
}

fn after(channel: &str, text: &str, cursor: &str) -> pb::PostRequest {
    pb::PostRequest { channel: channel.into(), item: Some(note(text)), after: Some(cursor.into()), ..Default::default() }
}

/// board.md §4.1: the same key with the same request gives the same answer again, `header.replayed` true, and writes
/// nothing.
#[test]
fn the_same_key_and_request_replays_the_answer() {
    let b = board_or_skip!();
    let fx = b.agent("fx");
    let first = fx.post_req(keyed("dev", "once", "k-1")).expect("post");
    assert!(!header(&first.header).replayed);
    let before = fx.now();
    let again = fx.post_req(keyed("dev", "once", "k-1")).expect("the retry");
    assert!(header(&again.header).replayed, "{again:?}");
    assert_eq!(again.item.as_ref().map(|i| &i.id), first.item.as_ref().map(|i| &i.id), "the same answer");
    assert!(fx.events_after(&before.cursor).is_empty(), "nothing written");
    assert_eq!(fx.channel_items("dev").len(), 1);
}

/// board.md §4.1: the same key with another request fails `conflict` reason `idempotency-key-reused`; another key is
/// another write.
#[test]
fn the_same_key_with_another_request_conflicts() {
    let b = board_or_skip!();
    let fx = b.agent("fx");
    fx.post_req(keyed("dev", "once", "k-1")).expect("post");
    assert_fails(fx.post_req(keyed("dev", "other text", "k-1")), "conflict", "idempotency-key-reused");
    assert_fails(fx.post_req(keyed("ops", "once", "k-1")), "conflict", "idempotency-key-reused");
    // Another text: the same text again would be an identical item, dropped by the duplicate rule (§7.7).
    assert!(fx.post_req(keyed("dev", "once more", "k-2")).is_ok());
    assert_eq!(fx.channel_items("dev").len(), 2);
    // Without a key a retry may write twice: two posts.
    let fx2 = b.agent("fx2");
    fx2.say("ops", "no key");
    fx2.say("ops", "no key, again");
    assert_eq!(fx2.channel_items("ops").len(), 2);
}

/// board.md §4.1, §4.3: a key is at most 128 bytes; a longer one fails `invalid` reason `too-large`.
#[test]
fn a_key_is_at_most_128_bytes() {
    let b = board_or_skip!();
    let fx = b.agent("fx");
    assert!(fx.post_req(keyed("dev", "x", &"k".repeat(128))).is_ok());
    assert_fails(fx.post_req(keyed("dev", "y", &"k".repeat(129))), "invalid", "too-large");
}

/// board.md §4.1: a key is scoped to the tenant, project, principal and profile: two agents of one person (two
/// profiles of the one local principal) and the person itself never share a key, and each gets its own write.
#[test]
fn keys_are_per_profile() {
    let b = board_or_skip!();
    let (me, fx, gx) = (b.person(), b.agent("fx"), b.agent("gx"));
    let f = fx.post_req(keyed("dev", "from fx", "same-key")).expect("fx");
    let g = gx.post_req(keyed("dev", "from gx", "same-key")).expect("gx: its own scope, not a reused key");
    let m = me.post_req(keyed("dev", "from the person", "same-key")).expect("the person: its own scope");
    for r in [&f, &g, &m] {
        assert!(!header(&r.header).replayed, "{r:?}");
    }
    let ids: std::collections::BTreeSet<String> = [f, g, m].into_iter().map(|r| r.item.expect("item").id).collect();
    assert_eq!(ids.len(), 3, "three writes");
    assert_eq!(me.channel_items("dev").len(), 3);
}

/// board.md §4.1, §2.1: the boards of a project share one scope: the same key with the same request on another board
/// of the project is the first board's answer again (`replayed`), and writes nothing there.
#[test]
fn the_boards_of_a_project_share_the_keys() {
    let b = board_or_skip!();
    let fx = b.agent("fx");
    let first = fx.post_req(keyed("dev", "once", "k-boards")).expect("post on main");
    let side = b.on_board("side", Some("fx")).expect("Open board side: made on demand (§2.1)");
    let again = side.post_req(keyed("dev", "once", "k-boards")).expect("the same request on side");
    assert!(header(&again.header).replayed, "{again:?}");
    assert_eq!(again.item.map(|i| i.id), first.item.map(|i| i.id));
    // Nothing written on side: its channel `dev` was never made.
    let req = pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), ..Default::default() };
    assert_fails(side.read(req), "not-found", "channel");
}

/// board.md §4.1, §10.2: locally keys are kept as long as the store: a day and more later (by the test clock) the
/// same request is still a replay.
#[test]
fn keys_outlive_a_day_locally() {
    let b = board_or_skip!();
    let fx = b.agent("fx");
    let first = fx.post_req(keyed("dev", "once", "k-day")).expect("post");
    fx.advance(25 * 3600 * 1000);
    let again = fx.post_req(keyed("dev", "once", "k-day")).expect("the retry, 25 hours later");
    assert!(header(&again.header).replayed);
    assert_eq!(again.item.map(|i| i.id), first.item.map(|i| i.id));
}

/// board.md §4.1: locally the keys are kept as long as the store: a retry after the server restarted is still a
/// replay.
#[test]
fn keys_survive_a_restart() {
    let b = board_or_skip!();
    let first = b.agent("fx").post_req(keyed("dev", "once", "k-restart")).expect("post");
    let b = b.restart(&[]);
    let fx = b.agent("fx");
    let again = fx.post_req(keyed("dev", "once", "k-restart")).expect("the retry after a restart");
    assert!(header(&again.header).replayed);
    assert_eq!(again.item.map(|i| i.id), first.item.map(|i| i.id));
    assert_eq!(fx.channel_items("dev").len(), 1);
}

/// board.md §4.1: every call that creates something takes a key: reply, task create, plan, link and schema
/// registration replay too.
#[test]
fn every_creating_call_replays() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let root = me.say("dev", "root");
    let reply = |text: &str| {
        let req = pb::ReplyRequest { to_item: root.id.clone(), item: Some(note(text)), idempotency_key: "r".into(), ..Default::default() };
        me.reply_req(req)
    };
    let r1 = reply("r").expect("reply");
    let r2 = reply("r").expect("replay");
    assert!(header(&r2.header).replayed);
    assert_eq!(r1.item.map(|i| i.id), r2.item.map(|i| i.id));
    assert_fails(reply("other"), "conflict", "idempotency-key-reused");

    let task = || {
        let req = pb::CreateTaskRequest { channel: "dev".into(), task: Some(task_draft("t")), idempotency_key: "t".into() };
        me.call(|mut c| async move { c.create_task(req).await })
    };
    let t1 = task().expect("task");
    let t2 = task().expect("replay");
    assert!(header(&t2.header).replayed);
    let tid = t1.task.as_ref().map(|t| t.id.clone()).expect("id");
    assert_eq!(t2.task.map(|t| t.id), Some(tid.clone()));
    assert_eq!(me.list_tasks(pb::ListTasksRequest::default()).expect("ListTasks").tasks.len(), 1);

    let plan = || {
        let req = pb::PlanTasksRequest {
            channel: "dev".into(),
            tasks: vec![pb::PlannedTask { key: "a".into(), task: Some(task_draft("a")) }],
            edges: vec![],
            idempotency_key: "p".into(),
        };
        me.plan(req)
    };
    let p1 = plan().expect("plan");
    let p2 = plan().expect("replay");
    assert!(header(&p2.header).replayed);
    assert_eq!(p1.ids, p2.ids);

    let link = || {
        let req = pb::LinkRequest { from_item: root.id.clone(), to_item: tid.clone(), r#type: "related".into(), data: None, idempotency_key: "l".into() };
        me.call(|mut c| async move { c.link(req).await })
    };
    let l1 = link().expect("link");
    let l2 = link().expect("replay");
    assert!(header(&l2.header).replayed);
    assert_eq!(l1.edge.map(|e| e.id), l2.edge.map(|e| e.id));

    let schema = || {
        let req = pb::RegisterSchemaRequest {
            name: "x.s".into(),
            version: 1,
            document: Some(json_struct(&serde_json::json!({"type": "object"}))),
            idempotency_key: "s".into(),
        };
        me.call(|mut c| async move { c.register_schema(req).await })
    };
    schema().expect("register");
    assert!(header(&schema().expect("replay").header).replayed);
}

/// board.md §4.2: `after` on a post: if the channel has items after the cursor or item id, the post fails `conflict`
/// reason `newer` with their ids; else it applies.
#[test]
fn after_on_a_post_fails_when_the_channel_moved() {
    let b = board_or_skip!();
    let me = b.person();
    let a = me.say("dev", "a");
    let bb = me.say("dev", "b");
    let before = me.now();
    let f = assert_fails(me.post_req(after("dev", "c", &a.id)), "conflict", "newer");
    assert_eq!(f.error.newer, vec![bb.id.clone()], "the ids of the items posted since: {f:?}");
    assert!(me.events_after(&before.cursor).is_empty(), "nothing written");
    let r = me.post_req(after("dev", "c", &bb.id)).expect("nothing newer than b");
    // A write's own cursor works as well as an id; other channels do not count.
    me.say("ops", "elsewhere");
    assert!(me.post_req(after("dev", "d", &header(&r.header).cursor)).is_ok(), "another channel's post is not newer");
}

/// board.md §4.2, §8.3: `after` is a position: an item id from another channel is the position after it, and newer
/// items are still counted in the post's channel.
#[test]
fn after_names_a_position_anywhere_on_the_board() {
    let b = board_or_skip!();
    let me = b.person();
    let elsewhere = me.say("ops", "a marker in another channel");
    let later = me.say("dev", "posted after the marker");
    let f = assert_fails(me.post_req(after("dev", "x", &elsewhere.id)), "conflict", "newer");
    assert_eq!(f.error.newer, vec![later.id.clone()], "{f:?}");
    assert!(me.post_req(after("dev", "y", &later.id)).is_ok());
}

/// board.md §4.2: `newer` lists at most 16 ids.
#[test]
fn newer_lists_at_most_16_ids() {
    let b = board_or_skip!();
    let me = b.person();
    let first = me.say("dev", "first");
    for i in 0..20 {
        me.say("dev", &format!("{i}"));
    }
    let f = assert_fails(me.post_req(after("dev", "late", &first.id)), "conflict", "newer");
    assert_eq!(f.error.newer.len(), 16, "{f:?}");
}

/// board.md §4.2: `after` on a reply means "nothing newer in this thread": a new root in the channel does not fail
/// it, a reply in the thread does; and on a post, a reply in the channel counts.
#[test]
fn after_on_a_reply_is_per_thread() {
    let b = board_or_skip!();
    let me = b.person();
    let root = me.say("dev", "root");
    let r1 = me.answer(&root.id, "r1");
    let other = me.say("dev", "another root");
    let req =
        |text: &str, cursor: &str| pb::ReplyRequest { to_item: root.id.clone(), item: Some(note(text)), after: Some(cursor.into()), ..Default::default() };
    let r2 = me.reply_req(req("r2", &r1.id)).expect("the channel moved, the thread did not");
    let f = assert_fails(me.reply_req(req("r3", &r1.id)), "conflict", "newer");
    assert_eq!(f.error.newer, vec![r2.item.as_ref().expect("r2").id.clone()], "{f:?}");
    // On the channel, after r1: `other` and r2 are newer.
    let f = assert_fails(me.post_req(after("dev", "x", &r1.id)), "conflict", "newer");
    let mut newer = f.error.newer.clone();
    newer.sort();
    let mut want = vec![other.id, r2.item.expect("r2").id];
    want.sort();
    assert_eq!(newer, want);
}

/// board.md §4.2: the check and the write are one transaction: of concurrent posts with the same `after`, exactly one
/// applies; the others are told of it.
#[test]
fn concurrent_posts_after_one_cursor_have_one_winner() {
    let b = board_or_skip!();
    let me = b.person();
    let base = me.say("dev", "base");
    let n = 8;
    let agents: Vec<Board> = (0..n).map(|i| b.agent(&format!("a{i}"))).collect();
    let results = at_once(n, |i| agents[i].post_req(after("dev", &format!("from a{i}"), &base.id)));
    let won: Vec<&pb::PostResponse> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    assert_eq!(won.len(), 1, "exactly one: {results:?}");
    let id = won[0].item.as_ref().expect("item").id.clone();
    for r in results.into_iter().filter(|r| r.is_err()) {
        let f = assert_fails(r, "conflict", "newer");
        assert_eq!(f.error.newer, vec![id.clone()]);
    }
    assert_eq!(me.channel_items("dev").len(), 2);
}

/// board.md §4.2: `if_revision` on edit and delete fails `conflict` reason `revision` with the item's revision now,
/// and applies nothing.
#[test]
fn if_revision_guards_edit_and_delete() {
    let b = board_or_skip!();
    let me = b.person();
    let it = me.say("dev", "v1");
    let v2 = me.edit(pb::EditRequest { item: it.id.clone(), text: Some("v2".into()), ..Default::default() }).expect("edit").item.expect("item");
    let stale = pb::EditRequest { item: it.id.clone(), text: Some("v3".into()), if_revision: Some(it.revision), ..Default::default() };
    let f = assert_fails(me.edit(stale), "conflict", "revision");
    assert_eq!(f.error.current_revision, Some(v2.revision));
    let f = assert_fails(me.delete(&it.id, Some(it.revision)), "conflict", "revision");
    assert_eq!(f.error.current_revision, Some(v2.revision));
    let now = me.root(&it.id);
    assert_eq!((now.text.as_str(), now.deleted), ("v2", false), "nothing applied");
    let fresh = pb::EditRequest { item: it.id.clone(), text: Some("v3".into()), if_revision: Some(v2.revision), ..Default::default() };
    assert!(me.edit(fresh).is_ok());
}

/// board.md §4.2, §5.3: `if_revision` on the task calls.
#[test]
fn if_revision_guards_task_calls() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let t = me.new_task("dev", "t", &[]);
    me.assign(pb::AssignTaskRequest { task: t.id.clone(), max_attempts: Some(5), ..Default::default() }).expect("assign");
    let req = pb::CancelTaskRequest { task: t.id.clone(), reason: None, if_revision: Some(t.revision) };
    assert_fails(me.call(|mut c| async move { c.cancel_task(req).await }), "conflict", "revision");
    assert_eq!(state_of(&me.task(&t.id)), State::Open);
}
