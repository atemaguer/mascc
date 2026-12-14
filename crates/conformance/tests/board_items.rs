//! The board: items, threads and channels (spec/board.md §2.2–§2.4, §3.1–§3.4, §8.6, §10.3). Every test skips while
//! `mascc board serve` is not built (src/board.rs).

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;

fn ch_read(scope: pb::read_request::Scope, after: Option<&str>, before: Option<&str>, limit: Option<i32>) -> pb::ReadRequest {
    pb::ReadRequest { scope: Some(scope), after: after.map(Into::into), before: before.map(Into::into), limit, from_start: false, ..Default::default() }
}

/// board.md §10.3, §3.2, §9.2, §2.1: Open names who serves and who the caller is: locally the OS user, a person
/// (tier `person`) without a profile, an agent (tier `agent`) under one; the implicit organisation `local`, the
/// project served, board `main` by default, and a cursor.
#[test]
fn open_names_the_caller_its_tier_and_the_board() {
    let b = board_or_skip!();
    let me = b.person();
    let o = &me.open;
    assert_eq!(o.project, PROJECT, "{o:?}");
    assert_eq!(o.board, "main", "no board named: main (§2.1): {o:?}");
    assert_eq!(o.organisation, "local", "one implicit organisation locally (§2.1): {o:?}");
    assert!(!header(&o.header).cursor.is_empty(), "Open gives the current cursor (§10.3): {o:?}");
    let caller = me.actor();
    assert!(!caller.principal.is_empty() && caller.profile.is_empty(), "{caller:?}");
    assert_eq!(caller.kind, "person", "locally the principal is the OS user, a person (§9.2): {caller:?}");
    assert_eq!(o.tier, pb::Tier::Person as i32, "a person without a profile writes at `person` (§3.2)");

    let fx = b.agent("fx");
    let a = fx.actor();
    assert_eq!((a.principal.as_str(), a.profile.as_str()), (caller.principal.as_str(), "fx"), "a profile of the same principal (§9.1): {a:?}");
    assert_eq!(fx.open.tier, pb::Tier::Agent as i32, "anyone under a profile writes at `agent` (§3.2)");
    assert_eq!(fx.name(), format!("fx via {}", caller.principal), "§1.4");
}

/// board.md §10.3, §10.4: Open with a project the server does not serve fails `not-found` reason `project`.
#[test]
fn open_with_an_unknown_project_is_not_found() {
    let b = board_or_skip!();
    let r = Board::connect(&b.socket, Some(pb::BoardOptions { project: Some("no-such-project".into()), ..Default::default() }));
    assert_fails(r.map(|c| c.open), "not-found", "project");
}

/// board.md §2.2, §8.2: a channel is created by its first post (one `channel.created`, before the item's
/// `item.posted`, in the same write); every item takes the next seq of its channel, with no gaps, whatever other
/// channels do.
#[test]
fn a_first_post_creates_the_channel_and_seqs_have_no_gaps() {
    let b = board_or_skip!();
    let me = b.person();
    let start = header(&me.open.header).cursor;
    let mut dev = vec![];
    for i in 0..4 {
        dev.push(me.say("dev", &format!("dev {i}")));
        me.say("ops", &format!("ops {i}"));
    }
    for w in dev.windows(2) {
        assert_eq!(w[1].seq, w[0].seq + 1, "seq without gaps in a channel (§2.2): {:?}", dev.iter().map(|i| i.seq).collect::<Vec<_>>());
    }
    let events = me.events_after(&start);
    let created: Vec<&pb::Event> = events.iter().filter(|e| e.r#type == ev::CHANNEL_CREATED).collect();
    assert_eq!(created.len(), 2, "one channel.created per channel: {:?}", types_of(&events));
    let first_dev = events.iter().position(|e| e.r#type == ev::CHANNEL_CREATED && e.channel.as_deref() == Some("dev")).expect("dev created");
    let posted = events.iter().position(|e| e.r#type == ev::ITEM_POSTED && e.subject == dev[0].id).expect("the first post's event");
    assert!(first_dev < posted, "channel.created comes before the first item.posted");
    assert_eq!(events[first_dev].revision, events[posted].revision, "one write: one revision (§2.10)");
    let channels = me.ok("Channels", |mut c| async move { c.channels(pb::ChannelsRequest::default()).await }).channels;
    let d = channels.iter().find(|c| c.name == "dev").expect("dev is listed");
    assert_eq!(d.last_seq, dev[3].seq, "{d:?}");
}

/// board.md §2.2: a channel is one to eight segments `[a-z0-9][a-z0-9._-]*` separated by `/`, at most 128 bytes;
/// anything else fails `invalid` reason `channel`.
#[test]
fn channel_names_are_checked() {
    let b = board_or_skip!();
    let me = b.person();
    let eight = "a/b/c/d/e/f/g/h";
    let long_ok = format!("{}/{}", "a".repeat(63), "b".repeat(64));
    assert_eq!(long_ok.len(), 128);
    for good in ["dev", "dev/reviews", "a.b_c-d/e1", "0", eight, long_ok.as_str()] {
        assert!(me.post(good, note("x")).is_ok(), "{good:?} is a channel");
    }
    let too_long = format!("{}/{}", "a".repeat(64), "b".repeat(64));
    let nine = "a/b/c/d/e/f/g/h/i";
    for bad in ["", "Dev", "dev/", "/dev", "dev//x", "-dev", ".dev", "dev/_x", "dev x", "dév", nine, too_long.as_str()] {
        assert_fails(me.post(bad, note("x")), "invalid", "channel");
    }
}

/// board.md §2.3, §3.1: a thread is one level deep: a reply to a reply joins the root's thread, in the root's
/// channel, with `reply_to` naming the item it answers; a root's thread is its own id; a reply's kind is `note`.
#[test]
fn a_reply_to_a_reply_joins_the_roots_thread() {
    let b = board_or_skip!();
    let me = b.person();
    let fx = b.agent("fx");
    let root = me.say("dev", "root");
    assert_eq!(root.thread, root.id, "a root's thread is its own id");
    assert_eq!(root.reply_to, None);
    let a = fx.answer(&root.id, "a");
    let c = me.answer(&a.id, "c, to a");
    for r in [&a, &c] {
        assert_eq!(r.thread, root.id, "{r:?}");
        assert_eq!(r.channel, "dev", "{r:?}");
        assert_eq!(r.message_kind_name, "note", "a reply's kind is note unless given (§7.1)");
    }
    assert_eq!(a.reply_to.as_deref(), Some(root.id.as_str()));
    assert_eq!(c.reply_to.as_deref(), Some(a.id.as_str()), "reply_to names the item it answers");
    let ids: Vec<String> = me.thread_items(&root.id).into_iter().map(|i| i.id).collect();
    assert_eq!(ids, vec![root.id.clone(), a.id, c.id], "the thread in seq order (§8.6)");
    // A reply takes the channel's next seq too (§2.2).
    assert_eq!(c.seq, root.seq + 2);
}

/// board.md §3.1, §3.2: the server sets author, tier, seq, thread, revision and created_at; people's items have
/// hops 0; a message's kind is `note` when not given.
#[test]
fn the_server_sets_author_and_tier_from_the_credential() {
    let b = board_or_skip!();
    let me = b.person();
    let fx = b.agent("fx");
    let p = me.post("dev", pb::ItemDraft { text: "no kind".into(), ..Default::default() }).expect("post").item.expect("item");
    assert!(same_actor(p.author.as_ref().expect("an author"), &me.actor()), "{p:?}");
    assert_eq!(p.tier, pb::Tier::Person as i32);
    assert_eq!(p.message_kind_name, "note", "note when not given (§3.1)");
    assert_eq!(p.kind, "message");
    assert_eq!(p.hops, 0, "items from people have hops 0 (§7.7)");
    assert!(p.created_at > 0 && p.revision > 0 && !p.id.is_empty(), "{p:?}");
    let a = fx.say("dev", "from fx");
    assert!(same_actor(a.author.as_ref().expect("an author"), &fx.actor()), "{a:?}");
    assert_eq!(a.tier, pb::Tier::Agent as i32);
    assert_ne!(a.id, p.id);
}

/// board.md §3.1, §11: text is at most 16,384 bytes of UTF-8 (the limit `Open` reports), a task's title at most 256
/// bytes; over a limit fails `invalid` reason `too-large`, and nothing is written.
#[test]
fn text_and_title_limits() {
    let b = board_or_skip!();
    let me = b.person();
    let limit = match me.limits().text_bytes {
        0 => 16_384,
        n => n as usize,
    };
    assert_eq!(limit, 16_384, "the default text limit (§3.1)");
    // Multi-byte characters: the limit is in bytes, not characters.
    let exact = "é".repeat(limit / 2);
    assert!(me.post("dev", note(&exact)).is_ok(), "exactly the limit");
    let before = me.now().revision;
    assert_fails(me.post("dev", note(&format!("{exact}x"))), "invalid", "too-large");
    assert_eq!(me.now().revision, before, "a refused write writes nothing");
    assert_eq!(me.channel_items("dev").len(), 1);
}

/// board.md §3.1 (tasks): a task's title is one line of at most 256 bytes.
#[test]
fn a_task_title_is_at_most_256_bytes() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    assert!(me.create_task("dev", task_draft(&"t".repeat(256))).is_ok());
    assert_fails(me.create_task("dev", task_draft(&"t".repeat(257))), "invalid", "too-large");
}

/// board.md §3.3: at most 64 refs per item; kinds are an open set (an unknown kind is kept and returned).
#[test]
fn refs_are_an_open_set_with_a_limit() {
    let b = board_or_skip!();
    let me = b.person();
    let target = me.say("dev", "target");
    let mut refs: Vec<pb::Ref> = (0..63).map(|i| pb::Ref { kind: "file".into(), value: format!("src/f{i}.rs:1-2"), repo: Some("mascc".into()) }).collect();
    refs.push(pb::Ref { kind: "jira".into(), value: "ABC-1".into(), repo: None });
    let ok = me.post("dev", pb::ItemDraft { refs: refs.clone(), ..note("64 refs") }).expect("64 refs").item.expect("item");
    assert_eq!(ok.refs.len(), 64);
    assert!(ok.refs.iter().any(|r| r.kind == "jira" && r.value == "ABC-1"), "an unknown kind is kept: {:?}", ok.refs.last());
    refs.push(pb::Ref { kind: "item".into(), value: target.id.clone(), repo: None });
    assert_fails(me.post("dev", pb::ItemDraft { refs, ..note("65 refs") }), "invalid", "too-large");
}

/// board.md §3.4, §8.2: an edit by the author changes the text, takes the next revision, sets edited_at and appends
/// `item.edited` with the item after the change; seq, thread and author stay.
#[test]
fn an_edit_takes_a_revision_and_appends_item_edited() {
    let b = board_or_skip!();
    let me = b.person();
    let it = me.say("dev", "first");
    let cursor = me.now().cursor;
    let req = pb::EditRequest { item: it.id.clone(), text: Some("second".into()), ..Default::default() };
    let r = me.edit(req).expect("edit");
    let e = r.item.expect("item");
    assert_eq!(e.text, "second");
    assert!(e.revision > it.revision, "{} > {}", e.revision, it.revision);
    assert_eq!(e.revision, header(&r.header).revision, "the item's revision is the edit's");
    assert!(e.edited_at.is_some());
    assert_eq!((e.seq, &e.thread, &e.id), (it.seq, &it.thread, &it.id));
    let events = me.events_after(&cursor);
    assert_eq!(types_of(&events), vec![ev::ITEM_EDITED.to_string()], "one event: item.edited");
    assert_eq!(event_item(&events[0]).map(|i| i.text.as_str()), Some("second"), "the item after the change");
    // Unset fields keep their value; replace_refs with nothing empties the refs.
    let req = pb::EditRequest { item: it.id.clone(), title: Some("t".into()), ..Default::default() };
    assert_eq!(me.edit(req).expect("edit").item.expect("item").text, "second");
}

/// board.md §3.4, §8.6: a delete leaves a tombstone: id, channel, seq, thread, author kept; title, text, data and refs
/// emptied; `deleted` true; replies stay; `Read` includes it. Editing, deleting or reacting to a tombstone fails
/// `not-found` reason `deleted`.
#[test]
fn a_delete_leaves_a_tombstone() {
    let b = board_or_skip!();
    let me = b.person();
    let fx = b.agent("fx");
    let root = me
        .post(
            "dev",
            pb::ItemDraft {
                title: "title".into(),
                refs: vec![pb::Ref { kind: "url".into(), value: "https://x.invalid".into(), repo: None }],
                ..note("secret text")
            },
        )
        .expect("post")
        .item
        .expect("item");
    let reply = fx.answer(&root.id, "a reply");
    let cursor = me.now().cursor;
    let t = me.delete(&root.id, None).expect("delete").item.expect("item");
    assert!(t.deleted);
    assert_eq!((t.id.as_str(), t.channel.as_str(), t.seq, t.thread.as_str()), (root.id.as_str(), "dev", root.seq, root.id.as_str()));
    assert!(same_actor(t.author.as_ref().expect("author"), &me.actor()));
    assert!(t.title.is_empty() && t.text.is_empty() && t.refs.is_empty() && t.data.is_empty(), "emptied: {t:?}");
    assert_eq!(types_of(&me.events_after(&cursor)), vec![ev::ITEM_DELETED.to_string()]);
    let items = me.thread_items(&root.id);
    assert_eq!(items.len(), 2, "the tombstone and the reply stay: {items:?}");
    assert!(items[0].deleted && items[0].text.is_empty(), "the tombstone, emptied: {:?}", items[0]);
    assert_eq!(items[1].id, reply.id);
    assert!(me.channel_items("dev").iter().any(|i| i.id == root.id && i.deleted), "Read includes tombstones (§8.6)");
    assert_fails(me.edit(pb::EditRequest { item: root.id.clone(), text: Some("x".into()), ..Default::default() }), "not-found", "deleted");
    assert_fails(me.delete(&root.id, None), "not-found", "deleted");
    assert_fails(me.react(&root.id, "+1", false), "not-found", "deleted");
    // A reply to a tombstone's thread is still a reply (replies stay).
    assert!(fx.reply(&root.id, note("still here")).is_ok());
}

/// board.md §3.4, §10.4: a task cannot be deleted (`wrong-state`): it is canceled instead.
#[test]
fn a_task_cannot_be_deleted() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let t = me.new_task("dev", "keep me", &[]);
    assert_fails(me.delete(&t.id, None), "wrong-state", "");
    assert!(!me.root(&t.id).deleted);
}

/// board.md §3.4: a reaction is added and removed per actor; at most 32 bytes.
#[test]
fn reactions_per_actor() {
    let b = board_or_skip!();
    let me = b.person();
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let it = me.say("dev", "react to me");
    fx.react(&it.id, "+1", false).expect("react");
    gx.react(&it.id, "+1", false).expect("react");
    fx.react(&it.id, "+1", false).expect("again: still one reaction of fx");
    gx.react(&it.id, "eyes", false).expect("react");
    let r = me.root(&it.id).reactions;
    let plus = r.iter().find(|r| r.reaction == "+1").expect("+1");
    assert_eq!(plus.actors.len(), 2, "{r:?}");
    let after = fx.react(&it.id, "+1", true).expect("remove").item.expect("item");
    let plus = after.reactions.iter().find(|r| r.reaction == "+1").expect("+1 by gx");
    assert_eq!(plus.actors.len(), 1);
    assert!(same_actor(&plus.actors[0], &gx.actor()), "only fx's was removed: {:?}", after.reactions);
    assert_fails(fx.react(&it.id, &"x".repeat(33), false), "invalid", "");
}

/// board.md §8.6: `Read` of a channel after a cursor or an item id, before one, or the newest `limit`, always in seq
/// order, with `more` when there are more in the direction read.
#[test]
fn read_after_before_and_newest() {
    let b = board_or_skip!();
    let me = b.person();
    let items: Vec<pb::Item> = (0..10).map(|i| me.say("dev", &format!("{i}"))).collect();
    let texts = |r: pb::ReadResponse| r.items.into_iter().map(|i| i.text).collect::<Vec<_>>();
    let ch = || pb::read_request::Scope::Channel("dev".into());
    let after = me.read(ch_read(ch(), Some(&items[2].id), None, None)).expect("read after");
    assert_eq!(texts(after), (3..10).map(|i| i.to_string()).collect::<Vec<_>>(), "after an item id: the items after it");
    let before = me.read(ch_read(ch(), None, Some(&items[4].id), None)).expect("read before");
    assert_eq!(texts(before), (0..4).map(|i| i.to_string()).collect::<Vec<_>>(), "before an item id, in seq order");
    let newest = me.read(ch_read(ch(), None, None, Some(3))).expect("newest");
    assert!(newest.more, "more items before the newest 3");
    assert_eq!(texts(newest), vec!["7", "8", "9"], "neither: the newest `limit`, in seq order");
    let page = me.read(ch_read(ch(), Some(&items[2].id), None, Some(2))).expect("a page");
    assert!(page.more);
    assert_eq!(texts(page), vec!["3", "4"], "after, with a limit: the first ones after");
    // A write's cursor works as well as an item id.
    let c = header(&me.post("dev", note("10")).expect("post").header).cursor;
    let none = me.read(ch_read(ch(), Some(&c), None, None)).expect("after the last write");
    assert!(none.items.is_empty() && !none.more, "{none:?}");
    // The read's header cursor is its snapshot: nothing posted yet after it.
    let thread = me.read(ch_read(pb::read_request::Scope::Thread(items[0].id.clone()), None, None, None)).expect("a thread");
    assert_eq!(thread.items.len(), 1);
}

/// board.md §8.6: `Threads` lists a channel's threads newest activity first, with the root, the reply count and the
/// last item.
#[test]
fn threads_newest_activity_first() {
    let b = board_or_skip!();
    let me = b.person();
    let a = me.say("dev", "a");
    let bb = me.say("dev", "b");
    let c = me.say("dev", "c");
    let r = me.answer(&a.id, "reply to a");
    let req = pb::ThreadsRequest { channel: "dev".into(), ..Default::default() };
    let t = me.ok("Threads", |mut s| async move { s.threads(req).await }).threads;
    let roots: Vec<&str> = t.iter().map(|t| t.root.as_ref().expect("root").id.as_str()).collect();
    assert_eq!(roots, vec![a.id.as_str(), c.id.as_str(), bb.id.as_str()], "newest activity first");
    assert_eq!(t[0].replies, 1);
    assert_eq!(t[0].last.as_ref().map(|l| l.id.as_str()), Some(r.id.as_str()));
    assert_eq!(t[1].replies, 0);
}

/// board.md §8.6: `Channels` lists the channels under a prefix ending in `/` (empty: all).
#[test]
fn channels_under_a_prefix() {
    let b = board_or_skip!();
    let me = b.person();
    for c in ["dev", "dev/reviews", "dev/reviews/a", "ops", "devops"] {
        me.say(c, "x");
    }
    let list = |prefix: &str| {
        let req = pb::ChannelsRequest { prefix: prefix.into() };
        let mut v: Vec<String> = me.ok("Channels", |mut s| async move { s.channels(req).await }).channels.into_iter().map(|c| c.name).collect();
        v.sort();
        v
    };
    assert_eq!(list(""), vec!["dev", "dev/reviews", "dev/reviews/a", "devops", "ops"]);
    assert_eq!(list("dev/"), vec!["dev/reviews", "dev/reviews/a"], "a prefix ending in `/` is not a string prefix");
}

/// board.md §11, §10.4: an unknown item fails `not-found` (reason `item`) for Reply, Edit, React, Label and a thread's
/// Read.
#[test]
fn unknown_items_are_not_found() {
    let b = board_or_skip!();
    let me = b.person();
    me.say("dev", "something");
    assert_fails(me.reply("no-such-item", note("x")), "not-found", "item");
    assert_fails(me.edit(pb::EditRequest { item: "no-such-item".into(), text: Some("x".into()), ..Default::default() }), "not-found", "item");
    assert_fails(me.react("no-such-item", "+1", false), "not-found", "item");
    assert_fails(me.label(pb::LabelRequest { item: "no-such-item".into(), ..Default::default() }), "not-found", "item");
    assert_fails(me.read(ch_read(pb::read_request::Scope::Thread("no-such-item".into()), None, None, None)), "not-found", "");
}

/// board.md §7.1: `accept` and `reject` only reply to a proposal, `answer` only to an ask; anything else (and any of
/// them as a root) fails `invalid` reason `kind`.
#[test]
fn reply_kinds_are_checked() {
    let b = board_or_skip!();
    let me = b.person();
    let n = me.say("dev", "a note");
    let ask = me.post("dev", draft("ask", "a question?")).expect("ask").item.expect("item");
    let prop = me.post("dev", draft("proposal", "a plan")).expect("proposal").item.expect("item");
    for k in ["accept", "reject", "answer"] {
        assert_fails(me.reply(&n.id, draft(k, "x")), "invalid", "kind");
        assert_fails(me.post("dev", draft(k, "x")), "invalid", "kind");
    }
    assert_fails(me.reply(&ask.id, draft("accept", "x")), "invalid", "kind");
    assert_fails(me.reply(&prop.id, draft("answer", "x")), "invalid", "kind");
    assert!(me.reply(&ask.id, draft("answer", "yes")).is_ok());
    assert!(me.reply(&prop.id, draft("accept", "ok")).is_ok());
}

/// board.md §7.2: a proposal's status is the latest `accept` or `reject` from its addressees; it permits nothing.
#[test]
fn a_proposals_status_is_its_latest_answer() {
    let b = board_or_skip!();
    let fx = b.agent("fx");
    let gx = b.agent("gx");
    let p = fx.post("dev", draft_to("proposal", "plan", &[gx.actor()])).expect("proposal").item.expect("item");
    assert_eq!(p.proposal_status.as_deref(), Some("open"));
    gx.reply(&p.id, draft("accept", "ok")).expect("accept");
    assert_eq!(fx.root(&p.id).proposal_status.as_deref(), Some("accepted"));
    gx.reply(&p.id, draft("reject", "on second thought")).expect("reject");
    assert_eq!(fx.root(&p.id).proposal_status.as_deref(), Some("rejected"), "the latest answer counts");
}
