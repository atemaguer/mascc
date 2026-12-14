//! Inboxes and attention (spec/board.md §7): each rule one test function, run on both kernel backends (SQLite and
//! in-memory), on a manual clock so that debounces and brake windows are crossed without waiting. The rules that need
//! a task (the pair brake, an answer clearing `input_required`, the brief at a claim) are in the crate's unit tests
//! (src/inbox/tests.rs), which can make one before the tasks part is built.

use mascc_board::inbox::{board_actor, brakes, reasons, sections, HOUR_MS};
use mascc_board::*;
use mascc_kernel::clock::ManualClock;
use mascc_kernel::StoreConfig;
use std::sync::Arc;
use std::time::Duration;

const T0: i64 = 1_800_000_000_000;

struct Fx {
    board: Board,
    clock: Arc<ManualClock>,
    /// What must live as long as the board: its temporary directory, or its Postgres schema. Declared after it.
    _guard: Option<Box<dyn std::any::Any>>,
}

impl Fx {
    fn advance(&self, ms: i64) {
        self.clock.advance(Duration::from_millis(ms as u64));
    }
    fn now(&self) -> i64 {
        mascc_kernel::clock::Clock::now_ms(&*self.clock)
    }
}

fn store_config(clock: &Arc<ManualClock>) -> StoreConfig {
    StoreConfig { clock: clock.clone(), ..StoreConfig::default() }
}

fn sqlite(config: BoardConfig) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(T0));
    let board = Board::open_sqlite_with(&dir.path().join("board.db"), config, store_config(&clock)).unwrap();
    Fx { board, clock, _guard: Some(Box::new(dir)) }
}

fn memory(config: BoardConfig) -> Fx {
    let clock = Arc::new(ManualClock::new(T0));
    Fx { board: Board::open_memory(config, store_config(&clock)).unwrap(), clock, _guard: None }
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
    let clock = Arc::new(ManualClock::new(T0));
    let (store, guard) = postgres_store(store_config(&clock))?;
    Some(Fx { board: Board::open(store, config).unwrap(), clock, _guard: Some(guard) })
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
    kinds_and_what_they_wake,
    a_kind_is_a_short_token,
    a_registered_request_follows_the_same_rules,
    a_persons_item_wakes_whatever_its_kind_and_is_never_braked,
    a_burst_is_coalesced_into_one_wake,
    inbox_changes_nothing_and_ack_is_idempotent,
    mentions_and_forward_only_read_cursors,
    answers_and_agreement,
    a_direct_channel_addresses_every_member_but_the_author,
    reactions_labels_and_edits_wake_nobody,
    the_digest_fits_its_budget_in_order,
    the_digest_covers_what_is_unread_and_readable,
    waiting_from_the_digest_misses_nothing,
    the_actor_hour_brake_defers_and_never_drops,
    a_note_over_a_brake_is_held_for_the_digest,
    the_thread_hour_brake,
    the_hop_brake_stops_a_chain,
    identical_items_are_not_stored_twice,
    identical_replies_elsewhere_are_not_duplicates,
    a_loop_between_two_agents_is_stopped_by_the_brakes,
    the_managers_are_told_once_per_brake_and_hour,
    hosts_follow_wakes_as_events,
    presence_is_an_event,
    idempotent_posts_replay_their_deliveries,
    metering_counts_wakes_and_deliveries,
    read_state_per_thread,
    marking_a_thread_read_clears_its_mentions_and_digest,
    authors_and_addressees_follow_a_thread,
    unfollow_sticks_until_follow,
);

fn me() -> Caller {
    Caller::person("ada")
}
fn agent(name: &str) -> Caller {
    Caller::agent(&Principal::person("ada").unwrap(), name)
}
fn fx() -> Caller {
    agent("fx")
}
fn gx() -> Caller {
    agent("gx")
}

fn post_to(b: &Board, who: &Caller, ch: &str, kind: &str, text: &str, to: &[&Caller]) -> Posted {
    let p = Post { message_kind: kind.into(), to: to.iter().map(|c| c.actor()).collect(), ..Post::new(ch, text) };
    b.post(who, &p, &WriteOptions::default()).unwrap().0
}

fn reply_to(b: &Board, who: &Caller, parent: &str, kind: &str, text: &str, to: &[&Caller]) -> Posted {
    let r = Reply { message_kind: kind.into(), to: to.iter().map(|c| c.actor()).collect(), ..Reply::new(parent, text) };
    b.reply(who, &r, &WriteOptions::default()).unwrap().0
}

fn delivery<'a>(p: &'a Posted, to: &Caller) -> &'a Delivery {
    p.deliveries.iter().find(|d| d.actor == to.actor()).unwrap_or_else(|| panic!("a delivery for {}: {:?}", to.actor(), p.deliveries))
}

fn outcome(p: &Posted, to: &Caller) -> DeliveryOutcome {
    delivery(p, to).outcome
}

fn all_wakes(b: &Board, who: &Caller) -> Vec<Wake> {
    b.inbox(who, &InboxRequest::all()).unwrap().wakes
}

fn due_wakes(b: &Board, who: &Caller) -> Vec<Wake> {
    b.inbox(who, &InboxRequest::default()).unwrap().wakes
}

fn wakes_in(b: &Board, who: &Caller, thread: &str) -> Vec<Wake> {
    all_wakes(b, who).into_iter().filter(|w| w.thread == thread).collect()
}

fn ack_all(b: &Board, who: &Caller) {
    let ids = all_wakes(b, who).into_iter().map(|w| w.id).collect();
    b.ack_inbox(who, &InboxAck { wakes: ids, ..Default::default() }).unwrap();
}

fn events_since(b: &Board, cursor: &str, ty: &str) -> Vec<Event> {
    let f = Filter { types: vec![ty.to_string()], ..Default::default() };
    b.wait(&me(), Some(cursor), &f, &WaitOptions { limit: 1000, timeout: Duration::from_millis(30) }).unwrap().events
}

fn cursor_now(b: &Board) -> String {
    b.whoami(&me()).unwrap().2.cursor.to_string()
}

/// §7.1, §7.5: a kind is an open name; only a request wakes its addressees (after the debounce, its kind the
/// reason). Every other kind, the earlier fixed ones (`blocker` among them) and a product's own, wakes nobody.
fn kinds_and_what_they_wake(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    for kind in ["note", "evidence", "decision", "brief", "blocker", "review.ready", "x-1_y"] {
        let p = post_to(b, &fx(), "dev", kind, &format!("a {kind}"), &[&gx()]);
        assert_eq!(outcome(&p, &gx()), DeliveryOutcome::NotWaking, "{kind:?}");
        assert_eq!(p.item.message_kind.as_deref(), Some(kind), "stored as given");
    }
    assert!(all_wakes(b, &gx()).is_empty());
    let ask = post_to(b, &fx(), "dev", "ask", "which port?", &[&gx()]);
    let d = delivery(&ask, &gx());
    assert_eq!(d.outcome, DeliveryOutcome::Debounced);
    let w = wakes_in(b, &gx(), &ask.item.thread);
    assert_eq!(w.len(), 1);
    assert_eq!(d.wake.as_deref(), Some(w[0].id.as_str()), "the delivery names the wake");
    assert_eq!((w[0].reason.as_str(), w[0].first_item.as_str(), w[0].priority, w[0].count), (reasons::ASK, ask.item.id.as_str(), 1, 1));
    assert_eq!(w[0].not_before, ask.item.created_at + 3_000, "the first item's time plus the debounce");
    assert!(due_wakes(b, &gx()).is_empty(), "not delivered before not_before");
    f.advance(3_000);
    assert_eq!(due_wakes(b, &gx()).len(), 1, "due once the debounce has passed");
    let prop = post_to(b, &fx(), "ops", "proposal", "plan A", &[&gx()]);
    assert_eq!(outcome(&prop, &gx()), DeliveryOutcome::Debounced);
    assert_eq!(wakes_in(b, &gx(), &prop.item.thread)[0].reason, reasons::PROPOSAL);
    // Nobody is woken by their own item.
    let own = post_to(b, &fx(), "dev", "ask", "note to self", &[&fx()]);
    assert!(own.deliveries.is_empty());
    assert!(wakes_in(b, &fx(), &own.item.thread).is_empty());
}

/// §7.1: a kind is 1 to 64 bytes, a lowercase letter then lowercase letters, digits, `.`, `_` or `-`; `mascc.` is
/// the board's. Empty is `note`.
fn a_kind_is_a_short_token(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    for bad in ["Ask", "1st", "a b", "ask!", "mascc.notice", &"k".repeat(65)] {
        let p = Post { message_kind: bad.to_string(), ..Post::new("dev", "x") };
        let e = b.post(&fx(), &p, &WriteOptions::default()).unwrap_err();
        assert_eq!((e.code, e.reason.as_deref()), (Code::Invalid, Some("kind")), "{bad:?}");
    }
    let p = b.post(&fx(), &Post::new("dev", "no kind"), &WriteOptions::default()).unwrap().0;
    assert_eq!(p.item.message_kind.as_deref(), Some("note"));
    let p = post_to(b, &fx(), "dev", &"k".repeat(64), "the longest", &[]);
    assert_eq!(p.item.message_kind.map(|k| k.len()), Some(64));
}

/// §7.1, §7.2: the requests are data. A server that registers its own (`review`, answered by `approve` with a status,
/// or `comment`) gets the same rules as the defaults': the request wakes its addressees (reason `review`), a reply
/// of its kinds only answers it and wakes its author (`reply`), a reply with a status sets the request's.
fn a_registered_request_follows_the_same_rules(mk: &Make) {
    let mut config = BoardConfig::local();
    config.inbox.requests.push(Request::new("review", &[("approve", Some("approved")), ("comment", None)]));
    let f = mk(config);
    let b = &f.board;
    let r = post_to(b, &fx(), "dev", "review", "please look at #12", &[&gx()]);
    assert_eq!(r.item.proposal_status.as_deref(), Some("open"), "its replies set a status");
    assert_eq!(wakes_in(b, &gx(), &r.item.thread)[0].reason, "review");
    let e = b.post(&fx(), &Post { message_kind: "approve".into(), ..Post::new("dev", "x") }, &WriteOptions::default()).unwrap_err();
    assert_eq!(e.reason.as_deref(), Some("kind"), "a reply kind is no root");
    let n = post_to(b, &fx(), "dev", "note", "a note", &[]);
    let e = b.reply(&gx(), &Reply { message_kind: "approve".into(), ..Reply::new(&n.item.id, "x") }, &WriteOptions::default()).unwrap_err();
    assert_eq!(e.reason.as_deref(), Some("kind"), "only a reply to a review");
    let c = reply_to(b, &gx(), &r.item.id, "comment", "one thing", &[]);
    assert_eq!(outcome(&c, &fx()), DeliveryOutcome::Debounced);
    assert_eq!(wakes_in(b, &fx(), &r.item.thread)[0].reason, reasons::REPLY);
    reply_to(b, &gx(), &r.item.id, "approve", "fine", &[]);
    let root = b.read(&fx(), &ReadRequest::thread(&r.item.id)).unwrap().items.into_iter().next().unwrap();
    assert_eq!(root.proposal_status.as_deref(), Some("approved"));
    // An ask is still a request on this server; a proposal too.
    let a = post_to(b, &fx(), "dev", "ask", "?", &[&gx()]);
    assert_eq!(outcome(&a, &gx()), DeliveryOutcome::Debounced);
}

/// §7.1, §7.5, §7.7: an item from a person to an agent wakes it whatever its kind (reason `person`, no debounce,
/// priority 2), counts towards no brake, and is never deferred.
fn a_persons_item_wakes_whatever_its_kind_and_is_never_braked(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    for kind in ["note", "evidence", "decision"] {
        let p = post_to(b, &me(), &format!("k-{kind}"), kind, "from a person", &[&fx()]);
        assert_eq!(outcome(&p, &fx()), DeliveryOutcome::Woke, "{kind:?}");
        let w = wakes_in(b, &fx(), &p.item.thread);
        assert_eq!((w[0].reason.as_str(), w[0].priority), (reasons::PERSON, 2));
        assert_eq!(p.item.hops, 0);
    }
    for i in 0..30 {
        let p = post_to(b, &me(), &format!("p{i}"), "ask", &format!("q{i}"), &[&fx()]);
        assert_eq!(outcome(&p, &fx()), DeliveryOutcome::Woke, "a person's item #{i} is never braked");
    }
    // And they counted nothing: an agent's ask still wakes fx.
    let p = post_to(b, &gx(), "agents", "ask", "my turn", &[&fx()]);
    assert_eq!(outcome(&p, &fx()), DeliveryOutcome::Debounced);
}

/// §7.5: a burst lands in one wake: coalesced per actor and thread, the count raised, the priority raised by a
/// person's item (which makes it due at once), the first item kept, one `wake.created`, and one count towards the
/// brakes.
fn a_burst_is_coalesced_into_one_wake(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let c = cursor_now(b);
    let root = post_to(b, &fx(), "dev", "ask", "first question", &[&gx()]);
    for i in 0..25 {
        let r = reply_to(b, &fx(), &root.item.id, "ask", &format!("and {i}"), &[&gx()]);
        assert_eq!(outcome(&r, &gx()), DeliveryOutcome::Debounced, "#{i}");
        assert_eq!(delivery(&r, &gx()).wake, delivery(&root, &gx()).wake, "the same wake");
    }
    let w = wakes_in(b, &gx(), &root.item.thread);
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!((w[0].count, w[0].priority, w[0].first_item.as_str()), (26, 1, root.item.id.as_str()));
    assert!(due_wakes(b, &gx()).is_empty());
    let blk = reply_to(b, &me(), &root.item.id, "note", "now blocked", &[&gx()]);
    assert_eq!(outcome(&blk, &gx()), DeliveryOutcome::Woke, "a person's item skips the debounce");
    let w = due_wakes(b, &gx());
    assert_eq!(w.len(), 1);
    assert_eq!((w[0].count, w[0].priority, w[0].first_item.as_str()), (27, 2, root.item.id.as_str()));
    assert_eq!(events_since(b, &c, events::types::WAKE_CREATED).len(), 1, "one wake created");
    // The burst counted once: 19 more wakes for gx fit the actor-hour brake (20).
    for i in 0..19 {
        let p = post_to(b, &agent(&format!("s{i}")), &format!("c{i}"), "ask", "q", &[&gx()]);
        assert_eq!(outcome(&p, &gx()), DeliveryOutcome::Debounced, "#{i}");
    }
}

/// §7.4: `Inbox` changes nothing (the same wakes again: at-least-once); `AckInbox` acknowledges by id with
/// `wake.acked`, twice is a no-op that takes no revision; after an ack, a new item makes a new wake.
fn inbox_changes_nothing_and_ack_is_idempotent(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let blk = post_to(b, &fx(), "dev", "ask", "help", &[&gx()]);
    f.advance(3_000);
    let c = cursor_now(b);
    let one = b.inbox(&gx(), &InboxRequest::default()).unwrap();
    let two = b.inbox(&gx(), &InboxRequest::default()).unwrap();
    assert_eq!(one.wakes, two.wakes);
    assert_eq!(one.header.revision, two.header.revision, "Inbox writes nothing");
    let ids: Vec<String> = one.wakes.iter().map(|w| w.id.clone()).collect();
    assert_eq!(ids.len(), 1);
    let (a, h) = b.ack_inbox(&gx(), &InboxAck { wakes: ids.clone(), ..Default::default() }).unwrap();
    assert_eq!(a.acked, ids);
    assert!(due_wakes(b, &gx()).is_empty());
    let (a2, h2) = b.ack_inbox(&gx(), &InboxAck { wakes: ids.clone(), ..Default::default() }).unwrap();
    assert!(a2.acked.is_empty());
    assert_eq!(h2.revision, h.revision, "a second acknowledgement writes nothing");
    let acked = events_since(b, &c, events::types::WAKE_ACKED);
    assert_eq!(acked.len(), 1);
    let w = Wake::from_event(&acked[0]).unwrap();
    assert_eq!((w.id.as_str(), w.actor.clone()), (ids[0].as_str(), gx().actor()));
    assert!(w.acked_at.is_some());
    // Someone else's wake ids are not the caller's to acknowledge.
    let other = post_to(b, &gx(), "dev", "ask", "you too", &[&fx()]);
    f.advance(3_000);
    let fx_wake = delivery(&other, &fx()).wake.clone().unwrap();
    assert!(b.ack_inbox(&gx(), &InboxAck { wakes: vec![fx_wake], ..Default::default() }).unwrap().0.acked.is_empty());
    assert_eq!(due_wakes(b, &fx()).len(), 1);
    let again = reply_to(b, &fx(), &blk.item.id, "ask", "still", &[&gx()]);
    f.advance(3_000);
    assert_ne!(delivery(&again, &gx()).wake.as_deref(), Some(ids[0].as_str()), "a new wake after the ack");
    assert_eq!(due_wakes(b, &gx()).len(), 1);
}

/// §7.3, §7.4, §8.6: each addressee's mention count goes up until its read cursor passes the item; read cursors
/// move forward only; `read_all_to` moves every channel; `Channels` gives unread and mention counts.
fn mentions_and_forward_only_read_cursors(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let items: Vec<Item> = (0..3).map(|i| post_to(b, &fx(), "dev", "note", &format!("{i}"), &[&gx()]).item).collect();
    post_to(b, &fx(), "dev", "note", "not to gx", &[]);
    post_to(b, &fx(), "ops", "note", "ops for gx", &[&gx()]);
    assert_eq!(b.inbox(&gx(), &InboxRequest::default()).unwrap().mentions, 4);
    assert_eq!(b.inbox(&fx(), &InboxRequest::default()).unwrap().mentions, 0, "the author is not addressed");
    let at = |id: &str| InboxAck { read_cursors: vec![("dev".to_string(), id.to_string())], ..Default::default() };
    b.ack_inbox(&gx(), &at(&items[1].id)).unwrap();
    let inbox = b.inbox(&gx(), &InboxRequest::default()).unwrap();
    assert_eq!(inbox.mentions, 2);
    assert_eq!(inbox.read_cursors.len(), 1);
    assert_eq!(inbox.read_cursors[0].channel, "dev");
    let (_, h) = b.ack_inbox(&gx(), &at(&items[0].id)).unwrap();
    assert_eq!(b.inbox(&gx(), &InboxRequest::default()).unwrap().mentions, 2, "a read cursor never moves back");
    assert_eq!(h.revision, b.whoami(&me()).unwrap().2.revision, "moving back is a no-op");
    let (chans, _) = b.channels(&gx(), "").unwrap();
    let dev = chans.iter().find(|c| c.name == "dev").unwrap();
    assert_eq!((dev.unread, dev.mentions), (Some(2), Some(1)), "{dev:?}");
    let ops = chans.iter().find(|c| c.name == "ops").unwrap();
    assert_eq!((ops.unread, ops.mentions), (Some(1), Some(1)));
    let (fxc, _) = b.channels(&fx(), "").unwrap();
    assert_eq!(fxc.iter().find(|c| c.name == "dev").unwrap().mentions, Some(0));
    let digest_cursor = b.inbox(&gx(), &InboxRequest::default()).unwrap().digest.cursor.to_string();
    b.ack_inbox(&gx(), &InboxAck { read_all_to: Some(digest_cursor), ..Default::default() }).unwrap();
    assert_eq!(b.inbox(&gx(), &InboxRequest::default()).unwrap().mentions, 0);
    let (chans, _) = b.channels(&gx(), "").unwrap();
    assert!(chans.iter().all(|c| c.unread == Some(0) && c.mentions == Some(0)), "{chans:?}");
    // A new item after the floor is unread again.
    post_to(b, &fx(), "ops", "note", "later", &[&gx()]);
    assert_eq!(b.inbox(&gx(), &InboxRequest::default()).unwrap().mentions, 1);
    assert!(b.ack_inbox(&gx(), &InboxAck { read_cursors: vec![("Bad".into(), items[0].id.clone())], ..Default::default() }).unwrap_err().is(Code::Invalid, "channel"));
    assert!(b.ack_inbox(&gx(), &at("nonsense")).unwrap_err().is(Code::Invalid, "cursor"));
}

/// §7.1, §7.2: `accept` and `reject` from an addressee set a proposal's status (and permit nothing); from anyone
/// else they are recorded and change nothing; an `answer` or an `accept` wakes the author of what it replies to.
fn answers_and_agreement(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let hx = agent("hx");
    let p = post_to(b, &fx(), "dev", "proposal", "plan A", &[&gx()]);
    assert_eq!(p.item.proposal_status.as_deref(), Some("open"));
    let outsider = reply_to(b, &hx, &p.item.id, "reject", "no", &[]);
    assert_eq!(b.get(&me(), &p.item.id).unwrap().0.proposal_status.as_deref(), Some("open"), "not an addressee: no change");
    assert_eq!(outcome(&outsider, &fx()), DeliveryOutcome::Debounced, "still a reply that wakes the author");
    ack_all(b, &fx());
    let acc = reply_to(b, &gx(), &p.item.id, "accept", "ok", &[]);
    let now = b.get(&me(), &p.item.id).unwrap().0;
    assert_eq!(now.proposal_status.as_deref(), Some("accepted"));
    assert!(now.revision > p.item.revision);
    let w = wakes_in(b, &fx(), &p.item.thread);
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!((w[0].reason.as_str(), w[0].first_item.as_str()), (reasons::REPLY, acc.item.id.as_str()));
    reply_to(b, &gx(), &p.item.id, "reject", "on second thoughts", &[]);
    assert_eq!(b.get(&me(), &p.item.id).unwrap().0.proposal_status.as_deref(), Some("rejected"), "the latest counts");
    // A proposal to nobody: anyone but its author agrees.
    let open = post_to(b, &fx(), "dev", "proposal", "plan B", &[]);
    reply_to(b, &hx, &open.item.id, "accept", "fine", &[]);
    assert_eq!(b.get(&me(), &open.item.id).unwrap().0.proposal_status.as_deref(), Some("accepted"));
    // An answer wakes the asker.
    let ask = post_to(b, &fx(), "ops", "ask", "port?", &[&gx()]);
    let ans = reply_to(b, &gx(), &ask.item.id, "answer", "8080", &[]);
    assert_eq!(outcome(&ans, &fx()), DeliveryOutcome::Debounced);
    assert_eq!(wakes_in(b, &fx(), &ask.item.thread)[0].reason, reasons::REPLY);
    // The core's rule: accept only replies to a proposal.
    let e = b.reply(&gx(), &Reply { message_kind: "accept".into(), ..Reply::new(&ask.item.id, "?") }, &WriteOptions::default()).unwrap_err();
    assert!(e.is(Code::Invalid, "kind"));
}

/// §2.2, §7.3, §7.5: a post in a direct channel is addressed to every member but its author, and wakes them
/// (reason `direct`), whatever its kind.
fn a_direct_channel_addresses_every_member_but_the_author(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let hx = agent("hx");
    // gx and hx have written before, so the board knows who their names are.
    post_to(b, &gx(), "dev", "note", "hi", &[]);
    post_to(b, &hx, "dev", "note", "hi", &[]);
    let ch = channel::direct_channel(&[gx().actor(), fx().actor(), hx.actor()]).unwrap();
    let p = b.post(&fx(), &Post::new(&ch, "hello both"), &WriteOptions::default()).unwrap().0;
    for m in [&gx(), &hx] {
        assert!(p.item.to.contains(&m.actor()), "addressed to {}: {:?}", m.actor(), p.item.to);
        assert_eq!(outcome(&p, m), DeliveryOutcome::Debounced);
        assert_eq!(wakes_in(b, m, &p.item.thread)[0].reason, reasons::DIRECT);
    }
    assert!(!p.item.to.contains(&fx().actor()));
    assert!(wakes_in(b, &fx(), &p.item.thread).is_empty());
    assert_eq!(b.inbox(&gx(), &InboxRequest::default()).unwrap().mentions, 1);
    // A member never heard of yet is taken for a person's profile (locally every agent is one, §9.2).
    let jx = agent("jx");
    let ch2 = channel::direct_channel(&[fx().actor(), jx.actor()]).unwrap();
    let p2 = b.post(&fx(), &Post::new(&ch2, "hello"), &WriteOptions::default()).unwrap().0;
    assert_eq!(p2.item.to, vec![jx.actor()]);
}

/// §3.4, §7.5: reactions, labels and edits wake nobody.
fn reactions_labels_and_edits_wake_nobody(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let it = post_to(b, &gx(), "dev", "note", "mine", &[]);
    b.react(&fx(), &it.item.id, "+1", true).unwrap();
    b.label(&fx(), &it.item.id, &LabelChange { set: [("seen".into(), "yes".into())].into(), ..Default::default() }, &WriteOptions::default()).unwrap();
    let a = post_to(b, &fx(), "dev", "note", "to nobody", &[]);
    b.edit(&fx(), &a.item.id, &Edit { to: Some(vec![gx().actor()]), ..Default::default() }, &WriteOptions::default()).unwrap();
    assert!(all_wakes(b, &gx()).is_empty());
}

/// §7.6: a digest stays within its budget (titles and texts), never cuts an item, fills its sections in order
/// (addressed, tasks, following, the rest), each by tier (people's, observed facts, agents') then newest first, never
/// by kind, and counts what did not fit per channel with the cursor to read it from.
fn the_digest_fits_its_budget_in_order(mk: &Make) {
    let obs = Principal::service("workbench").unwrap();
    let f = mk(BoardConfig { observers: vec![obs.clone()], ..BoardConfig::local() });
    let b = &f.board;
    let note = post_to(b, &fx(), "dev", "note", &"n".repeat(300), &[]).item;
    let dec = post_to(b, &fx(), "dev", "decision", &"d".repeat(300), &[]).item;
    let ev = post_to(b, &fx(), "ops", "evidence", &"e".repeat(300), &[&gx()]).item;
    let person = post_to(b, &me(), "dev", "note", &"p".repeat(10), &[]).item;
    let observed = post_to(b, &Caller::new(obs), "dev", "evidence", &"o".repeat(20), &[]).item;
    let mut notes = vec![];
    for i in 0..5 {
        notes.push(post_to(b, &fx(), "dev", "note", &format!("{i}{}", "x".repeat(300)), &[]).item);
    }
    let blk = post_to(b, &fx(), "ci", "blocker", &"b".repeat(50), &[]).item;
    let tiny = post_to(b, &fx(), "dev", "note", "tiny", &[]).item;
    let d = b.inbox(&gx(), &InboxRequest { budget_bytes: Some(700), due_only: false }).unwrap().digest;
    let names: Vec<&str> = d.sections.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, sections::ALL.to_vec());
    let ids = |d: &Digest, s: &str| -> Vec<String> { d.section(s).unwrap().items.iter().map(|i| i.id.clone()).collect() };
    assert_eq!(ids(&d, sections::ADDRESSED), vec![ev.id.clone()]);
    assert_eq!(
        ids(&d, sections::EVIDENCE_NOTES),
        vec![person.id.clone(), observed.id.clone(), tiny.id.clone(), blk.id.clone(), notes[4].id.clone()],
        "by tier, then newest first; what does not fit is skipped, and the next ones still tried"
    );
    assert_eq!(d.bytes, 685, "titles and texts only");
    for s in &d.sections {
        assert!(s.items.iter().all(|i| i.text.len() == 4 || i.text.len() >= 10), "never cut in the middle");
    }
    let dev = d.rest.iter().find(|r| r.channel == "dev").unwrap();
    assert_eq!(dev.count, 6);
    assert_eq!(d.rest.iter().map(|r| r.count).sum::<u64>(), 6);
    // Reading the channel from the rest's cursor gives the first item left out.
    let read = b.read(&gx(), &ReadRequest::channel("dev").after(dev.cursor.to_string())).unwrap();
    assert_eq!(read.items[0].id, note.id);
    let d = b.inbox(&gx(), &InboxRequest { budget_bytes: Some(685 + 301), due_only: false }).unwrap().digest;
    assert_eq!(ids(&d, sections::EVIDENCE_NOTES)[4..], [notes[4].id.clone(), notes[3].id.clone()]);
    assert_eq!(d.rest[0].count, 5);
    assert!(!ids(&d, sections::EVIDENCE_NOTES).contains(&dec.id), "a decision has no place of its own");
    // The default budget (8,192) holds them all.
    let d = b.inbox(&gx(), &InboxRequest::default()).unwrap().digest;
    assert_eq!(d.items().count(), 12);
    assert!(d.rest.is_empty());
}

/// §7.6: the digest covers the items after the actor's read cursors, in the channels it may read, neither its own nor
/// tombstones; the tasks section is for tasks it owns, holds or is pinned to (tested with tasks in the unit tests).
fn the_digest_covers_what_is_unread_and_readable(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    post_to(b, &gx(), "dev", "note", "my own", &[]);
    let gone = post_to(b, &fx(), "dev", "note", "deleted", &[]).item;
    b.delete(&fx(), &gone.id, &WriteOptions::default()).unwrap();
    let read = post_to(b, &fx(), "dev", "note", "read already", &[]).item;
    b.ack_inbox(&gx(), &InboxAck { read_cursors: vec![("dev".into(), read.id.clone())], ..Default::default() }).unwrap();
    let fresh = post_to(b, &fx(), "dev", "note", "fresh", &[]).item;
    let secret = post_to(b, &fx(), "secret", "note", "hidden", &[&gx()]).item;
    let everyone = Subject::Everyone;
    b.put_grant(&me(), Grant::new(everyone, Pattern::parse("secret").unwrap(), Verbs::NONE), None).unwrap();
    let inbox = b.inbox(&gx(), &InboxRequest::default()).unwrap();
    let ids: Vec<&String> = inbox.digest.items().map(|i| &i.id).collect();
    assert_eq!(ids, vec![&fresh.id], "{:?}", inbox.digest);
    assert_eq!(inbox.mentions, 0, "mentions in channels it may not read are left out");
    assert!(!ids.contains(&&secret.id));
}

/// §7.6, §8.3: the digest's cursor is where `Wait` continues without missing anything.
fn waiting_from_the_digest_misses_nothing(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    post_to(b, &fx(), "dev", "note", "before", &[&gx()]);
    let cursor = b.inbox(&gx(), &InboxRequest::default()).unwrap().digest.cursor.to_string();
    let after = post_to(b, &fx(), "dev", "note", "after", &[&gx()]).item;
    let w = b.wait(&gx(), Some(&cursor), &Filter { to_me: true, ..Default::default() }, &WaitOptions { limit: 10, timeout: Duration::from_millis(50) }).unwrap();
    assert_eq!(w.events.iter().filter_map(|e| e.item()).map(|i| i.id).collect::<Vec<_>>(), vec![after.id]);
}

/// §7.7: over the actor-hour brake an ask is stored and deferred, never dropped: its wake's `not_before` is when the
/// oldest counted wake leaves the hour, and the sender is told the outcome, the brake and the time. An hour on, the
/// deferred wake is due and the window has room again.
fn the_actor_hour_brake_defers_and_never_drops(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let senders: Vec<Caller> = (0..21).map(|i| agent(&format!("s{i}"))).collect();
    for (i, s) in senders.iter().take(20).enumerate() {
        let p = post_to(b, s, &format!("c{i}"), "ask", &format!("question {i}"), &[&gx()]);
        assert_eq!(outcome(&p, &gx()), DeliveryOutcome::Debounced, "#{i}");
        f.advance(1_000);
    }
    let p = post_to(b, &senders[20], "c20", "ask", "one too many", &[&gx()]);
    let d = delivery(&p, &gx()).clone();
    assert_eq!(d.outcome, DeliveryOutcome::Deferred, "{d:?}");
    assert_eq!(d.brake.as_deref(), Some(brakes::ACTOR_HOUR));
    assert_eq!(d.not_before, Some(T0 + HOUR_MS), "when the oldest counted wake leaves the window");
    assert!(b.read(&gx(), &ReadRequest::channel("c20")).unwrap().items.iter().any(|i| i.id == p.item.id), "stored");
    let w = wakes_in(b, &gx(), &p.item.thread);
    assert_eq!(w.len(), 1, "the wake exists, deferred");
    assert_eq!((w[0].not_before, w[0].deferred_by.as_deref()), (T0 + HOUR_MS, Some(brakes::ACTOR_HOUR)));
    assert!(due_wakes(b, &gx()).iter().all(|x| x.id != w[0].id));
    // Another ask and a proposal over the brake are deferred too: every request is.
    for kind in ["ask", "proposal"] {
        let p = post_to(b, &senders[0], &format!("late-{kind}"), kind, "over the brake", &[&gx()]);
        assert_eq!(outcome(&p, &gx()), DeliveryOutcome::Deferred, "{kind:?}");
        assert!(delivery(&p, &gx()).wake.is_some());
        assert!(delivery(&p, &gx()).not_before.unwrap() > f.now());
    }
    // A coalesced reason for the deferred wake keeps it deferred.
    let more = reply_to(b, &senders[20], &p.item.id, "ask", "and?", &[&gx()]);
    assert_eq!(outcome(&more, &gx()), DeliveryOutcome::Deferred);
    let t = f.now();
    f.advance(T0 + HOUR_MS - t);
    assert!(due_wakes(b, &gx()).iter().any(|x| x.id == w[0].id), "due once the brake allows it");
    // The deferred wakes are counted when they fall due, so the window has room once the first twenty have left it.
    let busy = post_to(b, &senders[1], "c-busy", "ask", "still busy", &[&gx()]);
    assert_eq!(outcome(&busy, &gx()), DeliveryOutcome::Deferred, "the deferred wakes count in the window they fall in");
    // A person's item makes a deferred wake due at once.
    let bw = delivery(&busy, &gx()).wake.clone().unwrap();
    assert!(due_wakes(b, &gx()).iter().all(|x| x.id != bw));
    let pr = reply_to(b, &me(), &busy.item.id, "note", "look now", &[&gx()]);
    assert_eq!(outcome(&pr, &gx()), DeliveryOutcome::Woke);
    assert!(due_wakes(b, &gx()).iter().any(|x| x.id == bw));
    f.advance(30_000);
    let later = post_to(b, &senders[0], "c-later", "ask", "an hour later", &[&gx()]);
    assert_eq!(outcome(&later, &gx()), DeliveryOutcome::Debounced, "the window moved");
}

/// §7.7: over a brake a note (here, in a direct channel, where notes wake) is held: no wake; it is in the digest.
fn a_note_over_a_brake_is_held_for_the_digest(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    for i in 0..20 {
        post_to(b, &agent(&format!("s{i}")), &format!("c{i}"), "ask", "q", &[&gx()]);
    }
    let ch = channel::direct_channel(&[fx().actor(), gx().actor()]).unwrap();
    post_to(b, &gx(), "dev", "note", "so the board knows gx", &[]);
    let p = b.post(&fx(), &Post::new(&ch, "fyi"), &WriteOptions::default()).unwrap().0;
    let d = delivery(&p, &gx());
    assert_eq!((d.outcome, d.brake.as_deref(), d.wake.as_ref()), (DeliveryOutcome::Held, Some(brakes::ACTOR_HOUR), None));
    assert!(d.not_before.is_some(), "the sender is told when the brake allows it");
    assert!(wakes_in(b, &gx(), &p.item.thread).is_empty());
    let digest = b.inbox(&gx(), &InboxRequest::default()).unwrap().digest;
    assert!(digest.section(sections::ADDRESSED).unwrap().items.iter().any(|i| i.id == p.item.id));
}

/// §7.7: wakes from one thread are limited per hour (30), whoever is woken.
fn the_thread_hour_brake(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let root = post_to(b, &fx(), "dev", "note", "a busy thread", &[]);
    for i in 0..30 {
        let r = reply_to(b, &fx(), &root.item.id, "ask", &format!("q{i}"), &[&agent(&format!("r{i}"))]);
        assert_eq!(outcome(&r, &agent(&format!("r{i}"))), DeliveryOutcome::Debounced, "#{i}");
    }
    let r = reply_to(b, &fx(), &root.item.id, "ask", "one more", &[&agent("r30")]);
    let d = delivery(&r, &agent("r30"));
    assert_eq!((d.outcome, d.brake.as_deref()), (DeliveryOutcome::Deferred, Some(brakes::THREAD_HOUR)));
    // Another thread is not braked.
    let other = post_to(b, &fx(), "dev", "ask", "elsewhere", &[&agent("r30")]);
    assert_eq!(outcome(&other, &agent("r30")), DeliveryOutcome::Debounced);
}

/// §7.7: an item posted in answer to a wake (`caused_by`) has `hops` one more than the item that woke it; above the
/// limit (4) the chain is braked (`hops`, deferred an hour), its items still stored.
fn the_hop_brake_stops_a_chain(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let agents: Vec<Caller> = (0..8).map(|i| agent(&format!("h{i}"))).collect();
    let mut prev: Option<Item> = None;
    for i in 0..7 {
        let p = Post { message_kind: "ask".into(), to: vec![agents[i + 1].actor()], ..Post::new(format!("chain{i}"), format!("hop {i}")) };
        let opts = WriteOptions { caused_by: prev.as_ref().map(|p| p.id.clone()), ..Default::default() };
        let r = b.post(&agents[i], &p, &opts).unwrap().0;
        assert_eq!(r.item.hops, i as i32, "hops counts the chain");
        let d = delivery(&r, &agents[i + 1]);
        if i <= 4 {
            assert_eq!(d.outcome, DeliveryOutcome::Debounced, "hops {i}: {d:?}");
        } else {
            assert_eq!((d.outcome, d.brake.as_deref(), d.not_before), (DeliveryOutcome::Deferred, Some(brakes::HOPS), Some(r.item.created_at + HOUR_MS)), "hops {i}");
        }
        prev = Some(r.item);
    }
    // A person's item starts a chain again at 0, whatever it answers.
    let opts = WriteOptions::caused_by(prev.unwrap().id);
    let p = b.post(&me(), &Post { to: vec![agents[0].actor()], ..Post::new("chain0", "from a person") }, &opts).unwrap().0;
    assert_eq!(p.item.hops, 0);
    assert!(b.post(&fx(), &Post::new("dev", "x"), &WriteOptions::caused_by("nonexistent")).unwrap_err().is(Code::NotFound, "item"));
}

// §7.7, `hops` inferred from the author's newest wake without `caused_by`: the conformance suite's
// board_inbox.rs `hops_are_inferred_from_the_authors_newest_wake`.

/// §7.7: an identical item (same author, channel, parent, kind, text, `to`, data) within ten minutes is not stored
/// again: the answer is the first, `duplicate` true, and takes no revision; a person's identical items are each stored.
fn identical_items_are_not_stored_twice(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let hx = agent("hx");
    let first = post_to(b, &fx(), "dev", "ask", "same?", &[&gx()]);
    assert!(!first.duplicate);
    let rev = b.whoami(&me()).unwrap().2.revision;
    let (again, h) = b.post(&fx(), &Post { message_kind: "ask".into(), to: vec![gx().actor()], ..Post::new("dev", "same?") }, &WriteOptions::default()).unwrap();
    assert!(again.duplicate);
    assert_eq!(again.item.id, first.item.id, "the answer names the earlier item");
    assert_eq!(h.revision, rev, "nothing written");
    assert_eq!(wakes_in(b, &gx(), &first.item.thread)[0].count, 1, "no second wake reason");
    // A reply with the same text is in another place: stored.
    let rep = b.reply(&fx(), &Reply { message_kind: "ask".into(), to: vec![gx().actor()], ..Reply::new(&first.item.id, "same?") }, &WriteOptions::default()).unwrap().0;
    assert!(!rep.duplicate, "a reply is not identical to a root");
    assert!(!post_to(b, &fx(), "dev", "ask", "same?", &[&hx]).duplicate, "another addressee");
    assert!(!post_to(b, &fx(), "dev", "note", "same?", &[&gx()]).duplicate, "another kind");
    assert!(!post_to(b, &fx(), "ops", "ask", "same?", &[&gx()]).duplicate, "another channel");
    assert!(!post_to(b, &gx(), "dev", "ask", "same?", &[&gx()]).duplicate, "another author");
    assert_eq!(b.read(&me(), &ReadRequest::channel("dev")).unwrap().items.len(), 5, "the first, its reply, three others");
    f.advance(600_000);
    assert!(!post_to(b, &fx(), "dev", "ask", "same?", &[&gx()]).duplicate, "past the window");
    let p1 = post_to(b, &me(), "dev", "note", "+1", &[&fx()]);
    let p2 = post_to(b, &me(), "dev", "note", "+1", &[&fx()]);
    assert!(!p2.duplicate);
    assert_ne!(p1.item.id, p2.item.id);
}

/// §7.7: the duplicate rule is scoped to the place: a service's identical reply to two threads (or two items of one
/// thread) is stored and delivered in each; the same reply to the same item again is dropped. Items with other data
/// blocks are other items.
fn identical_replies_elsewhere_are_not_duplicates(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let relay = agent("relay");
    let a = post_to(b, &me(), "comments", "ask", "comment a", &[&relay]).item;
    let c = post_to(b, &me(), "comments", "ask", "comment c", &[&relay]).item;
    let words = |parent: &str| b.reply(&relay, &Reply { message_kind: "answer".into(), to: vec![me().actor()], ..Reply::new(parent, "words changed") }, &WriteOptions::default()).unwrap().0;
    let ra = words(&a.id);
    let rc = words(&c.id);
    assert!(!ra.duplicate && !rc.duplicate, "another thread is another place");
    assert_ne!(ra.item.id, rc.item.id);
    assert_eq!(rc.item.thread, c.id);
    // Within one thread: a reply to another item is another place too; to the same item again, a duplicate.
    let to_ra = b.reply(&relay, &Reply::new(&ra.item.id, "words changed"), &WriteOptions::default()).unwrap().0;
    assert!(!to_ra.duplicate, "another parent in the same thread");
    let again = words(&a.id);
    assert!(again.duplicate);
    assert_eq!(again.item.id, ra.item.id, "names the earlier item");
    // Data blocks count.
    b.register_schema(&me(), "acme.change", 1, serde_json::json!({"type": "object"}), None).unwrap();
    let with = |n: i64| {
        let p = Post { data: vec![DataBlock::new("acme.change", 1, serde_json::json!({ "n": n }))], ..Post::new("facts", "changed") };
        b.post(&relay, &p, &WriteOptions::default()).unwrap().0
    };
    let d1 = with(1);
    assert!(!with(2).duplicate, "other data");
    let d1again = with(1);
    assert!(d1again.duplicate, "the same data");
    assert_eq!(d1again.item.id, d1.item.id);
    assert!(!post_to(b, &relay, "facts", "note", "changed", &[]).duplicate, "no data is other data");
}

/// The done criterion of step 3: a loop between two agents is stopped by the service. Two agents in one thread each
/// handle their wake as a hook would (read the inbox, acknowledge, answer with an ask back), with no `caused_by`
/// given; the chain's hops grow, the hop brake defers the loop, and the board's managers are told once.
fn a_loop_between_two_agents_is_stopped_by_the_brakes(mk: &Make) {
    let f = mk(BoardConfig { inbox: InboxSettings { notify: vec![me().actor()], ..Default::default() }, ..BoardConfig::local() });
    let b = &f.board;
    let root = post_to(b, &fx(), "dev", "ask", "ping", &[&gx()]).item;
    let mut turn = (gx(), fx());
    let mut woke = 1;
    let mut stopped_at = None;
    for i in 0..50 {
        f.advance(3_000);
        let (me_, other) = (&turn.0, &turn.1);
        let inbox = b.inbox(me_, &InboxRequest::default()).unwrap();
        if inbox.wakes.is_empty() {
            stopped_at = Some(i);
            break;
        }
        let ids = inbox.wakes.iter().map(|w| w.id.clone()).collect();
        b.ack_inbox(me_, &InboxAck { wakes: ids, ..Default::default() }).unwrap();
        let r = reply_to(b, me_, &root.id, "ask", &format!("pong {i}"), &[other]);
        if outcome(&r, other) != DeliveryOutcome::Deferred {
            woke += 1;
        } else {
            assert_eq!(delivery(&r, other).brake.as_deref(), Some(brakes::HOPS));
            assert_eq!(r.item.hops, 5);
        }
        turn = (turn.1.clone(), turn.0.clone());
    }
    assert!(stopped_at.is_some(), "the loop is stopped");
    assert_eq!(woke, 5, "hops 0 to 4 wake; 5 is deferred");
    // Every item is stored; the deferred wake is due an hour later, not lost.
    assert_eq!(b.read(&me(), &ReadRequest::thread(&root.id)).unwrap().items.iter().filter(|i| i.author != board_actor()).count(), 6);
    let deferred = all_wakes(b, &turn.0);
    assert_eq!(deferred.len(), 1);
    assert_eq!(deferred[0].deferred_by.as_deref(), Some(brakes::HOPS));
    // The managers were told once, with a notice (a note) at the observed tier in the braked item's thread.
    let notices: Vec<Item> = b.read(&me(), &ReadRequest::thread(&root.id)).unwrap().items.into_iter().filter(|i| i.author == board_actor()).collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!((notices[0].tier, notices[0].message_kind.as_deref(), notices[0].to.clone()), (Tier::Observed, Some("note"), vec![me().actor()]));
    assert_eq!(notices[0].labels.get("mascc.brake").map(String::as_str), Some(brakes::HOPS));
    let w = due_wakes(b, &me());
    assert_eq!(w.len(), 1, "the manager is woken by the notice, at once");
    assert_eq!((w[0].reason.as_str(), w[0].priority, w[0].first_item.as_str()), (reasons::OBSERVED, 2, notices[0].id.as_str()));
}

/// §7.7: the owner (here, without a task, the board's managers) gets one blocker per brake and hour.
fn the_managers_are_told_once_per_brake_and_hour(mk: &Make) {
    let f = mk(BoardConfig { inbox: InboxSettings { notify: vec![me().actor()], wakes_per_actor_hour: 2, ..Default::default() }, ..BoardConfig::local() });
    let b = &f.board;
    let notices = |b: &Board| -> usize {
        let (chans, _) = b.channels(&me(), "").unwrap();
        chans.iter().map(|c| b.read(&me(), &ReadRequest::channel(&c.name)).unwrap().items.into_iter().filter(|i| i.author == board_actor()).count()).sum()
    };
    for i in 0..5 {
        post_to(b, &agent(&format!("s{i}")), &format!("c{i}"), "ask", "q", &[&gx()]);
    }
    assert_eq!(notices(b), 1, "three braked asks, one notice");
    assert_eq!(b.inbox_settings().wakes_per_actor_hour, 2);
    f.advance(HOUR_MS);
    for i in 5..10 {
        post_to(b, &agent(&format!("s{i}")), &format!("c{i}"), "ask", "q", &[&gx()]);
    }
    assert_eq!(notices(b), 2, "one more in the next hour");
    // Without anyone to tell, nothing is posted.
    let g = mk(BoardConfig { inbox: InboxSettings { wakes_per_actor_hour: 1, ..Default::default() }, ..BoardConfig::local() });
    for i in 0..3 {
        post_to(&g.board, &agent(&format!("s{i}")), &format!("c{i}"), "ask", "q", &[&gx()]);
    }
    assert_eq!(notices(&g.board), 0);
}

/// §7.8, §8.4: a host follows wakes as `wake.created` events filtered by actor, and reads the wake from the event.
fn hosts_follow_wakes_as_events(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let c = cursor_now(b);
    let p = post_to(b, &fx(), "dev", "ask", "stuck", &[&gx()]);
    post_to(b, &gx(), "dev", "ask", "stuck too", &[&fx()]);
    let filter = Filter { types: vec![events::types::WAKE_CREATED.into()], actors: vec![gx().actor()], ..Default::default() };
    let w = b.wait(&me(), Some(&c), &filter, &WaitOptions { limit: 10, timeout: Duration::from_millis(50) }).unwrap();
    assert_eq!(w.events.len(), 1);
    let wake = Wake::from_event(&w.events[0]).unwrap();
    assert_eq!((wake.actor.clone(), wake.first_item.clone(), wake.id.clone()), (gx().actor(), p.item.id.clone(), delivery(&p, &gx()).wake.clone().unwrap()));
    assert_eq!(w.events[0].thread.as_deref(), Some(p.item.thread.as_str()));
    // The stream gives the same.
    let mut s = b.events(&me(), Some(&c), filter, EventsOptions::default()).unwrap();
    assert!(matches!(s.next(), Some(Ok(Streamed::Started(_)))));
    match s.next() {
        Some(Ok(Streamed::Event(e))) => assert_eq!(Wake::from_event(&e).unwrap().id, wake.id),
        other => panic!("{other:?}"),
    }
}

/// §7.9: `SetPresence` appends `presence.changed` with the actor and its presence; the same again changes nothing;
/// a lead lists who is where.
fn presence_is_an_event(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let c = cursor_now(b);
    let (p, _) = b.set_presence(&fx(), Presence::Active, Some("s1")).unwrap();
    assert_eq!((p.presence, p.previous), (Presence::Active, None));
    let (p, _) = b.set_presence(&fx(), Presence::Idle, Some("s1")).unwrap();
    assert_eq!(p.previous, Some(Presence::Active));
    let rev = b.whoami(&me()).unwrap().2.revision;
    let (_, h) = b.set_presence(&fx(), Presence::Idle, Some("s1")).unwrap();
    assert_eq!(h.revision, rev, "the same presence again writes nothing");
    b.set_presence(&gx(), Presence::Gone, None).unwrap();
    let evs = events_since(b, &c, events::types::PRESENCE_CHANGED);
    assert_eq!(evs.len(), 3);
    assert_eq!(evs[1].actor, Some(fx().actor()));
    assert_eq!(evs[1].data["presence"], "idle");
    let fx_only = Filter { actors: vec![fx().actor()], ..Default::default() };
    assert_eq!(b.wait(&me(), Some(&c), &fx_only, &WaitOptions { limit: 10, timeout: Duration::from_millis(30) }).unwrap().events.len(), 2);
    let (all, _) = b.presence(&me()).unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.iter().any(|p| p.actor == gx().actor() && p.presence == Presence::Gone));
}

/// §4.1: a post repeated with its idempotency key gives the first answer again, deliveries included, and wakes
/// nobody twice.
fn idempotent_posts_replay_their_deliveries(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let p = Post { message_kind: "ask".into(), to: vec![gx().actor()], ..Post::new("dev", "once") };
    let (a, _) = b.post(&fx(), &p, &WriteOptions::idempotent("k1")).unwrap();
    let (again, h) = b.post(&fx(), &p, &WriteOptions::idempotent("k1")).unwrap();
    assert!(h.replayed);
    assert_eq!(a, again);
    assert_eq!(all_wakes(b, &gx())[0].count, 1);
}

/// §9.5: wakes created and deferred are counted in the write; items delivered in a digest when it is read.
fn metering_counts_wakes_and_deliveries(mk: &Make) {
    let f = mk(BoardConfig { inbox: InboxSettings { wakes_per_actor_hour: 1, ..Default::default() }, ..BoardConfig::local() });
    let b = &f.board;
    post_to(b, &fx(), "a", "ask", "1", &[&gx()]);
    post_to(b, &fx(), "b", "ask", "2", &[&gx()]);
    post_to(b, &fx(), "c", "note", "3", &[&gx()]);
    b.inbox(&gx(), &InboxRequest::default()).unwrap();
    let (m, _) = b.meter(&me()).unwrap();
    assert_eq!(m.counters.get(meter::WAKES_CREATED), Some(&2));
    assert_eq!(m.counters.get(meter::WAKES_DEFERRED), Some(&1));
    assert_eq!(m.counters.get(meter::ITEMS_DELIVERED), Some(&3));
}

fn thread_of<'a>(ts: &'a [ThreadInfo], root: &str) -> &'a ThreadInfo {
    ts.iter().find(|t| t.root.id == root).unwrap_or_else(|| panic!("thread {root} in {ts:?}"))
}

/// §7.4, §8.6: a thread's unread count is its items after the later of the actor's read cursors in the channel and
/// in the thread, not written by the actor; `MarkRead` moves the thread's cursor forward only (back is a no-op that
/// takes no revision), to a cursor, an item id, or (none) the thread's last item; any item of a thread names it.
fn read_state_per_thread(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let root = post_to(b, &fx(), "dev", "note", "the root", &[]).item;
    let r1 = reply_to(b, &gx(), &root.id, "note", "one", &[]).item;
    let other = post_to(b, &fx(), "dev", "note", "another thread", &[]).item;
    let unread = |who: &Caller, t: &str| thread_of(&b.threads(who, "dev", 50).unwrap().0, t).unread;
    assert_eq!(unread(&me(), &root.id), 2, "root and reply");
    assert_eq!(unread(&fx(), &root.id), 1, "its own root is not unread");
    assert_eq!(unread(&gx(), &root.id), 1, "its own reply is not unread");
    // Marked read to the reply (by any item of the thread: here the reply's id names it).
    let (t, h) = b.mark_read(&me(), &r1.id, Some(&root.id)).unwrap();
    assert_eq!((t.thread.as_str(), t.channel.as_str(), t.unread), (root.id.as_str(), "dev", 1));
    let (t, _) = b.mark_read(&me(), &root.id, Some(&r1.id)).unwrap();
    assert_eq!(t.unread, 0);
    assert_eq!(unread(&me(), &other.id), 1, "other threads are not touched");
    // Back is a no-op that takes no revision.
    let (back, h2) = b.mark_read(&me(), &root.id, Some(&root.id)).unwrap();
    assert_eq!(back.cursor, t.cursor, "never back");
    assert_eq!(h2.revision, b.whoami(&me()).unwrap().2.revision);
    assert!(h2.revision > h.revision);
    let r2 = reply_to(b, &fx(), &root.id, "note", "two", &[]).item;
    let _mine = reply_to(b, &me(), &root.id, "note", "mine", &[]).item;
    assert_eq!(unread(&me(), &root.id), 1, "the reply after the cursor; its own is not counted");
    // None: the thread's last item.
    let (t, _) = b.mark_read(&me(), &root.id, None).unwrap();
    assert_eq!(t.unread, 0);
    let _ = r2;
    // The channel's read cursor counts too.
    let r3 = reply_to(b, &fx(), &root.id, "note", "three", &[]).item;
    assert_eq!(unread(&me(), &root.id), 1);
    b.ack_inbox(&me(), &InboxAck { read_cursors: vec![("dev".into(), r3.id.clone())], ..Default::default() }).unwrap();
    assert_eq!(unread(&me(), &root.id), 0);
    assert_eq!(unread(&me(), &other.id), 0);
    // An unknown thread, a bad cursor.
    assert_eq!(b.mark_read(&me(), "nope", None).unwrap_err().code, Code::NotFound);
    assert_eq!(b.follow(&me(), "nope").unwrap_err().code, Code::NotFound);
    assert_eq!(b.mark_read(&me(), &root.id, Some("nope")).unwrap_err().code, Code::Invalid);
}

/// §7.4, §7.6: marking a thread read clears the actor's mentions in it (and only there) and takes its items out of
/// the digest; the channel's unread count stays by the channel's cursor.
fn marking_a_thread_read_clears_its_mentions_and_digest(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let a = post_to(b, &fx(), "dev", "note", "a", &[&gx()]).item;
    let a1 = reply_to(b, &fx(), &a.id, "note", "a1", &[&gx()]).item;
    let c = post_to(b, &fx(), "dev", "note", "c", &[&gx()]).item;
    let i = b.inbox(&gx(), &InboxRequest::all()).unwrap();
    assert_eq!(i.mentions, 3);
    assert_eq!(i.digest.items().count(), 3);
    b.mark_read(&gx(), &a.id, None).unwrap();
    let i = b.inbox(&gx(), &InboxRequest::all()).unwrap();
    assert_eq!(i.mentions, 1, "the thread's mentions are cleared, the other thread's stay");
    let ids: Vec<&str> = i.digest.items().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, vec![c.id.as_str()]);
    let ch = b.channels(&gx(), "dev").unwrap().0;
    assert_eq!((ch[0].unread, ch[0].mentions), (Some(3), Some(1)), "the channel's unread is by its cursor alone");
    // A new reply after the thread's cursor is unread again.
    let a2 = reply_to(b, &fx(), &a1.id, "note", "a2", &[]).item;
    let i = b.inbox(&gx(), &InboxRequest::all()).unwrap();
    assert!(i.digest.items().any(|x| x.id == a2.id));
}

/// §7.4, §7.6: an actor follows a thread it wrote in or was addressed in; a follower gets the thread's items in its
/// digest's `following` section (not waking), its unread count in `Threads`, and the thread in `Inbox`'s `following`
/// while it has unread items.
fn authors_and_addressees_follow_a_thread(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let root = post_to(b, &fx(), "dev", "note", "a question for the team", &[]).item;
    let other = post_to(b, &gx(), "dev", "note", "unrelated", &[]).item;
    let following = |who: &Caller, t: &str| thread_of(&b.threads(who, "dev", 50).unwrap().0, t).following;
    assert!(following(&fx(), &root.id), "the author follows");
    assert!(!following(&gx(), &root.id) && !following(&me(), &root.id));
    let r = reply_to(b, &gx(), &root.id, "note", "an idea", &[&me()]);
    assert!(following(&gx(), &root.id), "a replier follows");
    assert!(following(&me(), &root.id), "an addressee follows");
    assert!(r.deliveries.iter().all(|d| d.actor != fx().actor()), "following does not wake: {:?}", r.deliveries);
    assert!(all_wakes(b, &fx()).is_empty());
    let i = b.inbox(&fx(), &InboxRequest::all()).unwrap();
    let fol: Vec<&str> = i.digest.section(sections::FOLLOWING).unwrap().items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(fol, vec![r.item.id.as_str()], "the reply in the followed thread");
    assert!(i.digest.section(sections::EVIDENCE_NOTES).unwrap().items.iter().any(|x| x.id == other.id), "others' threads stay in evidence-notes");
    assert_eq!(i.following.len(), 1);
    assert_eq!((i.following[0].root.id.as_str(), i.following[0].unread, i.following[0].following), (root.id.as_str(), 1, true));
    assert_eq!(i.following[0].last.id, r.item.id);
    // Read: no longer listed.
    b.mark_read(&fx(), &root.id, None).unwrap();
    assert!(b.inbox(&fx(), &InboxRequest::all()).unwrap().following.is_empty());
    // Newest activity first.
    let t2 = post_to(b, &fx(), "ops", "note", "second", &[]).item;
    reply_to(b, &gx(), &t2.id, "note", "re second", &[]);
    reply_to(b, &gx(), &root.id, "note", "re first", &[]);
    let listed: Vec<String> = b.inbox(&fx(), &InboxRequest::all()).unwrap().following.into_iter().map(|t| t.root.id).collect();
    assert_eq!(listed, vec![root.id.clone(), t2.id.clone()]);
}

/// §7.4: `Unfollow` stops following and stays, whatever the actor writes later, until `Follow`; following twice or
/// unfollowing twice changes nothing (no revision).
fn unfollow_sticks_until_follow(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let root = post_to(b, &fx(), "dev", "note", "root", &[]).item;
    let (u, _) = b.unfollow(&fx(), &root.id).unwrap();
    assert!(!u.following);
    let (_, h) = b.unfollow(&fx(), &root.id).unwrap();
    assert_eq!(h.revision, b.whoami(&me()).unwrap().2.revision, "twice: no revision");
    let before = h.revision;
    reply_to(b, &fx(), &root.id, "note", "my own reply", &[]);
    reply_to(b, &gx(), &root.id, "note", "to fx", &[&fx()]);
    assert!(!thread_of(&b.threads(&fx(), "dev", 50).unwrap().0, &root.id).following, "unfollowed stays unfollowed");
    let i = b.inbox(&fx(), &InboxRequest::all()).unwrap();
    assert!(i.following.is_empty());
    assert!(i.digest.section(sections::FOLLOWING).unwrap().items.is_empty());
    let (fo, h) = b.follow(&fx(), &root.id).unwrap();
    assert!(fo.following);
    assert_eq!(fo.reason.as_deref(), Some(inbox::threads::follow_reasons::FOLLOW));
    assert!(h.revision > before);
    let (again, h2) = b.follow(&fx(), &root.id).unwrap();
    assert!(again.following);
    assert_eq!(h2.revision, h.revision, "following twice changes nothing");
    assert_eq!(b.inbox(&fx(), &InboxRequest::all()).unwrap().following.len(), 1);
    // Unfollowing a thread never followed records it: being addressed later does not follow.
    let t = post_to(b, &gx(), "dev", "note", "elsewhere", &[]).item;
    b.unfollow(&me(), &t.id).unwrap();
    reply_to(b, &gx(), &t.id, "ask", "ada?", &[&me()]);
    assert!(!thread_of(&b.threads(&me(), "dev", 50).unwrap().0, &t.id).following);
}
