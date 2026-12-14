//! The board: read state and following per thread (spec/board.md §7.4, §7.6, §8.6): `MarkRead`, `Follow`,
//! `Unfollow`, the unread count and `following` of `Threads`, `Inbox`'s `following` and the digest's `following`
//! section. Every test skips while `mascc board serve` is not built, or has no `inbox` part (src/board.rs).
//!
//! Locally the agents are profiles of the one person who runs the server (§9.2): `fx via <user>`, `gx via <user>`.

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;

fn thread<'a>(ts: &'a [pb::ThreadSummary], root: &str) -> &'a pb::ThreadSummary {
    ts.iter().find(|t| t.root.as_ref().is_some_and(|r| r.id == root)).unwrap_or_else(|| panic!("thread {root} in {ts:?}"))
}

fn unread(b: &Board, channel: &str, root: &str) -> i64 {
    thread(&b.threads(channel), root).unread
}

fn following(b: &Board, channel: &str, root: &str) -> bool {
    thread(&b.threads(channel), root).following
}

fn section<'a>(r: &'a pb::InboxResponse, name: &str) -> Vec<&'a str> {
    let d = r.digest.as_ref().expect("a digest");
    d.sections.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("section {name} in {d:?}")).items.iter().map(|i| i.id.as_str()).collect()
}

fn id(i: &Option<pb::Item>) -> String {
    i.as_ref().expect("an item").id.clone()
}

/// board.md §7.4, §8.6: a thread's unread count is its items after the later of the caller's read cursors in the
/// channel and in the thread, not written by the caller. `MarkRead` takes any item of the thread, a cursor or an
/// item id (none: the thread's last item), moves forward only, and back takes no revision.
#[test]
fn a_threads_unread_count_and_mark_read() {
    let b = board_or_skip!("core", "inbox");
    let (me, fx, gx) = (b.person(), b.agent("fx"), b.agent("gx"));
    let root = fx.say("dev", "the root");
    let r1 = id(&gx.reply(&root.id, note("one")).expect("reply").item);
    let other = fx.say("dev", "another thread");
    assert_eq!(unread(&me, "dev", &root.id), 2, "root and reply");
    assert_eq!(unread(&fx, "dev", &root.id), 1, "its own root is not unread");
    assert_eq!(unread(&gx, "dev", &root.id), 1, "its own reply is not unread");
    let m = me.mark_read(&r1, Some(&root.id)).expect("MarkRead");
    assert_eq!((m.thread.as_str(), m.channel.as_str(), m.unread), (root.id.as_str(), "dev", 1), "a reply's id names its thread");
    assert!(!m.cursor.is_empty());
    let m = me.mark_read(&root.id, Some(&r1)).expect("MarkRead");
    assert_eq!(m.unread, 0);
    assert_eq!(unread(&me, "dev", &other.id), 1, "other threads are not touched");
    let back = me.mark_read(&root.id, Some(&root.id)).expect("MarkRead back");
    assert_eq!(back.cursor, m.cursor, "never back");
    let h = back.header.expect("header");
    assert_eq!(h.revision, me.now().revision, "back takes no revision");
    me.reply(&root.id, note("mine")).expect("reply");
    assert_eq!(unread(&me, "dev", &root.id), 0, "its own reply is not unread");
    let r3 = id(&fx.reply(&root.id, note("three")).expect("reply").item);
    assert_eq!(unread(&me, "dev", &root.id), 1);
    assert_eq!(me.mark_read(&root.id, None).expect("MarkRead to the end").unread, 0);
    // The channel's read cursor counts too.
    fx.reply(&root.id, note("four")).expect("reply");
    let rc = pb::ReadCursor { channel: "dev".into(), cursor: b.person().now().cursor };
    me.ack(pb::AckInboxRequest { read_cursors: vec![rc], ..Default::default() }).expect("ack");
    assert_eq!(unread(&me, "dev", &root.id), 0);
    assert_eq!(unread(&me, "dev", &other.id), 0);
    let _ = r3;
}

/// board.md §7.4, §11: an unknown thread is `not-found`; a cursor that is neither a cursor nor an item id `invalid`.
#[test]
fn mark_read_and_follow_of_an_unknown_thread_fail() {
    let b = board_or_skip!("core", "inbox");
    let me = b.person();
    assert_fails(me.mark_read("no-such-item", None), "not-found", "");
    assert_fails(me.follow("no-such-item"), "not-found", "");
    assert_fails(me.unfollow("no-such-item"), "not-found", "");
    let root = me.say("dev", "a root");
    assert_fails(me.mark_read(&root.id, Some("no-such-cursor")), "invalid", "cursor");
}

/// board.md §7.4, §7.6: marking a thread read clears the caller's mentions there (only there) and takes its items
/// out of the digest; the channel's `unread` stays by the channel's cursor.
#[test]
fn marking_a_thread_read_clears_its_mentions_and_digest() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let a = id(&fx.post("dev", draft_to("note", "a", &[gx.actor()])).expect("post").item);
    fx.reply(&a, draft_to("note", "a1", &[gx.actor()])).expect("reply");
    let c = id(&fx.post("dev", draft_to("note", "c", &[gx.actor()])).expect("post").item);
    let i = gx.inbox_all();
    assert_eq!(i.mentions, 3);
    gx.mark_read(&a, None).expect("MarkRead");
    let i = gx.inbox_all();
    assert_eq!(i.mentions, 1, "the thread's mentions are cleared, the other thread's stay");
    let items: Vec<String> = i.digest.as_ref().expect("digest").sections.iter().flat_map(|s| s.items.iter().map(|i| i.id.clone())).collect();
    assert_eq!(items, vec![c.clone()], "the thread's items are out of the digest");
    let req = pb::ChannelsRequest { prefix: String::new() };
    let chans = gx.ok("Channels", |mut cl| async move { cl.channels(req).await }).channels;
    let dev = chans.iter().find(|ch| ch.name == "dev").expect("dev");
    assert_eq!((dev.unread, dev.mentions), (3, 1), "the channel's unread is by its own cursor");
    let a2 = id(&fx.reply(&a, note("a2")).expect("reply").item);
    assert!(section(&gx.inbox_all(), "following").contains(&a2.as_str()), "a new reply is unread again");
}

/// board.md §7.4, §7.5, §7.6: the author of a root or reply and the actors an item is addressed to follow the thread;
/// a follower is not woken by its items but gets them in the digest's `following` section, and the thread in
/// `Inbox`'s `following` (newest activity first) while it has unread items.
#[test]
fn authors_and_addressees_follow_a_thread() {
    let b = board_or_skip!("core", "inbox");
    let (me, fx, gx) = (b.person(), b.agent("fx"), b.agent("gx"));
    let root = fx.say("dev", "a question for the team");
    let other = gx.say("dev", "unrelated");
    assert!(following(&fx, "dev", &root.id), "the author follows");
    assert!(!following(&gx, "dev", &root.id));
    assert!(!following(&me, "dev", &root.id));
    let r = gx.reply(&root.id, draft_to("note", "an idea", &[me.actor()])).expect("reply");
    let reply = id(&r.item);
    assert!(following(&gx, "dev", &root.id), "a replier follows");
    assert!(following(&me, "dev", &root.id), "an addressee follows");
    let fa = fx.actor();
    assert!(r.deliveries.iter().all(|d| !d.actor.as_ref().is_some_and(|a| same_actor(a, &fa))), "following does not wake: {:?}", r.deliveries);
    let i = fx.inbox_all();
    assert!(i.wakes.is_empty(), "{:?}", i.wakes);
    assert_eq!(section(&i, "following"), vec![reply.as_str()]);
    assert!(section(&i, "evidence-notes").contains(&other.id.as_str()), "others' threads stay in evidence-notes");
    assert_eq!(i.following.len(), 1, "{:?}", i.following);
    let t = &i.following[0];
    assert_eq!((id(&t.root), id(&t.last), t.unread, t.following), (root.id.clone(), reply.clone(), 1, true));
    fx.mark_read(&root.id, None).expect("MarkRead");
    assert!(fx.inbox_all().following.is_empty(), "read: no longer listed");
    let t2 = fx.say("ops", "second");
    gx.reply(&t2.id, note("re second")).expect("reply");
    gx.reply(&root.id, note("re first")).expect("reply");
    let listed: Vec<String> = fx.inbox_all().following.iter().map(|t| id(&t.root)).collect();
    assert_eq!(listed, vec![root.id.clone(), t2.id.clone()], "newest activity first");
}

/// board.md §7.4: `Unfollow` stays, whatever the caller writes or is addressed in the thread later, until `Follow`;
/// following or unfollowing twice takes no revision; unfollowing a thread never followed keeps the caller out.
#[test]
fn unfollow_sticks_until_follow() {
    let b = board_or_skip!("core", "inbox");
    let (me, fx, gx) = (b.person(), b.agent("fx"), b.agent("gx"));
    let root = fx.say("dev", "root");
    let u = fx.unfollow(&root.id).expect("Unfollow");
    assert!(!u.following);
    let u2 = fx.unfollow(&root.id).expect("Unfollow again");
    assert_eq!(u2.header.expect("header").revision, me.now().revision, "twice: no revision");
    fx.reply(&root.id, note("my own reply")).expect("reply");
    gx.reply(&root.id, draft_to("note", "to fx", &[fx.actor()])).expect("reply");
    assert!(!following(&fx, "dev", &root.id), "unfollowed stays unfollowed");
    let i = fx.inbox_all();
    assert!(i.following.is_empty());
    assert!(section(&i, "following").is_empty());
    let f = fx.follow(&root.id).expect("Follow");
    assert!(f.following);
    assert_eq!(f.reason, "follow");
    let f2 = fx.follow(&root.id).expect("Follow again");
    assert_eq!(f2.header.expect("header").revision, f.header.expect("header").revision, "twice: no revision");
    assert_eq!(fx.inbox_all().following.len(), 1);
    let t = gx.say("dev", "elsewhere");
    me.unfollow(&t.id).expect("Unfollow a thread never followed");
    gx.reply(&t.id, draft_to("ask", "ada?", &[me.actor()])).expect("reply");
    assert!(!following(&me, "dev", &t.id));
}
