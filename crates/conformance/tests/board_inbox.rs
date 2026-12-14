//! The board: inboxes, wakes, digests, budgets and brakes (spec/board.md §7). Every test skips while
//! `mascc board serve` is not built, or has no `inbox` part (src/board.rs).
//!
//! Locally the agents are profiles of the one person who runs the server (§9.2): `fx via <user>`, `gx via <user>`.
//! Debounces and brake windows are crossed with the test clock of §10.2 (`Board::advance`), not waited for.

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_millis() as i64
}

fn debounce(b: &Board) -> i64 {
    match b.limits().debounce_ms {
        0 => 3000,
        n => n,
    }
}

fn delivery_for<'a>(ds: &'a [pb::Delivery], to: &Board) -> &'a pb::Delivery {
    let a = to.actor();
    ds.iter().find(|d| d.actor.as_ref().is_some_and(|x| same_actor(x, &a))).unwrap_or_else(|| panic!("a delivery for {}: {ds:?}", to.name()))
}

fn outcome(d: &pb::Delivery) -> pb::DeliveryOutcome {
    pb::DeliveryOutcome::try_from(d.outcome).unwrap_or(pb::DeliveryOutcome::Unspecified)
}

fn wakes_in(b: &Board, thread: &str) -> Vec<pb::Wake> {
    b.inbox_all().wakes.into_iter().filter(|w| w.thread == thread).collect()
}

fn ack_wakes(b: &Board, ids: Vec<String>) {
    b.ack(pb::AckInboxRequest { wakes: ids, ..Default::default() }).expect("ack");
}

/// board.md §7.1, §7.5, §7.7: an agent's `ask` to an agent wakes it (reason `ask`, from that item) after the
/// debounce: `debounced`, not delivered before `not_before`; a `note` to it wakes nobody (`not-waking`) and is in its
/// digest.
#[test]
fn an_ask_wakes_after_the_debounce_and_a_note_does_not_wake() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let n = fx.post("dev", draft_to("note", "fyi", &[gx.actor()])).expect("note");
    assert_eq!(outcome(delivery_for(&n.deliveries, &gx)), pb::DeliveryOutcome::NotWaking);
    assert!(gx.inbox_all().wakes.is_empty(), "a note wakes nobody");
    let posted = now_ms();
    let a = fx.post("dev", draft_to("ask", "which port?", &[gx.actor()])).expect("ask");
    let ask = a.item.expect("item");
    let d = delivery_for(&a.deliveries, &gx);
    assert_eq!(outcome(d), pb::DeliveryOutcome::Debounced, "{d:?}");
    let w = wakes_in(&gx, &ask.thread);
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!((w[0].reason.as_str(), w[0].first_item.as_str()), ("ask", ask.id.as_str()));
    assert_eq!(d.wake.as_deref(), Some(w[0].id.as_str()), "the delivery names the wake");
    let db = debounce(&gx);
    assert!(w[0].not_before >= ask.created_at + db - 50, "not before the first item's time plus the debounce: {w:?}");
    if now_ms() < posted + db - 500 {
        let due = gx.inbox(pb::InboxRequest::default());
        assert!(due.wakes.iter().all(|x| x.id != w[0].id), "not delivered before not_before: {due:?}");
    }
    gx.advance(db + 200);
    let due = gx.inbox(pb::InboxRequest::default());
    assert!(due.wakes.iter().any(|x| x.id == w[0].id), "delivered once due: {due:?}");
    let digest = due.digest.expect("a digest");
    assert!(digest.sections.iter().flat_map(|s| s.items.iter()).any(|i| i.id == n.item.as_ref().expect("note").id), "the note is in the digest: {digest:?}");
}

/// board.md §7.1: a kind is an open name (`message_kind_name`), stored as given. Only a request (`ask`, `proposal`) wakes its addressees:
/// `blocker`, `decision`, `brief` and a product's own kind are names like `note`. A name that is no short token, or is
/// under `mascc.`, is `invalid` reason `kind`.
#[test]
fn a_kind_is_an_open_name_and_only_requests_wake() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let old = fx.post("dev", draft_to("blocker", "the build is broken", &[gx.actor()])).expect("blocker");
    let item = old.item.as_ref().expect("item");
    assert_eq!(item.message_kind_name, "blocker");
    assert_eq!(outcome(delivery_for(&old.deliveries, &gx)), pb::DeliveryOutcome::NotWaking, "a blocker is a name, not a request");
    for kind in ["decision", "brief", "evidence", "review.ready"] {
        let r = fx.post("dev", draft_named(kind, "a finding", &[gx.actor()])).expect("post");
        let item = r.item.as_ref().expect("item");
        assert_eq!(item.message_kind_name, kind, "stored as given");
        assert_eq!(outcome(delivery_for(&r.deliveries, &gx)), pb::DeliveryOutcome::NotWaking, "{kind}");
    }
    let ask = fx.post("dev", draft_named("ask", "which port?", &[gx.actor()])).expect("ask");
    assert_eq!(ask.item.as_ref().expect("item").message_kind_name, "ask");
    assert!(matches!(outcome(delivery_for(&ask.deliveries, &gx)), pb::DeliveryOutcome::Debounced | pb::DeliveryOutcome::Woke));
    let w = gx.inbox_all().wakes.into_iter().find(|w| w.first_item == ask.item.as_ref().expect("item").id).expect("a wake");
    assert_eq!(w.reason, "ask");
    let plain = fx.post("dev", pb::ItemDraft { text: "no kind".into(), ..Default::default() }).expect("note").item.expect("item");
    assert_eq!(plain.message_kind_name, "note");
    for bad in ["Ask", "a b", "mascc.notice", "1st"] {
        assert_fails(fx.post("dev", draft_named(bad, "x", &[])), "invalid", "kind");
    }
}

/// board.md §7.1, §7.5, §7.7: an item from a person to an agent wakes it whatever its kind (reason `person`), without
/// the debounce, and never counts towards a brake.
#[test]
fn a_persons_item_wakes_an_agent_whatever_its_kind() {
    let b = board_or_skip!("core", "inbox");
    let me = b.person();
    let fx = b.agent("fx");
    for kind in ["note", "evidence", "decision"] {
        let r = me.post("dev", draft_to(kind, "from a person", &[fx.actor()])).expect("post");
        let d = delivery_for(&r.deliveries, &fx);
        assert_eq!(outcome(d), pb::DeliveryOutcome::Woke, "{kind:?}: {d:?}");
        let item = r.item.expect("item");
        let w = fx.inbox(pb::InboxRequest::default()).wakes.into_iter().find(|w| w.thread == item.thread).unwrap_or_else(|| panic!("{kind:?}: due at once"));
        assert_eq!(w.reason, "person");
        assert_eq!(w.priority, 2);
    }
    // Over the actor-hour brake, people are never deferred.
    let limit = match me.limits().wakes_per_actor_hour {
        0 => 20,
        n => n,
    };
    for i in 0..=limit {
        let r = me.post(&format!("p{i}"), draft_to("ask", &format!("q{i}"), &[fx.actor()])).expect("ask");
        assert_eq!(outcome(delivery_for(&r.deliveries, &fx)), pb::DeliveryOutcome::Woke, "a person's item #{i} is never braked");
    }
}

/// board.md §7.5: wakes are coalesced per actor and thread: a second reason raises the count and the priority (a
/// person's item) and keeps the first item.
#[test]
fn wakes_coalesce_per_actor_and_thread() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let root = fx.post("dev", draft_to("ask", "first question", &[gx.actor()])).expect("ask").item.expect("item");
    fx.reply(&root.id, draft_to("ask", "second question", &[gx.actor()])).expect("ask");
    let w = wakes_in(&gx, &root.thread);
    assert_eq!(w.len(), 1, "one wake per actor and thread: {w:?}");
    assert_eq!((w[0].count, w[0].priority, w[0].first_item.as_str()), (2, 1, root.id.as_str()));
    b.person().reply(&root.id, draft_to("note", "look now", &[gx.actor()])).expect("a person's note");
    let w = wakes_in(&gx, &root.thread);
    assert_eq!(w.len(), 1);
    assert_eq!((w[0].count, w[0].priority, w[0].first_item.as_str()), (3, 2, root.id.as_str()), "{w:?}");
}

/// board.md §7.4, §7.5: `Inbox` changes nothing (the same wakes again: at-least-once); `AckInbox` acknowledges by id
/// (`wake.acked`), and acknowledging twice is a no-op.
#[test]
fn inbox_changes_nothing_and_ack_is_idempotent() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    fx.post("dev", draft_to("ask", "help", &[gx.actor()])).expect("ask");
    let before = gx.now();
    let one = gx.inbox_all();
    let two = gx.inbox_all();
    assert_eq!(one.wakes, two.wakes, "the same wakes again");
    assert!(gx.events_after(&before.cursor).is_empty(), "Inbox writes nothing");
    let ids: Vec<String> = one.wakes.iter().map(|w| w.id.clone()).collect();
    assert_eq!(ids.len(), 1);
    ack_wakes(&gx, ids.clone());
    assert!(gx.inbox_all().wakes.is_empty());
    ack_wakes(&gx, ids);
    let acked: Vec<pb::Event> = gx.events_after(&before.cursor).into_iter().filter(|e| e.r#type == ev::WAKE_ACKED).collect();
    assert_eq!(acked.len(), 1, "a second acknowledgement is a no-op");
}

/// board.md §7.3, §7.4, §8.6: each addressee's mention count goes up until its read cursor passes the item; read
/// cursors move forward only.
#[test]
fn mentions_and_forward_only_read_cursors() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let items: Vec<pb::Item> =
        (0..3).map(|i| fx.post("dev", draft_to("note", &format!("{i}"), &[gx.actor()])).expect("note").item.expect("item")).collect();
    assert_eq!(gx.inbox_all().mentions, 3);
    let cursor_at = |id: &str| pb::ReadCursor { channel: "dev".into(), cursor: id.into() };
    gx.ack(pb::AckInboxRequest { read_cursors: vec![cursor_at(&items[1].id)], ..Default::default() }).expect("ack to item 1");
    assert_eq!(gx.inbox_all().mentions, 1);
    gx.ack(pb::AckInboxRequest { read_cursors: vec![cursor_at(&items[0].id)], ..Default::default() }).expect("ack back");
    assert_eq!(gx.inbox_all().mentions, 1, "a read cursor never moves back");
    let channels = gx.ok("Channels", |mut c| async move { c.channels(pb::ChannelsRequest::default()).await }).channels;
    let dev = channels.iter().find(|c| c.name == "dev").expect("dev");
    assert_eq!((dev.mentions, dev.unread), (1, 1), "{dev:?}");
    let digest_cursor = gx.inbox_all().digest.expect("a digest").cursor;
    gx.ack(pb::AckInboxRequest { read_all_to: Some(digest_cursor), ..Default::default() }).expect("read all");
    assert_eq!(gx.inbox_all().mentions, 0);
    assert_eq!(fx.inbox_all().mentions, 0, "the author is not addressed");
}

/// board.md §2.2, §7.3, §7.5, §9.3: every post in a direct channel is addressed to every member but its author and
/// wakes them (reason `direct`); only members may read and post in it, always (the person too, though the local
/// default gives it every verb elsewhere); a name that is not its members sorted, at least two and distinct, fails
/// `invalid` reason `channel`.
#[test]
fn a_direct_channel_addresses_every_member_but_the_author() {
    let b = board_or_skip!("core", "inbox", "direct");
    let me = b.person();
    let (fx, gx, hx, jx) = (b.agent("fx"), b.agent("gx"), b.agent("hx"), b.agent("jx"));
    let ch = direct_channel(&[&gx.actor(), &fx.actor(), &hx.actor()]);
    let r = fx.post(&ch, note("hello both")).expect("a post in a direct channel");
    let item = r.item.expect("item");
    for m in [&gx, &hx] {
        assert!(item.to.iter().any(|a| same_actor(a, &m.actor())), "addressed to {}: {:?}", m.name(), item.to);
        let w = wakes_in(m, &item.thread);
        assert_eq!(w.len(), 1, "{}: {w:?}", m.name());
        assert_eq!(w[0].reason, "direct");
    }
    assert!(!item.to.iter().any(|a| same_actor(a, &fx.actor())), "not the author");
    assert!(wakes_in(&fx, &item.thread).is_empty());
    for outsider in [&jx, &me] {
        assert_fails(outsider.post(&ch, note("let me in")), "forbidden", "");
        assert_fails(outsider.read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel(ch.clone())), ..Default::default() }), "forbidden", "");
    }
    let pair = direct_channel(&[&fx.actor(), &gx.actor()]);
    let (lo, hi) = pair.trim_start_matches("direct/").split_once('+').expect("two members");
    for bad in [format!("direct/{hi}+{lo}"), format!("direct/{lo}+{lo}"), format!("direct/{lo}"), "direct/".to_string()] {
        assert_fails(fx.post(&bad, note("x")), "invalid", "channel");
    }
}

/// board.md §7.1, §7.5: an `accept` or `answer` wakes the author of the item it replies to (reason `reply`).
#[test]
fn an_answer_wakes_the_asker() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let p = fx.post("dev", draft_to("proposal", "plan A", &[gx.actor()])).expect("proposal").item.expect("item");
    assert_eq!(wakes_in(&gx, &p.thread)[0].reason, "proposal");
    let acc = gx.reply(&p.id, draft("accept", "ok")).expect("accept").item.expect("item");
    let w = wakes_in(&fx, &p.thread);
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!((w[0].reason.as_str(), w[0].first_item.as_str()), ("reply", acc.id.as_str()));
}

/// board.md §7.5: reactions and labels wake nobody.
#[test]
fn reactions_and_labels_wake_nobody() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let it = gx.say("dev", "mine");
    fx.react(&it.id, "+1", false).expect("react");
    fx.label(pb::LabelRequest { item: it.id.clone(), set: [("seen".to_string(), "yes".to_string())].into(), ..Default::default() }).expect("label");
    assert!(gx.inbox_all().wakes.is_empty());
}

/// board.md §7.6: a digest stays within its budget and never cuts an item: one that does not fit is counted in the
/// last section (per channel, with the cursor to read from); addressed items come first, and no section is by kind;
/// each section is by tier, then newest first; it gives the cursor it was made at.
#[test]
fn a_digest_fits_its_budget_without_cutting_items() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    fx.post("dev", draft("note", &"n".repeat(300))).expect("note");
    fx.post("dev", draft("decision", &"d".repeat(300))).expect("decision");
    let addressed = fx.post("ops", draft_to("evidence", &"e".repeat(300), &[gx.actor()])).expect("evidence").item.expect("item");
    for i in 0..5 {
        fx.post("dev", draft("note", &format!("{i}{}", "x".repeat(300)))).expect("note");
    }
    let r = gx.inbox(pb::InboxRequest { budget_bytes: Some(700), due_only: Some(false) });
    let d = r.digest.expect("a digest");
    assert!(d.bytes <= 700, "{}", d.bytes);
    let items: Vec<&pb::Item> = d.sections.iter().flat_map(|s| s.items.iter()).collect();
    assert!(!items.is_empty());
    for i in &items {
        assert!(i.text.len() >= 300, "never cut in the middle: {:?}", i.text.len());
    }
    let text: i64 = items.iter().map(|i| (i.title.len() + i.text.len()) as i64).sum();
    assert!(text <= 700, "the texts fit the budget: {text}");
    assert_eq!(d.bytes, text, "the budget counts titles and texts only (§7.6)");
    let first = &d.sections[0];
    assert_eq!(first.name, "addressed", "addressed items first: {:?}", d.sections.iter().map(|s| &s.name).collect::<Vec<_>>());
    assert_eq!(first.items[0].id, addressed.id);
    let left: i64 = d.rest.iter().map(|r| r.count).sum();
    assert_eq!(left as usize + items.len(), 8, "every item is in the digest or counted in the rest: {:?}", d.rest);
    assert!(d.rest.iter().all(|r| !r.cursor.is_empty()));
    assert!(!d.cursor.is_empty());
    let order = ["addressed", "tasks", "following", "evidence-notes"];
    let pos: Vec<usize> = d.sections.iter().map(|s| order.iter().position(|o| *o == s.name).unwrap_or(99)).collect();
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "sections in the order of §7.6: {pos:?}");
    for s in &d.sections {
        assert!(s.items.windows(2).all(|w| w[0].revision >= w[1].revision), "one tier here: newest first");
    }
}

/// board.md §7.6, §8.3: the digest's cursor is where `Wait` continues without missing anything.
#[test]
fn waiting_from_the_digests_cursor_misses_nothing() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    fx.post("dev", draft_to("note", "before", &[gx.actor()])).expect("note");
    let cursor = gx.inbox_all().digest.expect("digest").cursor;
    let after = fx.post("dev", draft_to("note", "after", &[gx.actor()])).expect("note").item.expect("item");
    let w = gx.wait_for(&cursor, pb::EventFilter { to_me: true, ..Default::default() }, 5000);
    let got: Vec<&str> = w.events.iter().filter_map(|e| event_item(e)).map(|i| i.text.as_str()).collect();
    assert_eq!(got, vec!["after"], "{:?} {after:?}", types_of(&w.events));
}

/// board.md §7.7: over the wakes-per-actor-hour brake an ask is stored and **deferred, never dropped**: its wake gets
/// a `not_before` the brake allows, and the sender is told the outcome and the brake.
#[test]
fn the_actor_hour_brake_defers_and_never_drops() {
    let b = board_or_skip!("core", "inbox");
    let gx = b.agent("gx");
    let limit = match gx.limits().wakes_per_actor_hour {
        0 => 20,
        n => n,
    } as usize;
    assert_eq!(limit, 20, "the default (§7.7)");
    // One sender per ask (each its own pair), each in its own thread: only the actor-hour brake applies.
    let senders: Vec<Board> = (0..=limit).map(|i| b.agent(&format!("s{i}"))).collect();
    let mut last = None;
    for (i, s) in senders.iter().enumerate() {
        let r = s.post(&format!("c{i}"), draft_to("ask", &format!("question {i}"), &[gx.actor()])).expect("an ask is always stored");
        let d = delivery_for(&r.deliveries, &gx).clone();
        if i < limit {
            assert!(matches!(outcome(&d), pb::DeliveryOutcome::Debounced | pb::DeliveryOutcome::Woke), "#{i}: {d:?}");
        } else {
            last = Some((r, d));
        }
    }
    let (r, d) = last.expect("the one over the limit");
    assert_eq!(outcome(&d), pb::DeliveryOutcome::Deferred, "{d:?}");
    assert_eq!(d.brake.as_deref(), Some("actor-hour"));
    let nb = d.not_before.expect("when the brake allows it");
    assert!(nb > now_ms() + 1000, "deferred to later: {nb}");
    assert!(nb <= now_ms() + 3_600_000 + 60_000, "when the oldest counted wake leaves the hour: {nb}");
    let item = r.item.expect("stored");
    assert!(gx.channel_items(&item.channel).iter().any(|i| i.id == item.id), "the item is stored");
    let w = wakes_in(&gx, &item.thread);
    assert_eq!(w.len(), 1, "the wake exists, deferred: {w:?}");
    assert_eq!(w[0].not_before, nb);
    assert_eq!(w[0].deferred_by.as_deref(), Some("actor-hour"));
    assert!(gx.inbox(pb::InboxRequest::default()).wakes.iter().all(|x| x.id != w[0].id), "not due yet");
    // An hour on (the test clock), the window has moved: the deferred wake is due, and a new ask wakes again.
    gx.advance(nb - now_ms() + 1000);
    assert!(gx.inbox(pb::InboxRequest::default()).wakes.iter().any(|x| x.id == w[0].id), "due once the brake allows it");
    let r = senders[0].post("c-later", draft_to("ask", "an hour later", &[gx.actor()])).expect("ask");
    assert!(matches!(outcome(delivery_for(&r.deliveries, &gx)), pb::DeliveryOutcome::Debounced | pb::DeliveryOutcome::Woke), "the window moved");
}

/// board.md §7.5, §7.7: the counted brakes count wakes created: asks coalesced into one pending wake count once, so
/// many asks in one thread never reach the actor-hour brake.
#[test]
fn coalesced_wakes_count_once() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let limit = match gx.limits().wakes_per_actor_hour {
        0 => 20,
        n => n,
    } as usize;
    let root = fx.post("dev", draft_to("ask", "first", &[gx.actor()])).expect("ask").item.expect("item");
    for i in 0..limit + 5 {
        let r = fx.reply(&root.id, draft_to("ask", &format!("more {i}"), &[gx.actor()])).expect("ask");
        let d = delivery_for(&r.deliveries, &gx);
        assert_ne!(outcome(d), pb::DeliveryOutcome::Deferred, "#{i}: one pending wake, counted once: {d:?}");
    }
    let w = wakes_in(&gx, &root.thread);
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!(w[0].count as usize, limit + 6);
}

/// board.md §7.7: the pair brake applies only where there is an originating task: two agents that hold no task,
/// asking each other in a channel's thread, are not braked by it.
#[test]
fn the_pair_brake_needs_an_originating_task() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let limit = match fx.limits().wakes_per_pair_task {
        0 => 3,
        n => n,
    } as usize;
    let root = fx.say("dev", "no task here");
    for i in 0..limit + 2 {
        let (from, to) = if i % 2 == 0 { (&fx, &gx) } else { (&gx, &fx) };
        let r = from.reply(&root.id, draft_to("ask", &format!("ask {i}"), &[to.actor()])).expect("ask");
        let d = delivery_for(&r.deliveries, to).clone();
        assert!(matches!(outcome(&d), pb::DeliveryOutcome::Debounced | pb::DeliveryOutcome::Woke), "#{i}: {d:?}");
        let ids = to.inbox_all().wakes.into_iter().map(|w| w.id).collect();
        ack_wakes(to, ids);
    }
}

/// board.md §7.7: over a brake every request is deferred like an ask (never dropped): a proposal, given by the enum or
/// by name.
#[test]
fn proposals_over_a_brake_are_deferred() {
    let b = board_or_skip!("core", "inbox");
    let gx = b.agent("gx");
    let limit = match gx.limits().wakes_per_actor_hour {
        0 => 20,
        n => n,
    } as usize;
    let senders: Vec<Board> = (0..limit + 2).map(|i| b.agent(&format!("s{i}"))).collect();
    for (i, s) in senders.iter().take(limit).enumerate() {
        s.post(&format!("c{i}"), draft_to("ask", "q", &[gx.actor()])).expect("ask");
    }
    for (i, (kind, s)) in [(draft_to("proposal", "over the brake", &[gx.actor()]), &senders[limit]), (draft_named("proposal", "over the brake too", &[gx.actor()]), &senders[limit + 1])].into_iter().enumerate() {
        let r = s.post(&format!("late-{i}"), kind.clone()).expect("stored");
        let d = delivery_for(&r.deliveries, &gx);
        assert_eq!(outcome(d), pb::DeliveryOutcome::Deferred, "{kind:?}: {d:?}");
        assert!(d.wake.is_some(), "{kind:?}: its wake is created, for later: {d:?}");
    }
}

/// board.md §7.7: wakes between one pair of actors per originating task are limited (both ways); the owner of the
/// task gets one notice (a `note`) at the `observed` tier for the brake.
#[test]
fn the_pair_brake_per_originating_task() {
    let b = board_or_skip!("core", "inbox", "tasks");
    let me = b.person();
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let limit = match me.limits().wakes_per_pair_task {
        0 => 3,
        n => n,
    } as usize;
    assert_eq!(limit, 3, "the default (§7.7)");
    let t = me.new_task("dev", "the originating task", &[]);
    let cursor = me.now().cursor;
    let mut outcomes = vec![];
    for i in 0..=limit {
        // Alternate the direction: the brake counts both ways. Each wake is acknowledged before the next, so that each
        // ask makes a new wake rather than coalescing into a pending one.
        let (from, to) = if i % 2 == 0 { (&fx, &gx) } else { (&gx, &fx) };
        let r = from.reply(&t.id, draft_to("ask", &format!("ask {i}"), &[to.actor()])).expect("ask");
        let d = delivery_for(&r.deliveries, to).clone();
        outcomes.push((outcome(&d), d.brake.clone()));
        let ids = to.inbox_all().wakes.into_iter().map(|w| w.id).collect();
        ack_wakes(to, ids);
    }
    for (i, (o, _)) in outcomes.iter().take(limit).enumerate() {
        assert!(matches!(o, pb::DeliveryOutcome::Debounced | pb::DeliveryOutcome::Woke), "#{i}: {outcomes:?}");
    }
    assert_eq!(outcomes[limit], (pb::DeliveryOutcome::Deferred, Some("pair-task".to_string())), "{outcomes:?}");
    let events = me.events_after(&cursor);
    let blockers: Vec<&pb::Item> = events
        .iter()
        .filter(|e| e.r#type == ev::ITEM_POSTED)
        .filter_map(event_item)
        .filter(|i| i.message_kind_name == "note" && i.tier == pb::Tier::Observed as i32 && i.to.iter().any(|a| same_actor(a, &me.actor())))
        .collect();
    assert_eq!(blockers.len(), 1, "one observed notice to the task's owner per brake and hour: {:?}", types_of(&events));
    assert_eq!(blockers[0].thread, t.id, "posted in the originating task's thread");
}

/// board.md §7.7: an item posted in answer to a wake (`caused_by`) has `hops` one more than the item that woke it; a
/// chain is braked above the hop limit (with the default, `hops` 4 still wakes and 5 is deferred an hour, brake
/// `hops`), and its items are still stored.
#[test]
fn the_hop_brake_stops_a_chain() {
    let b = board_or_skip!("core", "inbox");
    let max = match b.person().limits().max_hops {
        0 => 4,
        n => n,
    };
    assert_eq!(max, 4, "the default (§7.7)");
    // A chain of distinct agents, so that no pair brake applies: a0 asks a1, a1 (handling the wake) asks a2, ...
    let n = max as usize + 3;
    let agents: Vec<Board> = (0..n).map(|i| b.agent(&format!("h{i}"))).collect();
    let mut prev: Option<pb::Item> = None;
    let mut seen = vec![];
    for i in 0..n - 1 {
        let req = pb::PostRequest {
            channel: format!("chain{i}"),
            item: Some(draft_to("ask", &format!("hop {i}"), &[agents[i + 1].actor()])),
            caused_by: prev.as_ref().map(|p| p.id.clone()),
            ..Default::default()
        };
        let r = agents[i].post_req(req).expect("always stored");
        let item = r.item.clone().expect("item");
        assert_eq!(item.hops, i as i32, "hops counts the chain: {item:?}");
        seen.push((item.hops, outcome(delivery_for(&r.deliveries, &agents[i + 1])), delivery_for(&r.deliveries, &agents[i + 1]).brake.clone()));
        prev = Some(item);
    }
    for (h, o, brake) in &seen {
        if *h <= max {
            assert!(matches!(o, pb::DeliveryOutcome::Debounced | pb::DeliveryOutcome::Woke), "hops {h}: {seen:?}");
        } else {
            assert_eq!((*o, brake.as_deref()), (pb::DeliveryOutcome::Deferred, Some("hops")), "hops {h}: {seen:?}");
        }
    }
}

/// board.md §7.7: without `caused_by`, the chain is the newest wake of the author in that thread in the last hour
/// (acknowledged or not): a reply there has `hops` one more than the item that made it; a post elsewhere, or past the
/// hour, has 0.
#[test]
fn hops_are_inferred_from_the_authors_newest_wake() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx, hx) = (b.agent("fx"), b.agent("gx"), b.agent("hx"));
    let root = fx.post("dev", draft_to("ask", "gx?", &[gx.actor()])).expect("ask").item.expect("item");
    assert_eq!(root.hops, 0);
    let ids = gx.inbox_all().wakes.into_iter().map(|w| w.id).collect();
    ack_wakes(&gx, ids);
    let r = gx.reply(&root.id, draft_to("ask", "hx?", &[hx.actor()])).expect("ask").item.expect("item");
    assert_eq!(r.hops, 1, "gx's newest wake in the thread came from the root: {r:?}");
    let r2 = hx.reply(&root.id, draft_to("ask", "fx?", &[fx.actor()])).expect("ask").item.expect("item");
    assert_eq!(r2.hops, 2, "hx's newest wake in the thread, not acknowledged, came from gx's reply: {r2:?}");
    let elsewhere = gx.post("ops", draft_to("ask", "unrelated", &[hx.actor()])).expect("ask").item.expect("item");
    assert_eq!(elsewhere.hops, 0, "no wake of gx in that thread");
    gx.advance(3_600_000 + 1000);
    let late = gx.reply(&root.id, note("an hour later")).expect("note").item.expect("item");
    assert_eq!(late.hops, 0, "the wake is older than an hour");
}

/// board.md §7.7: an identical item (same author, channel, parent, kind, text, `to`, data) within the window is not stored again:
/// the answer is the first one, `duplicate` true. A different `to` is another item.
#[test]
fn identical_items_are_not_stored_twice() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx, hx) = (b.agent("fx"), b.agent("gx"), b.agent("hx"));
    let first = fx.post("dev", draft_to("ask", "same?", &[gx.actor()])).expect("post");
    assert!(!first.duplicate);
    let again = fx.post("dev", draft_to("ask", "same?", &[gx.actor()])).expect("post again");
    assert!(again.duplicate, "{again:?}");
    assert_eq!(again.item.as_ref().map(|i| &i.id), first.item.as_ref().map(|i| &i.id));
    assert_eq!(fx.channel_items("dev").len(), 1);
    let other = fx.post("dev", draft_to("ask", "same?", &[hx.actor()])).expect("another addressee");
    assert!(!other.duplicate);
    let by_gx = gx.post("dev", draft_to("ask", "same?", &[gx.actor()])).expect("another author");
    assert!(!by_gx.duplicate);
    assert_eq!(fx.channel_items("dev").len(), 3);
    // Past the window (the test clock), the same item is stored again.
    fx.advance(fx.limits().duplicate_window_ms.max(600_000) + 1000);
    let later = fx.post("dev", draft_to("ask", "same?", &[gx.actor()])).expect("post after the window");
    assert!(!later.duplicate, "{later:?}");
    assert_eq!(fx.channel_items("dev").len(), 4);
}

/// board.md §7.7: identical means in the same place too: the same reply from a service to two threads is stored and
/// delivered in each; to the same item again, it is the earlier one with `duplicate` true.
#[test]
fn identical_replies_to_other_threads_are_each_stored() {
    let b = board_or_skip!("core", "inbox");
    let me = b.person();
    let relay = b.agent("relay");
    let a = me.post("comments", draft_to("ask", "comment a", &[relay.actor()])).expect("a").item.expect("item");
    let c = me.post("comments", draft_to("ask", "comment c", &[relay.actor()])).expect("c").item.expect("item");
    let ra = relay.reply(&a.id, draft_to("answer", "words changed", &[me.actor()])).expect("reply a");
    let rc = relay.reply(&c.id, draft_to("answer", "words changed", &[me.actor()])).expect("reply c");
    assert!(!ra.duplicate && !rc.duplicate, "{rc:?}");
    assert_eq!(rc.item.as_ref().map(|i| i.thread.as_str()), Some(c.id.as_str()));
    let again = relay.reply(&a.id, draft_to("answer", "words changed", &[me.actor()])).expect("reply a again");
    assert!(again.duplicate, "{again:?}");
    assert_eq!(again.item.map(|i| i.id), ra.item.map(|i| i.id), "names the earlier item");
}

/// board.md §7.7: the duplicate rule is for agents and services: a person's identical items are each stored.
#[test]
fn a_persons_identical_items_are_each_stored() {
    let b = board_or_skip!("core", "inbox");
    let me = b.person();
    let fx = b.agent("fx");
    let first = me.post("dev", draft_to("note", "+1", &[fx.actor()])).expect("post");
    let again = me.post("dev", draft_to("note", "+1", &[fx.actor()])).expect("post again");
    assert!(!again.duplicate, "{again:?}");
    assert_ne!(again.item.map(|i| i.id), first.item.map(|i| i.id));
    assert_eq!(me.channel_items("dev").len(), 2);
}

/// board.md §6.1, §7.5: claiming a task wakes the claimant with the task's root, its brief (reason `brief`); an item
/// of kind `brief` in its thread is a name like any.
#[test]
fn a_claim_wakes_the_claimant_with_the_task() {
    let b = board_or_skip!("core", "inbox", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.new_task("dev", "t", &[]);
    me.reply(&t.id, draft("brief", "objective, scope, output, command")).expect("brief");
    fx.hold(&t.id);
    let w = wakes_in(&fx, &t.id);
    assert!(w.iter().any(|w| w.reason == "brief" && w.first_item == t.id), "{w:?}");
}

/// board.md §6.1, §7.5: an item never wakes its author: claiming a task whose root the claimant wrote (no brief)
/// creates no wake.
#[test]
fn a_claim_does_not_wake_the_claimant_with_its_own_root() {
    let b = board_or_skip!("core", "inbox", "tasks");
    let relay = b.agent("relay");
    let t = relay.new_task("dev", "my person's work", &[]);
    relay.hold(&t.id);
    let w = wakes_in(&relay, &t.id);
    assert!(w.is_empty(), "{w:?}");
}

/// board.md §6.7, §7.5: a claim `mascc task run` takes under a profile (`--profile wb`: `wb via <person>`) wakes that
/// profile with the brief, not the person who ran it; one it takes as the person (no profile) wakes nobody, even on a
/// task someone else wrote: the person asked, and the agent it runs is the one to tell.
#[test]
fn a_claim_by_task_run_under_a_profile_wakes_the_profile() {
    let b = board_or_skip!("core", "inbox", "tasks");
    let me = b.person();
    let (wb, fx) = (b.agent("wb"), b.agent("fx"));
    let t = fx.new_task("dev", "planned by fx", &[]);
    let o = b.cli(&["task", "run", &t.id, "--project", &b.project, "--profile", "wb", "--", "true"]);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let w = wakes_in(&wb, &t.id);
    assert!(w.iter().any(|w| w.reason == "brief" && w.first_item == t.id), "the profile has the brief: {w:?}");
    assert!(wakes_in(&me, &t.id).is_empty(), "not the person who ran it");

    let u = fx.new_task("dev", "also fx's", &[]);
    let o = b.cli(&["task", "run", &u.id, "--project", &b.project, "--", "true"]);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(wakes_in(&me, &u.id).is_empty(), "a person's own claim wakes nobody");
    let c = wb.hold(&me.new_task("dev", "me's", &[]).id);
    assert!(wakes_in(&wb, &c.task).iter().any(|w| w.reason == "brief"), "a claim under a profile, without task run");
}

/// board.md §7.5: a claim its holder ends itself wakes nobody: `task run` completing the task (as the person, or under a
/// profile) does not wake its holder or its owner, and the landing note posted after it, on the done task, does not
/// either. A claim someone else ends (the owner completes or cancels a task an agent holds) wakes the holder (`task`).
#[test]
fn a_landing_note_on_a_done_task_does_not_wake_its_owner() {
    let b = board_or_skip!("core", "inbox", "tasks");
    let me = b.person();
    let (wb, gx) = (b.agent("wb"), b.agent("gx"));
    let t = me.new_task("dev", "landed work", &[]);
    let o = b.cli(&["task", "run", &t.id, "--project", &b.project, "--", "true"]);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(state_of(&me.task(&t.id)), State::Done);
    // A note of the landing, in the done task's thread (as an application observing the work might post; here an
    // agent: a note wakes nobody).
    gx.reply(&t.id, note("Observed: work #7 landed on main: the change")).expect("the landing note");
    assert!(wakes_in(&me, &t.id).is_empty(), "the owner and holder is not woken: {:?}", wakes_in(&me, &t.id));

    let u = me.new_task("dev", "run under a profile", &[]);
    let o = b.cli(&["task", "run", &u.id, "--project", &b.project, "--profile", "wb", "--", "true"]);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    gx.reply(&u.id, note("Observed: work #8 landed on main")).expect("the landing note");
    assert!(wakes_in(&me, &u.id).is_empty(), "the owner");
    assert!(wakes_in(&wb, &u.id).iter().all(|w| w.reason == "brief"), "the holder has only its brief: {:?}", wakes_in(&wb, &u.id));

    let v = me.new_task("dev", "held by wb", &[]);
    wb.hold(&v.id);
    ack_wakes(&wb, wakes_in(&wb, &v.id).into_iter().map(|w| w.id).collect());
    me.complete(&v.id, None).expect("the owner completes");
    assert!(wakes_in(&wb, &v.id).iter().any(|w| w.reason == "task"), "the holder lost its claim: {:?}", wakes_in(&wb, &v.id));
}

/// board.md §7.8, §8.4: a host follows wakes as `wake.created` events, filtered by actor.
#[test]
fn hosts_follow_wakes_as_events() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let cursor = fx.now().cursor;
    fx.post("dev", draft_to("ask", "stuck", &[gx.actor()])).expect("ask");
    fx.post("dev", draft_to("ask", "stuck too", &[fx.actor()])).expect("ask to self");
    let filter = pb::EventFilter { types: vec![ev::WAKE_CREATED.into()], actors: vec![gx.name()], ..Default::default() };
    let w = gx.wait_for(&cursor, filter, 5000);
    assert_eq!(w.events.len(), 1, "{w:?}");
    match &w.events[0].body {
        Some(pb::event::Body::Wake(wk)) => assert!(same_actor(wk.actor.as_ref().expect("actor"), &gx.actor())),
        other => panic!("a wake body: {other:?}"),
    }
}

/// board.md §7.9: `SetPresence` appends `presence.changed` with the actor and its presence; it ends no claim.
#[test]
fn presence_is_an_event() {
    let b = board_or_skip!("core", "inbox");
    let fx = b.agent("fx");
    let cursor = fx.now().cursor;
    let req = pb::SetPresenceRequest { presence: pb::Presence::Idle as i32, session: Some("s1".into()) };
    fx.ok("SetPresence", |mut c| async move { c.set_presence(req).await });
    let w = fx.wait_for(&cursor, types_filter(&[ev::PRESENCE_CHANGED]), 5000);
    assert_eq!(w.events.len(), 1);
    match &w.events[0].body {
        Some(pb::event::Body::Presence(p)) => {
            assert!(same_actor(p.actor.as_ref().expect("actor"), &fx.actor()));
            assert_eq!(p.presence, pb::Presence::Idle as i32);
        }
        other => panic!("a presence body: {other:?}"),
    }
}
