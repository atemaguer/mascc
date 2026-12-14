//! Several servers on one database (spec/board.md §10.2): each server is a store of its own (its own connections,
//! listener and in-memory state: the "board exists" flag, the schema validators, the counts reads keep, the reaper)
//! on one Postgres schema. What one server does, the other sees. Each test skips unless `MASCC_TEST_POSTGRES_URL` is
//! set.
#![cfg(feature = "postgres")]

use mascc_board::*;
use mascc_kernel::postgres::testing::{self, TestSchema};
use mascc_kernel::{LeaseBounds, ManualClock, StoreConfig};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

const START: i64 = 1_800_000_000_000;

/// Two servers' handles on one board. Declared before the schema: dropped first.
struct Two {
    a: Board,
    b: Board,
    /// One clock for both, as the database's clock is in production.
    clock: Arc<ManualClock>,
    _schema: TestSchema,
}

impl Two {
    /// The board `name` of the project, as each server opens it.
    fn on(&self, name: &str) -> (Board, Board) {
        let open = |s: &Board| Board::open(s.store().clone(), BoardConfig { address: BoardAddress::new("local", "local", name).unwrap(), ..BoardConfig::local() }).unwrap();
        (open(&self.a), open(&self.b))
    }
}

fn two() -> Option<Two> {
    let url = testing::url()?;
    let schema = TestSchema::new(&url);
    let clock = Arc::new(ManualClock::new(START));
    let config = StoreConfig { clock: clock.clone(), lease: LeaseBounds { min: Duration::from_millis(1), max: Duration::from_secs(24 * 3600), default: Duration::from_secs(60) } };
    let store = || Board::postgres_store(&schema.url(), config.clone(), Default::default()).unwrap();
    let (sa, sb) = (store(), store());
    assert!(!Arc::ptr_eq(&sa, &sb));
    Some(Two { a: Board::open(sa, BoardConfig::local()).unwrap(), b: Board::open(sb, BoardConfig::local()).unwrap(), clock, _schema: schema })
}

fn ada() -> Caller {
    Caller::person("ada")
}
fn bob() -> Caller {
    Caller::person("bob")
}
fn fx() -> Caller {
    Caller::agent(&Principal::person("ada").unwrap(), "fx")
}
fn none() -> WriteOptions {
    WriteOptions::default()
}
fn head(b: &Board) -> u64 {
    b.store().head(b.tenant()).unwrap()
}
fn counter(b: &Board, k: &str) -> u64 {
    b.meter(&ada()).unwrap().0.counters.get(k).copied().unwrap_or(0)
}

/// A schema registered on one server is checked on the other: a mismatch is refused, a match is taken, a version
/// registered later is found (nothing unknown is remembered), and a version stays immutable whichever server asks.
#[test]
fn schemas_registered_on_one_are_checked_on_the_other() {
    let Some(t) = two() else { return };
    let doc = json!({"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]});
    t.a.register_schema(&ada(), "acme.n", 1, doc.clone(), None).unwrap();
    let with = |b: &Board, v: u32, data: serde_json::Value| b.post(&ada(), &Post { data: vec![DataBlock::new("acme.n", v, data)], ..Post::new("dev", "x") }, &none());
    assert!(with(&t.b, 1, json!({"n": "one"})).unwrap_err().is(Code::Invalid, "schema-mismatch"));
    with(&t.b, 1, json!({"n": 1})).unwrap();
    assert!(with(&t.b, 2, json!({"n": 1})).unwrap_err().is(Code::Invalid, "schema-unknown"));
    t.a.register_schema(&ada(), "acme.n", 2, json!({"type": "object", "properties": {"n": {"type": "string"}}}), None).unwrap();
    with(&t.b, 2, json!({"n": "two"})).unwrap();
    assert!(with(&t.b, 2, json!({"n": 2})).unwrap_err().is(Code::Invalid, "schema-mismatch"));
    let other = json!({"type": "object"});
    assert!(t.b.register_schema(&ada(), "acme.n", 1, other, None).unwrap_err().is(Code::Conflict, "schema-immutable"));
    assert_eq!(t.b.register_schema(&ada(), "acme.n", 1, doc, None).unwrap().0.version, 1, "the same document again is a no-op");
}

/// A board made by an `Open` on one server exists on the other (for a caller without `manage` too), and so does one
/// made by a write; making one takes no revision; one never made is still not there.
#[test]
fn a_board_made_on_one_is_seen_on_the_other() {
    let Some(t) = two() else { return };
    t.a.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("ada").unwrap()), Pattern::Any, Verbs::ALL), None).unwrap();
    t.a.put_grant(&ada(), Grant::new(Subject::Everyone, Pattern::Any, Verbs::parse("read,post").unwrap()), None).unwrap();
    let before = head(&t.a);
    let (side_a, side_b) = t.on("side");
    assert!(side_b.whoami(&bob()).unwrap_err().is(Code::NotFound, "board"), "not made yet");
    assert!(!side_b.exists().unwrap());
    side_a.whoami(&ada()).unwrap();
    assert_eq!(head(&t.b), before, "making a board takes no revision");
    assert!(side_b.exists().unwrap());
    side_b.whoami(&bob()).expect("made on a, seen on b");
    // A third server, started after: it reads the marker from the store.
    let (_, side_c) = t.on("side");
    side_c.whoami(&bob()).unwrap();

    let (used_a, used_b) = t.on("used");
    used_a.whoami(&ada()).unwrap();
    used_a.post(&ada(), &Post::new("dev", "a board with events"), &none()).unwrap();
    used_b.whoami(&bob()).unwrap();
    let (_, never) = t.on("never");
    assert!(never.whoami(&bob()).unwrap_err().is(Code::NotFound, "board"));
}

/// The counts reads keep in memory reach the store, from each server, without a revision: the totals are the sum
/// over the servers, exactly, with writers of both servers running at once (two writes of one server at once do not
/// both add the same counts).
#[test]
fn metering_adds_up() {
    let Some(t) = two() else { return };
    const THREADS: usize = 4;
    const EACH: usize = 10;
    let quick = WaitOptions { limit: 10, timeout: Duration::from_millis(1) };
    std::thread::scope(|s| {
        for i in 0..THREADS {
            let b = if i % 2 == 0 { t.a.clone() } else { t.b.clone() };
            s.spawn(move || {
                for j in 0..EACH {
                    b.wait(&ada(), None, &Filter::default(), &quick).unwrap();
                    b.post(&ada(), &Post::new("dev", format!("{i}.{j}")), &none()).unwrap();
                }
            });
        }
    });
    // A read-only stretch on b: its waits are written only by a flush.
    for _ in 0..5 {
        t.b.wait(&ada(), None, &Filter::default(), &quick).unwrap();
    }
    let h = head(&t.a);
    assert!(t.b.flush_meter().unwrap());
    t.a.flush_meter().unwrap();
    assert!(!t.b.flush_meter().unwrap(), "nothing left");
    assert_eq!(head(&t.a), h, "a flush takes no revision");
    assert_eq!(counter(&t.a, meter::WAITS), (THREADS * EACH + 5) as u64, "every wait of both servers, once");
    assert_eq!(counter(&t.b, meter::ITEMS_WRITTEN), (THREADS * EACH) as u64);

    // The reaper flushes each tick, and once more when it stops.
    t.b.wait(&ada(), None, &Filter::default(), &quick).unwrap();
    let reaper = t.b.spawn_reaper(Duration::from_millis(20));
    let since = Instant::now();
    while counter(&t.a, meter::WAITS) < (THREADS * EACH + 6) as u64 {
        assert!(since.elapsed() < Duration::from_secs(20), "the reaper did not flush");
        std::thread::sleep(Duration::from_millis(20));
    }
    let b2 = Board::open(t.b.store().clone(), BoardConfig::local()).unwrap();
    drop(reaper);
    let reaper = b2.spawn_reaper(Duration::from_secs(3600));
    b2.wait(&ada(), None, &Filter::default(), &quick).unwrap();
    drop(reaper);
    assert_eq!(counter(&t.a, meter::WAITS), (THREADS * EACH + 7) as u64, "flushed when the reaper stopped");
    assert_eq!(head(&t.a), h, "still no revision");
}

/// An expired claim is ended once, with both servers' reapers running (and reaping by hand at once besides): one
/// `claim.expired`, one attempt counted, the task open again.
#[test]
fn claims_expire_once() {
    let Some(t) = two() else { return };
    let task = t.a.create_task(&ada(), "dev", &TaskDraft::new("build"), &none()).unwrap().0.task;
    let claimed = t.b.claim_task(&fx(), &ClaimRequest::task(&task.id).lease_ms(60_000), &none()).unwrap().0.claim;
    let cursor = t.a.whoami(&ada()).unwrap().2.cursor.to_string();
    let reapers = [t.a.spawn_reaper(Duration::from_millis(5)), t.b.spawn_reaper(Duration::from_millis(5))];
    t.clock.advance(Duration::from_secs(61));
    let by_hand: Vec<String> = std::thread::scope(|s| {
        let hands: Vec<_> = (0..4).map(|i| {
            let b = if i % 2 == 0 { t.a.clone() } else { t.b.clone() };
            s.spawn(move || b.reap_expired_claims().unwrap())
        }).collect();
        hands.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    assert!(by_hand.len() <= 1, "{by_hand:?}");
    let since = Instant::now();
    let open = loop {
        let (item, _) = t.b.get(&ada(), &task.id).unwrap();
        let state = item.task.as_ref().unwrap().state;
        if state != TaskState::Claimed {
            break item;
        }
        assert!(since.elapsed() < Duration::from_secs(20), "no reaper ended the claim");
        std::thread::sleep(Duration::from_millis(10));
    };
    // Let both reapers tick a few more times.
    std::thread::sleep(Duration::from_millis(100));
    drop(reapers);
    let events = t.a.wait(&ada(), Some(&cursor), &Filter::default(), &WaitOptions { limit: 1000, timeout: Duration::from_millis(50) }).unwrap().events;
    let expired: Vec<&Event> = events.iter().filter(|e| e.event_type == "mascc.board.claim.expired.v1").collect();
    assert_eq!(expired.len(), 1, "{:?}", events.iter().map(|e| &e.event_type).collect::<Vec<_>>());
    assert_eq!(expired[0].data["claim"]["token"].as_u64(), Some(claimed.token));
    let task_now = open.task.as_ref().unwrap();
    assert_eq!((task_now.state, task_now.attempts), (TaskState::Open, 1));
    // Claimable again, on either server.
    t.a.claim_task(&fx(), &ClaimRequest::task(&task.id), &none()).unwrap();
}
