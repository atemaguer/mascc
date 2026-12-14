//! The inbox's rules that need a task (§5.3, §6.1, §7.1, §7.5–§7.7), on both kernel backends: what the work part asks
//! of the inbox through the part API (`set_origin`, `wake_for`, its digest section and its originating items). Tasks
//! are made and claimed directly in a write, so that the inbox's side is tested alone. An answer that unblocks a task
//! is in tests/tasks.rs.

use super::model::{kinds, Task, TaskState};
use super::{reasons, SECTION_TASKS};
use crate::inbox::{board_actor, brakes, sections, Delivery, DeliveryOutcome, InboxAck, InboxRequest, Wake, HOUR_MS};
use crate::model::{Item, Tier};
use crate::part::{set_origin, wake_for, Board, Caller, Outcome};
use crate::{BoardConfig, Post, Posted, Reply, WriteOptions};
use mascc_kernel::clock::ManualClock;
use mascc_kernel::StoreConfig;
use std::sync::Arc;
use std::time::Duration;

struct Fx {
    board: Board,
    clock: Arc<ManualClock>,
    /// What must live as long as the board: its temporary directory, or its Postgres schema. Declared after it.
    _guard: Option<Box<dyn std::any::Any>>,
}

fn sqlite() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let board = Board::open_sqlite_with(&dir.path().join("board.db"), BoardConfig::local(), StoreConfig { clock: clock.clone(), ..Default::default() }).unwrap();
    Fx { board, clock, _guard: Some(Box::new(dir)) }
}

fn memory() -> Fx {
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    Fx { board: Board::open_memory(BoardConfig::local(), StoreConfig { clock: clock.clone(), ..Default::default() }).unwrap(), clock, _guard: None }
}

#[cfg(feature = "postgres")]
fn postgres() -> Option<Fx> {
    let url = mascc_kernel::postgres::testing::url()?;
    let schema = mascc_kernel::postgres::testing::TestSchema::new(&url);
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let store = Board::postgres_store(&schema.url(), StoreConfig { clock: clock.clone(), ..Default::default() }, Default::default()).unwrap();
    Some(Fx { board: Board::open(store, BoardConfig::local()).unwrap(), clock, _guard: Some(Box::new(schema)) })
}

macro_rules! on_both {
    ($($t:ident),* $(,)?) => {
        mod sqlite_backend { $( #[test] fn $t() { super::$t(super::sqlite()) } )* }
        mod memory_backend { $( #[test] fn $t() { super::$t(super::memory()) } )* }
        // On Postgres: each test skips (returns) unless MASCC_TEST_POSTGRES_URL is set.
        #[cfg(feature = "postgres")]
        mod postgres_backend { $( #[test] fn $t() { if let Some(f) = super::postgres() { super::$t(f) } } )* }
    };
}

on_both!(
    the_pair_brake_per_originating_task,
    the_held_task_is_the_originating_task_elsewhere,
    a_claim_wakes_the_claimant_with_the_task,
    a_claim_does_not_wake_the_claimant_with_its_own_item,
    task_events_wake,
    the_digest_has_the_actors_tasks,
);

fn me() -> Caller {
    Caller::person("ada")
}
fn agent(n: &str) -> Caller {
    Caller::agent(&mascc_identity::Principal::person("ada").unwrap(), n)
}

/// A task root, as `CreateTask` will make it.
fn new_task(b: &Board, who: &Caller, channel: &str, title: &str) -> Item {
    let (p, _) = b
        .write::<Posted>(who, None, |ctx| {
            let mut t = Task::open();
            t.owner = Some(who.actor());
            let item = Item {
                id: crate::part::new_id(ctx.now_ms()),
                thread: String::new(),
                kind: kinds::TASK.to_string(),
                message_kind: None,
                channel: channel.to_string(),
                seq: 0,
                short_key: String::new(),
                reply_to: None,
                author: who.actor(),
                tier: b.tier_of(who),
                to: vec![],
                title: title.to_string(),
                text: String::new(),
                labels: [("mascc.task".to_string(), "ready".to_string())].into(),
                data: vec![],
                refs: vec![],
                reactions: vec![],
                task: Some(Task { ready: true, ..t }),
                revision: ctx.revision(),
                created_at: ctx.now_ms(),
                edited_at: None,
                deleted: false,
                hops: 0,
                proposal_status: None,
            };
            let item = Item { thread: item.id.clone(), ..item };
            Ok(Outcome::Changed(b.insert(ctx, item, None)?))
        })
        .unwrap();
    p.item
}

/// Claim a task for `who` (as `ClaimTask` will: holder, state, the held record, the brief's wake).
fn claim(b: &Board, who: &Caller, task: &str) -> Delivery {
    b.write::<Delivery>(who, None, |ctx| {
        let mut s = b.load(ctx, task)?;
        let t = s.item.task.as_mut().unwrap();
        t.holder = Some(who.actor());
        t.state = TaskState::Claimed;
        t.attempts += 1;
        s.item.revision = ctx.revision();
        b.save(ctx, &s)?;
        set_origin(ctx, &who.actor(), Some(task))?;
        Ok(Outcome::Changed(b.wake_claimant(ctx, &who.actor(), &s)?))
    })
    .unwrap()
    .0
}

fn reply(b: &Board, who: &Caller, parent: &str, kind: &str, text: &str, to: &[&Caller]) -> Posted {
    let r = Reply { message_kind: kind.into(), to: to.iter().map(|c| c.actor()).collect(), ..Reply::new(parent, text) };
    b.reply(who, &r, &WriteOptions::default()).unwrap().0
}

fn delivery<'a>(p: &'a Posted, to: &Caller) -> &'a Delivery {
    p.deliveries.iter().find(|d| d.actor == to.actor()).unwrap_or_else(|| panic!("{:?}", p.deliveries))
}

fn ack_all(b: &Board, who: &Caller) {
    let ids = b.inbox(who, &InboxRequest::all()).unwrap().wakes.into_iter().map(|w| w.id).collect();
    b.ack_inbox(who, &InboxAck { wakes: ids, ..Default::default() }).unwrap();
}

fn notices(b: &Board, thread: &str) -> Vec<Item> {
    b.read(&me(), &crate::ReadRequest::thread(thread)).unwrap().items.into_iter().filter(|i| i.author == board_actor()).collect()
}

/// §7.7: wakes between one pair of actors per originating task are limited (3, both ways); the task's owner gets one
/// notice at the `observed` tier, in the task's thread, for the brake.
fn the_pair_brake_per_originating_task(f: Fx) {
    let b = &f.board;
    let (fx, gx) = (agent("fx"), agent("gx"));
    let t = new_task(b, &me(), "dev", "the originating task");
    let mut outcomes = vec![];
    for i in 0..4 {
        let (from, to) = if i % 2 == 0 { (&fx, &gx) } else { (&gx, &fx) };
        let r = reply(b, from, &t.id, "ask", &format!("ask {i}"), &[to]);
        let d = delivery(&r, to);
        outcomes.push((d.outcome, d.brake.clone()));
        ack_all(b, to);
    }
    assert!(outcomes[..3].iter().all(|o| o.0 == DeliveryOutcome::Debounced), "{outcomes:?}");
    assert_eq!(outcomes[3], (DeliveryOutcome::Deferred, Some(brakes::PAIR_TASK.to_string())));
    let n = notices(b, &t.id);
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!((n[0].tier, n[0].message_kind.as_deref(), n[0].to.clone()), (Tier::Observed, Some("note"), vec![me().actor()]));
    // Another pair in the same task is not braked by this one.
    let hx = agent("hx");
    let r = reply(b, &fx, &t.id, "ask", "hx?", &[&hx]);
    assert_eq!(delivery(&r, &hx).outcome, DeliveryOutcome::Debounced);
    // The same brake again within the hour tells the owner nothing more.
    let r = reply(b, &gx, &t.id, "ask", "more", &[&fx]);
    assert_eq!(delivery(&r, &fx).outcome, DeliveryOutcome::Deferred);
    assert_eq!(notices(b, &t.id).len(), 1, "once per brake and hour");
    ack_all(b, &fx);
    f.clock.advance(Duration::from_millis(HOUR_MS as u64));
    let r = reply(b, &gx, &t.id, "ask", "an hour on", &[&fx]);
    assert_eq!(delivery(&r, &fx).outcome, DeliveryOutcome::Debounced, "the window moved");
}

/// §7.7: with no task thread, the originating task is the task the author holds.
fn the_held_task_is_the_originating_task_elsewhere(f: Fx) {
    let b = &f.board;
    let (fx, gx) = (agent("fx"), agent("gx"));
    let t = new_task(b, &me(), "dev", "fx's task");
    claim(b, &fx, &t.id);
    let mut last = None;
    for i in 0..4 {
        let p = Post { message_kind: "ask".into(), to: vec![gx.actor()], ..Post::new(format!("side{i}"), format!("q{i}")) };
        let r = b.post(&fx, &p, &WriteOptions::default()).unwrap().0;
        last = Some(delivery(&r, &gx).clone());
    }
    let d = last.unwrap();
    assert_eq!((d.outcome, d.brake.as_deref()), (DeliveryOutcome::Deferred, Some(brakes::PAIR_TASK)));
    assert_eq!(notices(b, &t.id).len(), 1, "told in the originating task's thread");
    // An agent with no task and no task thread has no originating task: no pair brake.
    let (hx, jx) = (agent("hx"), agent("jx"));
    for i in 0..5 {
        let p = Post { message_kind: "ask".into(), to: vec![jx.actor()], ..Post::new(format!("free{i}"), "q") };
        let r = b.post(&hx, &p, &WriteOptions::default()).unwrap().0;
        assert_eq!(delivery(&r, &jx).outcome, DeliveryOutcome::Debounced, "#{i}");
    }
}

/// §6.1, §7.5: claiming a task wakes the claimant at once with the task's root, its brief (reason `brief`). An item
/// of kind `brief` in the thread is a name like any (the kind of earlier versions): the wake still starts at the root.
fn a_claim_wakes_the_claimant_with_the_task(f: Fx) {
    let b = &f.board;
    let fx = agent("fx");
    let t = new_task(b, &me(), "dev", "t");
    reply(b, &me(), &t.id, "brief", "objective, scope, output, command", &[]);
    reply(b, &me(), &t.id, "note", "a note after it", &[]);
    let d = claim(b, &fx, &t.id);
    assert_eq!(d.outcome, DeliveryOutcome::Woke, "at once");
    let w: Vec<Wake> = b.inbox(&fx, &InboxRequest::default()).unwrap().wakes.into_iter().filter(|w| w.thread == t.id).collect();
    assert_eq!(w.len(), 1);
    assert_eq!((w[0].reason.as_str(), w[0].first_item.as_str()), (reasons::BRIEF, t.id.as_str()));
}

/// §6.1, §7.5: an item never wakes its author: claiming a task the claimant wrote creates no wake; a task someone else
/// wrote wakes it.
fn a_claim_does_not_wake_the_claimant_with_its_own_item(f: Fx) {
    let b = &f.board;
    let relay = agent("relay");
    let own = new_task(b, &relay, "dev", "my person's work");
    let d = claim(b, &relay, &own.id);
    assert_eq!((d.outcome, d.wake), (DeliveryOutcome::NotWaking, None), "its own root");
    assert!(b.inbox(&relay, &InboxRequest::all()).unwrap().wakes.is_empty());
    let other = new_task(b, &me(), "dev", "someone else's");
    reply(b, &relay, &other.id, "brief", "my own words in it", &[]);
    assert_eq!(claim(b, &relay, &other.id).outcome, DeliveryOutcome::Woke);
    let w = b.inbox(&relay, &InboxRequest::all()).unwrap().wakes;
    assert_eq!((w.len(), w[0].first_item.as_str()), (1, other.id.as_str()));
}

/// §7.5: a task event an actor waits on wakes it (reason `task`), debounced, coalesced like any other.
fn task_events_wake(f: Fx) {
    let b = &f.board;
    let gx = agent("gx");
    let t = new_task(b, &me(), "dev", "t");
    let d = b
        .write::<Delivery>(&me(), None, |ctx| {
            let root = b.load(ctx, &t.id)?.item;
            Ok(Outcome::Changed(wake_for(ctx, &gx.actor(), &root, reasons::TASK, false, false)?))
        })
        .unwrap()
        .0;
    assert_eq!(d.outcome, DeliveryOutcome::Debounced);
    let w = b.inbox(&gx, &InboxRequest::all()).unwrap().wakes;
    assert_eq!((w[0].reason.as_str(), w[0].first_item.as_str()), (reasons::TASK, t.id.as_str()));
}

/// §7.6: the tasks section has the roots of tasks the actor owns, holds or is pinned to, as they are now.
fn the_digest_has_the_actors_tasks(f: Fx) {
    let b = &f.board;
    let (fx, gx) = (agent("fx"), agent("gx"));
    let mine = new_task(b, &me(), "dev", "held by gx");
    claim(b, &gx, &mine.id);
    let other = new_task(b, &me(), "dev", "nobody's");
    let d = b.inbox(&gx, &InboxRequest::default()).unwrap().digest;
    let tasks: Vec<&String> = d.section(SECTION_TASKS).unwrap().items.iter().map(|i| &i.id).collect();
    assert_eq!(tasks, vec![&mine.id]);
    let root = &d.section(SECTION_TASKS).unwrap().items[0];
    assert_eq!(root.task.as_ref().unwrap().holder, Some(gx.actor()), "as it is now");
    assert!(d.section(sections::EVIDENCE_NOTES).unwrap().items.iter().any(|i| i.id == other.id));
    assert!(b.inbox(&fx, &InboxRequest::default()).unwrap().digest.section(SECTION_TASKS).unwrap().items.is_empty());
}
