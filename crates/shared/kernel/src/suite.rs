//! The backend-neutral test suite: what every [`Store`] backend must do. Each function takes a factory that opens a
//! fresh, empty store with the given config, and panics on a failure. A backend's tests run them all with
//! [`store_suite!`](crate::store_suite):
//!
//! ```ignore
//! fn make(config: StoreConfig) -> Subject { Subject::new(Arc::new(MyStore::new(config))) }
//! mascc_kernel::store_suite!(make);
//! ```
//!
//! The tests use a [`ManualClock`]: time moves only when a test moves it. Waits that should be immediate are bounded
//! by timeouts far above any plausible load (tens of seconds), never by tight wall-clock limits.

use crate::lease::{self, lease_stream, LeaseBounds};
use crate::{
    wait_from, Committed, Error, Event, Expect, ExpectSeq, ManualClock, NewEvent, Record, Result, Revision, Store, StoreConfig, StoreExt, Tenant, Transacted, Txn, TxnEnd,
    WaitOptions, WriteOptions,
};
use std::any::Any;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A store under test, and whatever must live as long as it (a temporary directory).
pub struct Subject {
    /// Declared first: dropped before the guard.
    pub store: Arc<dyn Store>,
    guard: Option<Box<dyn Any + Send>>,
}

impl Subject {
    pub fn new(store: Arc<dyn Store>) -> Subject {
        Subject { store, guard: None }
    }

    /// Keep `g` alive with the store.
    pub fn guard(mut self, g: impl Any + Send) -> Subject {
        self.guard = Some(Box::new(g));
        self
    }
}

/// Opens a fresh store.
pub type Make = dyn Fn(StoreConfig) -> Subject;

/// Run every test of the suite as a `#[test]` of the calling module, with the factory `$make`.
#[macro_export]
macro_rules! store_suite {
    ($make:expr) => {
        $crate::store_suite!($make, when true);
    };
    // Each test returns at once (a skip) unless `$cond` holds: for a backend that needs a server to test against.
    ($make:expr, when $cond:expr) => {
        $crate::store_suite!(@tests $make; $cond;
            revisions_are_gapless_and_in_commit_order,
            reads_never_split_a_revision,
            key_expectations,
            stream_expectations,
            compare_and_set,
            scans,
            idempotent_writes,
            lease_holder_dies,
            lease_holder_stalls_past_expiry_then_writes,
            duplicate_acquire,
            only_the_store_clock_decides,
            wait_from_loses_nothing_between_check_and_wait,
            wait_from_filters_and_times_out,
            compacted_cursor,
            tenants_are_isolated,
            names_are_checked,
            touch_lease_takes_no_revision,
            expire_lease_in_a_transaction,
            longest_names_are_stored,
            amend_takes_no_revision,
            clear_stream_keeps_its_sequence
        );
    };
    (@tests $make:expr; $cond:expr; $($name:ident),*) => {
        $(
            #[test]
            fn $name() {
                if !($cond) {
                    return;
                }
                $crate::suite::$name(&$make)
            }
        )*
    };
}

const START_MS: i64 = 1_800_000_000_000;

fn bounds() -> LeaseBounds {
    LeaseBounds { min: Duration::from_secs(1), max: Duration::from_secs(60), default: Duration::from_secs(10) }
}

fn open(make: &Make) -> (Subject, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(START_MS));
    let s = make(StoreConfig { clock: clock.clone(), lease: bounds() });
    (s, clock)
}

fn tenant(name: &str) -> Tenant {
    Tenant::new(name).unwrap()
}

fn write(store: &dyn Store, t: &Tenant, body: impl FnOnce(&mut dyn Txn) -> Result<()>) -> Result<Committed> {
    store.write_with(t, &WriteOptions::default(), |txn| body(txn).map(|_| vec![]))
}

fn emit(store: &dyn Store, t: &Tenant, stream: &str, data: &str) -> Revision {
    write(store, t, |txn| txn.append(stream, &[NewEvent::new("e", data)], ExpectSeq::Any).map(|_| ())).unwrap().revision
}

fn datas(events: &[Event]) -> Vec<String> {
    events.iter().map(|e| String::from_utf8_lossy(&e.data).into_owned()).collect()
}

/// Revisions start at 1, take one per committed write (none for a failed or rolled-back one), and are visible in
/// commit order: a reader never sees revision r + 1 without r.
pub fn revisions_are_gapless_and_in_commit_order(make: &Make) {
    let (s, clock) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    assert_eq!(st.head(&t).unwrap(), 0);
    let empty = st.read(&t, 1, 10).unwrap();
    assert_eq!((empty.events.len(), empty.as_of, empty.next), (0, 0, 1));

    assert_eq!(emit(st, &t, "a", "1"), 1);
    clock.advance(Duration::from_millis(5));
    let failed = write(st, &t, |txn| {
        txn.append("a", &[NewEvent::new("e", "lost")], ExpectSeq::Any)?;
        Err(Error::caller("no"))
    });
    assert!(matches!(failed, Err(Error::Caller(_))));
    let rolled = st
        .transact(&t, &mut |txn| {
            txn.append("a", &[NewEvent::new("e", "rolled")], ExpectSeq::Any)?;
            Ok(TxnEnd::Rollback(b"why".to_vec()))
        })
        .unwrap();
    assert_eq!((rolled.revision, rolled.output), (None, b"why".to_vec()));
    let two = write(st, &t, |txn| {
        txn.append("a", &[NewEvent::new("e", "2a"), NewEvent::new("e", "2b")], ExpectSeq::Any)?;
        txn.append("b", &[NewEvent::new("e", "2c")], ExpectSeq::Any).map(|_| ())
    })
    .unwrap();
    assert_eq!(two.revision, 2);
    let only_records = write(st, &t, |txn| txn.put("t", "k", b"v", Expect::Any)).unwrap();
    assert_eq!(only_records.revision, 3, "a write with no events still takes its revision");
    assert_eq!(emit(st, &t, "a", "4"), 4);
    assert_eq!(st.head(&t).unwrap(), 4);

    let page = st.read(&t, 1, 100).unwrap();
    assert_eq!(datas(&page.events), ["1", "2a", "2b", "2c", "4"]);
    let at: Vec<(u64, u32)> = page.events.iter().map(|e| (e.revision, e.index)).collect();
    assert_eq!(at, [(1, 0), (2, 0), (2, 1), (2, 2), (4, 0)]);
    let seqs: Vec<(&str, u64)> = page.events.iter().map(|e| (e.stream.as_str(), e.seq)).collect();
    assert_eq!(seqs, [("a", 1), ("a", 2), ("a", 3), ("b", 1), ("a", 4)]);
    assert_eq!(page.events[0].time_ms, START_MS);
    assert_eq!(page.events[1].time_ms, START_MS + 5);
    assert_eq!((page.as_of, page.next), (4, 5));
    let past = st.read(&t, 5, 10).unwrap();
    assert_eq!((past.events.len(), past.as_of, past.next), (0, 4, 5));

    // Concurrent writers: gapless, each revision once; readers see a prefix of the revisions, never a hole.
    let c = tenant("concurrent");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader = {
        let store = s.store.clone();
        let c = c.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut reads = 0;
            while !stop.load(Ordering::SeqCst) || reads == 0 {
                let p = store.read(&c, 1, 10_000).unwrap();
                let revs: Vec<u64> = p.events.iter().map(|e| e.revision).collect();
                assert_eq!(revs, (1..=p.as_of).collect::<Vec<_>>(), "a reader saw a hole");
                reads += 1;
            }
        })
    };
    let writers: Vec<_> = (0..4)
        .map(|w| {
            let store = s.store.clone();
            let c = c.clone();
            std::thread::spawn(move || (0..25).map(|i| emit(store.as_ref(), &c, "s", &format!("{w}.{i}"))).collect::<Vec<_>>())
        })
        .collect();
    let mut revs: Vec<u64> = writers.into_iter().flat_map(|w| w.join().unwrap()).collect();
    stop.store(true, Ordering::SeqCst);
    reader.join().unwrap();
    revs.sort();
    assert_eq!(revs, (1..=100).collect::<Vec<_>>());
    let all = st.read(&c, 1, 1000).unwrap();
    assert_eq!(all.events.iter().map(|e| e.seq).collect::<Vec<_>>(), (1..=100).collect::<Vec<_>>(), "stream order is commit order");
}

/// A page holds at most `limit` events, except that a revision's events are never split.
pub fn reads_never_split_a_revision(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    emit(st, &t, "a", "1");
    write(st, &t, |txn| txn.append("a", &[NewEvent::new("e", "2a"), NewEvent::new("e", "2b"), NewEvent::new("e", "2c")], ExpectSeq::Any).map(|_| ())).unwrap();
    emit(st, &t, "a", "3");
    let p = st.read(&t, 1, 2).unwrap();
    assert_eq!(datas(&p.events), ["1", "2a", "2b", "2c"]);
    assert_eq!((p.as_of, p.next), (3, 3));
    let p = st.read(&t, 2, 1).unwrap();
    assert_eq!(datas(&p.events), ["2a", "2b", "2c"]);
    assert_eq!(p.next, 3);
    let mut cursor = 1;
    let mut got = vec![];
    loop {
        let p = st.read(&t, cursor, 1).unwrap();
        if p.events.is_empty() {
            break;
        }
        got.extend(datas(&p.events));
        cursor = p.next;
    }
    assert_eq!(got, ["1", "2a", "2b", "2c", "3"]);
    assert_eq!(cursor, 4);
}

/// A write that expects a key's last revision fails with a typed error when it is not, keeping nothing.
pub fn key_expectations(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    let r1 = write(st, &t, |txn| txn.put("item", "a", b"one", Expect::Absent)).unwrap().revision;
    let rec = st.get(&t, "item", "a").unwrap().unwrap();
    assert_eq!((rec.value.as_slice(), rec.revision), (&b"one"[..], r1));

    let again = write(st, &t, |txn| txn.put("item", "a", b"dup", Expect::Absent));
    assert!(matches!(again, Err(Error::KeyExpectation { ref key, expected: Expect::Absent, actual: Some(r), .. }) if key == "a" && r == r1), "{again:?}");

    let r2 = write(st, &t, |txn| txn.put("item", "a", b"two", Expect::Revision(r1))).unwrap().revision;
    let stale = write(st, &t, |txn| {
        txn.put("item", "b", b"sibling", Expect::Absent)?;
        txn.put("item", "a", b"lost update", Expect::Revision(r1))
    });
    assert!(matches!(stale, Err(Error::KeyExpectation { actual: Some(r), .. }) if r == r2), "{stale:?}");
    assert_eq!(st.get(&t, "item", "b").unwrap(), None, "a failed expectation keeps nothing of its transaction");
    assert_eq!(st.head(&t).unwrap(), r2, "and takes no revision");
    assert_eq!(st.get(&t, "item", "a").unwrap().unwrap().value, b"two");

    let missing = write(st, &t, |txn| txn.put("item", "nope", b"x", Expect::Revision(1)));
    assert!(matches!(missing, Err(Error::KeyExpectation { actual: None, .. })), "{missing:?}");
    let wrong_delete = write(st, &t, |txn| txn.delete("item", "a", Expect::Revision(r1)).map(|_| ()));
    assert!(matches!(wrong_delete, Err(Error::KeyExpectation { .. })));
    let mut existed = None;
    write(st, &t, |txn| {
        existed = Some(txn.delete("item", "a", Expect::Revision(r2))?);
        assert_eq!(txn.get("item", "a")?, None, "a transaction reads its own writes");
        Ok(())
    })
    .unwrap();
    assert_eq!(existed, Some(true));
    assert_eq!(st.get(&t, "item", "a").unwrap(), None);
    let r = write(st, &t, |txn| txn.put("item", "a", b"back", Expect::Absent)).unwrap().revision;
    assert_eq!(st.get(&t, "item", "a").unwrap().unwrap().revision, r);
}

/// An append that expects a stream's last sequence fails with a typed error when it is not, keeping nothing.
pub fn stream_expectations(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    let mut seqs = vec![];
    write(st, &t, |txn| {
        seqs = txn.append("chan", &[NewEvent::new("e", "1"), NewEvent::new("e", "2")], ExpectSeq::Seq(0))?;
        assert_eq!(txn.last_seq_raw("chan")?, 2);
        Ok(())
    })
    .unwrap();
    assert_eq!(seqs, [1, 2]);
    let behind = write(st, &t, |txn| {
        txn.put("x", "y", b"z", Expect::Any)?;
        txn.append("chan", &[NewEvent::new("e", "late")], ExpectSeq::Seq(0)).map(|_| ())
    });
    assert!(matches!(behind, Err(Error::StreamExpectation { ref stream, expected: 0, actual: 2 }) if stream == "chan"), "{behind:?}");
    assert_eq!(st.get(&t, "x", "y").unwrap(), None);
    write(st, &t, |txn| txn.append("chan", &[NewEvent::new("e", "3")], ExpectSeq::Seq(2)).map(|_| ())).unwrap();
    write(st, &t, |txn| txn.append("other", &[NewEvent::new("e", "o1")], ExpectSeq::Seq(0)).map(|_| ())).unwrap();
    let only_check = write(st, &t, |txn| txn.append("chan", &[], ExpectSeq::Seq(2)).map(|_| ()));
    assert!(matches!(only_check, Err(Error::StreamExpectation { expected: 2, actual: 3, .. })));

    let p = st.read_stream(&t, "chan", 2, 10).unwrap();
    assert_eq!(datas(&p.events), ["2", "3"]);
    assert_eq!((p.last_seq, p.as_of), (3, 3));
    let p = st.read_stream(&t, "chan", 1, 2).unwrap();
    assert_eq!(datas(&p.events), ["1", "2"]);
    let none = st.read_stream(&t, "never", 1, 10).unwrap();
    assert_eq!((none.events.len(), none.last_seq), (0, 0));
    assert_eq!(st.read_stream(&t, "other", 0, 10).unwrap().events[0].seq, 1);
}

/// Compare-and-set on a record's value.
pub fn compare_and_set(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    write(st, &t, |txn| txn.compare_and_set("label", "state", None, Some(b"open"))).unwrap();
    let lost = write(st, &t, |txn| txn.compare_and_set("label", "state", None, Some(b"other")));
    assert!(matches!(lost, Err(Error::CasMismatch { actual: Some(ref v), .. }) if v == b"open"), "{lost:?}");
    let wrong = write(st, &t, |txn| txn.compare_and_set("label", "state", Some(b"done"), Some(b"open")));
    assert!(matches!(wrong, Err(Error::CasMismatch { .. })));
    write(st, &t, |txn| txn.compare_and_set("label", "state", Some(b"open"), Some(b"done"))).unwrap();
    assert_eq!(st.get(&t, "label", "state").unwrap().unwrap().value, b"done");
    write(st, &t, |txn| txn.compare_and_set("label", "state", Some(b"done"), None)).unwrap();
    assert_eq!(st.get(&t, "label", "state").unwrap(), None);
    let gone = write(st, &t, |txn| txn.compare_and_set("label", "state", Some(b"done"), None));
    assert!(matches!(gone, Err(Error::CasMismatch { actual: None, .. })));
}

/// Scans by prefix, in key order, resuming after a key; inside a transaction they see its own writes.
pub fn scans(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    write(st, &t, |txn| {
        for k in ["a/1", "a/2", "a/3", "b/1", "a"] {
            txn.put("tbl", k, k.as_bytes(), Expect::Any)?;
        }
        txn.put("other", "a/9", b"x", Expect::Any)
    })
    .unwrap();
    let keys = |rs: &[crate::Record]| rs.iter().map(|r| r.key.clone()).collect::<Vec<_>>();
    let p = st.scan(&t, "tbl", "a/", None, 10).unwrap();
    assert_eq!(keys(&p.records), ["a/1", "a/2", "a/3"]);
    assert_eq!(p.as_of, 1);
    assert_eq!(keys(&st.scan(&t, "tbl", "a/", Some("a/1"), 1).unwrap().records), ["a/2"]);
    assert_eq!(keys(&st.scan(&t, "tbl", "", None, 10).unwrap().records), ["a", "a/1", "a/2", "a/3", "b/1"]);
    assert_eq!(keys(&st.scan(&t, "tbl", "a/", Some("a"), 10).unwrap().records), ["a/1", "a/2", "a/3"]);
    assert!(st.scan(&t, "tbl", "a/", Some("b"), 10).unwrap().records.is_empty());
    write(st, &t, |txn| {
        txn.delete("tbl", "a/1", Expect::Any)?;
        txn.put("tbl", "a/0", b"new", Expect::Absent)?;
        assert_eq!(keys(&txn.scan("tbl", "a/", None, 10)?), ["a/0", "a/2", "a/3"]);
        assert_eq!(keys(&txn.scan("tbl", "a/", None, 2)?), ["a/0", "a/2"]);
        assert_eq!(keys(&txn.scan("tbl", "a/", Some("a/0"), 1)?), ["a/2"]);
        Ok(())
    })
    .unwrap();
}

/// A repeat of a committed write with the same idempotency key returns the first result and runs nothing.
pub fn idempotent_writes(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    let first = st
        .write_with(&t, &WriteOptions::idempotent("post-1"), |txn| {
            txn.append("chan", &[NewEvent::new("posted", "hello")], ExpectSeq::Any)?;
            Ok(b"item-1".to_vec())
        })
        .unwrap();
    assert_eq!((first.revision, first.result.as_slice(), first.replayed), (1, &b"item-1"[..], false));
    let repeat = st
        .write_with(&t, &WriteOptions::idempotent("post-1"), |txn| {
            txn.append("chan", &[NewEvent::new("posted", "hello again")], ExpectSeq::Any)?;
            Ok(b"item-2".to_vec())
        })
        .unwrap();
    assert_eq!((repeat.revision, repeat.result.as_slice(), repeat.replayed), (1, &b"item-1"[..], true));
    assert_eq!(st.head(&t).unwrap(), 1, "a repeat takes no revision");
    assert_eq!(st.read_stream(&t, "chan", 1, 10).unwrap().last_seq, 1);

    let failed = st.write_with(&t, &WriteOptions::idempotent("post-2"), |_| Err(Error::caller("refused")));
    assert!(failed.is_err());
    let retried = st.write_with(&t, &WriteOptions::idempotent("post-2"), |_| Ok(b"ok".to_vec())).unwrap();
    assert!(!retried.replayed, "a failed write records no key");
    assert_eq!(retried.revision, 2);

    let elsewhere = st.write_with(&tenant("u"), &WriteOptions::idempotent("post-1"), |_| Ok(b"theirs".to_vec())).unwrap();
    assert!(!elsewhere.replayed, "keys are per tenant");

    let runs = Arc::new(AtomicUsize::new(0));
    let racers: Vec<_> = (0..8)
        .map(|_| {
            let store = s.store.clone();
            let runs = runs.clone();
            std::thread::spawn(move || {
                store
                    .write_with(&tenant("t"), &WriteOptions::idempotent("race"), |_| {
                        runs.fetch_add(1, Ordering::SeqCst);
                        Ok(b"won".to_vec())
                    })
                    .unwrap()
            })
        })
        .collect();
    let results: Vec<Committed> = racers.into_iter().map(|r| r.join().unwrap()).collect();
    assert_eq!(runs.load(Ordering::SeqCst), 1, "one racer runs the body");
    assert!(results.iter().all(|r| r.revision == results[0].revision && r.result == b"won"));
    assert_eq!(results.iter().filter(|r| !r.replayed).count(), 1);
}

/// The holder dies (never renews): after expiry the reaper writes an ordinary event, a new holder gets a larger
/// token, and the dead holder's token is refused.
pub fn lease_holder_dies(make: &Make) {
    let (s, clock) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    let mut a = None;
    write(st, &t, |txn| {
        a = Some(txn.acquire_lease("task-1", "worker-a", Some(Duration::from_secs(5)))?);
        Ok(())
    })
    .unwrap();
    let a = a.unwrap();
    assert_eq!(a.token, 1, "the token is the revision of the acquisition");
    assert_eq!(st.lease(&t, "task-1").unwrap().unwrap(), a);
    assert!(lease::reap_expired(st, &t).unwrap().is_empty());
    assert_eq!(st.head(&t).unwrap(), 1, "a reap with nothing to do takes no revision");

    let watcher = {
        let store = s.store.clone();
        let t = t.clone();
        std::thread::spawn(move || {
            let opts = WaitOptions { limit: 10, timeout: Duration::from_secs(60), poll: Duration::from_secs(60) };
            let expired = |e: &Event| e.kind == lease::EXPIRED;
            wait_from(store.as_ref(), &t, 2, &opts, Some(&expired)).unwrap()
        })
    };
    clock.advance(Duration::from_secs(5));
    let reaped = lease::reap_expired(st, &t).unwrap();
    assert_eq!(reaped, std::slice::from_ref(&a));
    assert_eq!(st.lease(&t, "task-1").unwrap(), None);
    let seen = watcher.join().unwrap();
    assert_eq!(seen.events.len(), 1);
    assert_eq!(seen.events[0].stream, lease_stream("task-1"));
    let gone: lease::Lease = serde_json::from_slice(&seen.events[0].data).unwrap();
    assert_eq!(gone, a);
    assert_eq!(lease::reap_all(st).unwrap(), []);

    let mut b = None;
    write(st, &t, |txn| {
        b = Some(txn.acquire_lease("task-1", "worker-b", None)?);
        Ok(())
    })
    .unwrap();
    let b = b.unwrap();
    assert!(b.token > a.token);
    let late = write(st, &t, |txn| {
        txn.fence("task-1", a.token)?;
        txn.put("task", "1", b"done by a", Expect::Any)
    });
    assert!(matches!(late, Err(Error::StaleToken { presented, current: Some(c), .. }) if presented == a.token && c == b.token), "{late:?}");
    assert_eq!(st.get(&t, "task", "1").unwrap(), None);
    let renew = write(st, &t, |txn| txn.renew_lease("task-1", a.token, None).map(|_| ()));
    assert!(matches!(renew, Err(Error::StaleToken { .. })));
    let kinds: Vec<String> = st.read_stream(&t, &lease_stream("task-1"), 1, 10).unwrap().events.into_iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [lease::ACQUIRED, lease::EXPIRED, lease::ACQUIRED]);
}

/// The holder stalls past its expiry, then writes: refused, whether or not the lease was reaped or taken.
pub fn lease_holder_stalls_past_expiry_then_writes(make: &Make) {
    let (s, clock) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    let acquire = |holder: &str| {
        let mut l = None;
        write(st, &t, |txn| {
            l = Some(txn.acquire_lease("claim", holder, Some(Duration::from_secs(10)))?);
            Ok(())
        })
        .map(|_| l.unwrap())
    };
    let fenced_put = |token: Revision, v: &[u8]| write(st, &t, |txn| txn.fence("claim", token).and_then(|_| txn.put("work", "w", v, Expect::Any)));
    let a = acquire("a").unwrap();
    clock.advance(Duration::from_secs(9));
    let renewed = {
        let mut l = None;
        write(st, &t, |txn| {
            l = Some(txn.renew_lease("claim", a.token, None)?);
            Ok(())
        })
        .unwrap();
        l.unwrap()
    };
    assert_eq!(renewed.token, a.token, "a renewal keeps the token");
    assert_eq!(renewed.expires_at_ms, START_MS + 9_000 + 10_000);
    clock.advance(Duration::from_secs(9));
    fenced_put(a.token, b"a, in time").unwrap();

    clock.advance(Duration::from_secs(1)); // now exactly at expiry: expired
    let head = st.head(&t).unwrap();
    let stalled = fenced_put(a.token, b"a, late");
    assert!(matches!(stalled, Err(Error::StaleToken { current: None, .. })), "{stalled:?}");
    assert_eq!(st.get(&t, "work", "w").unwrap().unwrap().value, b"a, in time");
    assert_eq!(st.head(&t).unwrap(), head);
    assert!(matches!(write(st, &t, |txn| txn.renew_lease("claim", a.token, None).map(|_| ())), Err(Error::StaleToken { .. })), "an expired lease cannot be renewed");
    assert!(matches!(write(st, &t, |txn| txn.release_lease("claim", a.token)), Err(Error::StaleToken { .. })));

    let b = acquire("b").unwrap();
    assert!(b.token > a.token);
    fenced_put(b.token, b"b").unwrap();
    let later = fenced_put(a.token, b"a, much later");
    assert!(matches!(later, Err(Error::StaleToken { current: Some(c), .. }) if c == b.token));
    let kinds: Vec<String> = st.read_stream(&t, &lease_stream("claim"), 1, 10).unwrap().events.into_iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [lease::ACQUIRED, lease::EXPIRED, lease::ACQUIRED], "the acquire that found it expired wrote the expiry");
}

/// A held lease cannot be acquired again, by anyone; a retried acquire uses an idempotency key; release frees it.
pub fn duplicate_acquire(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    let acquire = |holder: &str, key: Option<&str>| {
        let opts = WriteOptions { idempotency_key: key.map(str::to_string) };
        st.write_with(&t, &opts, |txn| Ok(txn.acquire_lease("l", holder, None)?.token.to_be_bytes().to_vec()))
            .map(|c| (u64::from_be_bytes(c.result[..8].try_into().unwrap()), c.replayed))
    };
    let (token, replayed) = acquire("a", Some("acquire-a-1")).unwrap();
    assert!(!replayed);
    assert_eq!(acquire("a", Some("acquire-a-1")).unwrap(), (token, true), "a retried acquire gets the same token");
    let b = acquire("b", None);
    assert!(matches!(b, Err(Error::LeaseHeld { ref holder, token: tk, .. }) if holder == "a" && tk == token), "{b:?}");
    let a_again = acquire("a", None);
    assert!(matches!(a_again, Err(Error::LeaseHeld { .. })), "even its holder: a second acquire is a bug or a retry");

    assert!(matches!(write(st, &t, |txn| txn.release_lease("l", token + 100)), Err(Error::StaleToken { .. })));
    write(st, &t, |txn| txn.release_lease("l", token)).unwrap();
    assert_eq!(st.lease(&t, "l").unwrap(), None);
    assert!(matches!(write(st, &t, |txn| txn.fence("l", token).map(|_| ())), Err(Error::StaleToken { current: None, .. })));
    let (b_token, _) = acquire("b", None).unwrap();
    assert!(b_token > token);
    let kinds: Vec<String> = st.read_stream(&t, &lease_stream("l"), 1, 10).unwrap().events.into_iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [lease::ACQUIRED, lease::RELEASED, lease::ACQUIRED]);
}

/// Durations are the server's choice within bounds, and expiry is decided by the store's clock alone: real time
/// passing changes nothing, the store's clock passing the expiry changes everything.
pub fn only_the_store_clock_decides(make: &Make) {
    let (s, clock) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    assert_eq!(st.now_ms(), START_MS);
    let grant = |name: &str, ttl: Option<Duration>| {
        let mut l = None;
        write(st, &t, |txn| {
            l = Some(txn.acquire_lease(name, "h", ttl)?);
            Ok(())
        })
        .unwrap();
        l.unwrap()
    };
    let short = grant("short", Some(Duration::from_millis(1)));
    assert_eq!(short.ttl_ms, 1_000, "clamped up to the minimum");
    let long = grant("long", Some(Duration::from_secs(86_400)));
    assert_eq!(long.ttl_ms, 60_000, "clamped down to the maximum");
    let default = grant("default", None);
    assert_eq!((default.ttl_ms, default.acquired_at_ms, default.expires_at_ms), (10_000, START_MS, START_MS + 10_000));

    std::thread::sleep(Duration::from_millis(30));
    write(st, &t, |txn| txn.fence("short", short.token).map(|_| ())).unwrap();
    clock.advance(Duration::from_millis(999));
    write(st, &t, |txn| txn.fence("short", short.token).map(|_| ())).unwrap();
    clock.advance(Duration::from_millis(1));
    assert!(matches!(write(st, &t, |txn| txn.fence("short", short.token).map(|_| ())), Err(Error::StaleToken { .. })));
    write(st, &t, |txn| txn.fence("default", default.token).map(|_| ())).unwrap();
    assert_eq!(lease::reap_expired(st, &t).unwrap().iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["short"]);
    // The clock going back (a corrected wall clock) does not revive a reaped lease.
    clock.set(START_MS);
    assert_eq!(st.lease(&t, "short").unwrap(), None);
}

/// A commit between a waiter's check and its wait wakes it: with polling off (poll longer than the timeout), every
/// wait still returns its event.
pub fn wait_from_loses_nothing_between_check_and_wait(make: &Make) {
    let (s, _) = open(make);
    let t = tenant("t");
    // A lost wake would sleep the whole timeout and then find the event on its last read, so the test bounds the
    // time instead: 20 s, against a wake that takes microseconds.
    let opts = WaitOptions { limit: 10, timeout: Duration::from_secs(40), poll: Duration::from_secs(3600) };
    for i in 0..40 {
        let cursor = s.store.head(&t).unwrap() + 1;
        let waiter = {
            let store = s.store.clone();
            let t = t.clone();
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let page = wait_from(store.as_ref(), &t, cursor, &opts, None).unwrap();
                (page, started.elapsed())
            })
        };
        if i % 2 == 0 {
            std::thread::yield_now();
        }
        let rev = emit(s.store.as_ref(), &t, "s", &i.to_string());
        let (page, took) = waiter.join().unwrap();
        assert!(took < Duration::from_secs(20), "wait {i} missed its wake: it took {took:?}");
        assert_eq!(datas(&page.events), [i.to_string()], "wait {i} lost its event");
        assert_eq!(page.events[0].revision, rev);
        assert_eq!(page.next, rev + 1);
    }
}

/// A wait skips what its filter rejects (and moves its cursor past it), honours its limit, and times out with an
/// empty page; another tenant's commits do not satisfy it.
pub fn wait_from_filters_and_times_out(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    for i in 1..=5 {
        emit(st, &t, "s", &format!("noise{i}"));
    }
    let quick = WaitOptions { limit: 2, timeout: Duration::from_millis(50), poll: Duration::from_millis(10) };
    let p = wait_from(st, &t, 1, &quick, None).unwrap();
    assert_eq!(datas(&p.events), ["noise1", "noise2"]);
    assert_eq!(p.next, 3);
    let signal = |e: &Event| e.data.starts_with(b"signal");
    let p = wait_from(st, &t, 1, &quick, Some(&signal)).unwrap();
    assert!(p.events.is_empty());
    assert_eq!((p.next, p.as_of), (6, 5), "the cursor moves past what the filter skipped");

    emit(st, &tenant("other"), "s", "signal elsewhere");
    let p = wait_from(st, &t, 6, &quick, Some(&signal)).unwrap();
    assert!(p.events.is_empty(), "another tenant's events never reach this wait");

    let waiter = {
        let store = s.store.clone();
        let t = t.clone();
        std::thread::spawn(move || {
            let opts = WaitOptions { limit: 10, timeout: Duration::from_secs(60), poll: Duration::from_secs(3600) };
            let signal = |e: &Event| e.data.starts_with(b"signal");
            wait_from(store.as_ref(), &t, 6, &opts, Some(&signal)).unwrap()
        })
    };
    emit(st, &t, "s", "noise6");
    emit(st, &t, "s", "signal!");
    let p = waiter.join().unwrap();
    assert_eq!(datas(&p.events), ["signal!"]);
    assert_eq!(p.next, 8);
}

/// A read from below the oldest kept revision fails with the oldest available.
pub fn compacted_cursor(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    for i in 1..=5 {
        emit(st, &t, "s", &i.to_string());
    }
    write(st, &t, |txn| txn.put("r", "k", b"kept", Expect::Any)).unwrap();
    assert_eq!(st.oldest(&t).unwrap(), 1);
    assert_eq!(st.compact(&t, 3).unwrap(), 3);
    assert_eq!(st.oldest(&t).unwrap(), 3);
    for from in [0, 1, 2] {
        let r = st.read(&t, from, 10);
        assert!(matches!(r, Err(Error::Compacted { oldest: 3, .. })), "from {from}: {r:?}");
    }
    assert_eq!(datas(&st.read(&t, 3, 10).unwrap().events), ["3", "4", "5"]);
    let r = st.read_stream(&t, "s", 1, 10);
    assert!(matches!(r, Err(Error::Compacted { oldest: 3, oldest_seq: Some(3) })), "{r:?}");
    assert_eq!(datas(&st.read_stream(&t, "s", 3, 10).unwrap().events), ["3", "4", "5"]);
    let w = wait_from(st, &t, 1, &WaitOptions::default(), None);
    assert!(matches!(w, Err(Error::Compacted { oldest: 3, .. })));
    assert_eq!(st.compact(&t, 2).unwrap(), 3, "compaction never goes back");
    assert!(matches!(st.compact(&t, 100), Err(Error::Invalid(_))));
    assert_eq!(st.get(&t, "r", "k").unwrap().unwrap().value, b"kept");
    assert_eq!(emit(st, &t, "s", "7"), 7);
    assert_eq!(st.read_stream(&t, "s", 3, 10).unwrap().events.last().unwrap().seq, 6);
    assert_eq!(st.compact(&t, 8).unwrap(), 8, "up to head + 1: everything");
    let p = st.read(&t, 8, 10).unwrap();
    assert_eq!((p.events.len(), p.as_of, p.next), (0, 7, 8));
    assert!(st.read(&tenant("fresh"), 1, 10).unwrap().events.is_empty());
}

/// Clearing a stream removes its committed events, whatever their revision, and nothing else: other streams, records
/// and revisions stay, its own transaction's appends stay, and its sequence goes on from where it was.
pub fn clear_stream_keeps_its_sequence(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    for i in 1..=3 {
        emit(st, &t, "gone", &format!("g{i}"));
        emit(st, &t, "kept", &format!("k{i}"));
    }
    let head = st.head(&t).unwrap();
    let mut removed = 0;
    let c = write(st, &t, |txn| {
        removed = txn.clear_stream("gone")?;
        assert_eq!(txn.clear_stream("gone")?, 0, "twice in a transaction: nothing more");
        assert_eq!(txn.last_seq_raw("gone")?, 3, "the sequence is kept");
        txn.append("gone", &[NewEvent::new("e", "end")], ExpectSeq::Seq(3)).map(|_| ())
    })
    .unwrap();
    assert_eq!(removed, 3);
    assert_eq!(c.revision, head + 1);
    let p = st.read_stream(&t, "gone", 1, 10).unwrap();
    assert_eq!((datas(&p.events), p.last_seq), (vec!["end".to_string()], 4));
    assert_eq!(p.events[0].seq, 4);
    assert_eq!(datas(&st.read_stream(&t, "kept", 1, 10).unwrap().events), ["k1", "k2", "k3"]);
    assert_eq!(datas(&st.read(&t, 1, 100).unwrap().events), ["k1", "k2", "k3", "end"]);
    assert_eq!(emit(st, &t, "gone", "after"), head + 2);
    assert_eq!(st.read_stream(&t, "gone", 1, 10).unwrap().events.iter().map(|e| e.seq).collect::<Vec<_>>(), [4, 5]);
    assert!(matches!(write(st, &t, |txn| txn.clear_stream("kernel.x").map(|_| ())), Err(Error::Invalid(_))), "reserved streams are the kernel's");
    let rolled = st.transact(&t, &mut |txn| {
        txn.clear_stream("kept")?;
        Ok(TxnEnd::Rollback(vec![]))
    });
    assert!(rolled.is_ok());
    assert_eq!(st.read_stream(&t, "kept", 1, 10).unwrap().events.len(), 3, "a rolled-back clear removes nothing");
}

/// Tenants share nothing: revisions, records, streams, leases.
pub fn tenants_are_isolated(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let (a, b) = (tenant("org-a"), tenant("org-b"));
    for i in 0..3 {
        emit(st, &a, "chan", &format!("a{i}"));
    }
    assert_eq!(emit(st, &b, "chan", "b0"), 1, "revisions are per tenant");
    assert_eq!((st.head(&a).unwrap(), st.head(&b).unwrap()), (3, 1));
    assert_eq!(datas(&st.read(&b, 1, 10).unwrap().events), ["b0"]);
    assert_eq!(st.read_stream(&b, "chan", 1, 10).unwrap().last_seq, 1);
    write(st, &a, |txn| txn.put("t", "k", b"a", Expect::Absent)).unwrap();
    write(st, &b, |txn| txn.put("t", "k", b"b", Expect::Absent)).unwrap();
    assert_eq!(st.get(&a, "t", "k").unwrap().unwrap().value, b"a");
    assert_eq!(st.get(&b, "t", "k").unwrap().unwrap().value, b"b");
    assert_eq!(st.scan(&b, "t", "", None, 10).unwrap().records.len(), 1);
    write(st, &a, |txn| txn.acquire_lease("l", "x", None).map(|_| ())).unwrap();
    write(st, &b, |txn| txn.acquire_lease("l", "y", None).map(|_| ())).unwrap();
    assert_eq!(st.lease(&b, "l").unwrap().unwrap().holder, "y");
    assert_eq!(st.compact(&a, 2).unwrap(), 2);
    assert_eq!(st.oldest(&b).unwrap(), 1);
    assert_eq!(datas(&st.read(&b, 1, 10).unwrap().events)[0], "b0");
    let mut names: Vec<String> = st.tenants().unwrap().into_iter().map(|t| t.as_str().to_string()).collect();
    names.sort();
    assert_eq!(names, ["org-a", "org-b"]);

    let writers: Vec<_> = [a.clone(), b.clone()]
        .into_iter()
        .map(|t| {
            let store = s.store.clone();
            std::thread::spawn(move || (0..20).map(|_| emit(store.as_ref(), &t, "par", "x")).collect::<Vec<_>>())
        })
        .collect();
    let got: Vec<Vec<u64>> = writers.into_iter().map(|w| w.join().unwrap()).collect();
    assert_eq!(got[0], (6..26).collect::<Vec<_>>());
    assert_eq!(got[1], (4..24).collect::<Vec<_>>());
}

/// Bad names, reserved names and zero limits are refused.
pub fn names_are_checked(make: &Make) {
    let (s, _) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    assert!(Tenant::new("").is_err());
    let invalid = |r: Result<Committed>| matches!(r, Err(Error::Invalid(_)));
    assert!(invalid(write(st, &t, |txn| txn.put("", "k", b"", Expect::Any))));
    assert!(invalid(write(st, &t, |txn| txn.put("t", "", b"", Expect::Any))));
    assert!(invalid(write(st, &t, |txn| txn.put("kernel.lease", "l", b"{}", Expect::Any))));
    assert!(invalid(write(st, &t, |txn| txn.append("kernel.lease/l", &[NewEvent::new("e", "")], ExpectSeq::Any).map(|_| ()))));
    assert!(invalid(write(st, &t, |txn| txn.append("s", &[NewEvent::new("", "")], ExpectSeq::Any).map(|_| ()))));
    assert!(invalid(write(st, &t, |txn| txn.acquire_lease("", "h", None).map(|_| ()))));
    assert!(invalid(st.write_with(&t, &WriteOptions::idempotent(""), |_| Ok(vec![]))));
    assert!(matches!(st.read(&t, 1, 0), Err(Error::Invalid(_))));
    assert!(matches!(st.scan(&t, "t", "", None, 0), Err(Error::Invalid(_))));
    assert_eq!(st.head(&t).unwrap(), 0, "nothing was written");
}

/// `n` bytes no compression shrinks (a store may compress what it indexes): letters from a fixed pseudo-random sequence.
fn incompressible(seed: u64, n: usize) -> String {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (b'!' + (x % 94) as u8) as char
        })
        .collect()
}

/// A tenant, table, key, stream and idempotency key each of the longest length the store accepts
/// ([`crate::MAX_NAME`] bytes), together: every write is stored, and reads, scans and deletes find it.
pub fn longest_names_are_stored(make: &Make) {
    let (s, clock) = open(make);
    let st = s.store.as_ref();
    let n = crate::MAX_NAME;
    let t = Tenant::new(incompressible(1, n)).unwrap();
    let (table, key, stream) = (incompressible(2, n), incompressible(3, n), incompressible(4, n));
    let key2 = format!("{}~", &key[..n - 1]);
    let idem = incompressible(5, n);
    let lease_name = incompressible(6, n - lease_stream("").len());
    let c = st
        .write_with(&t, &WriteOptions::idempotent(&idem), |txn| {
            txn.put(&table, &key, b"v1", Expect::Absent)?;
            txn.put(&table, &key2, b"w", Expect::Absent)?;
            txn.append(&stream, &[NewEvent::new(incompressible(7, n), "e")], ExpectSeq::Seq(0))?;
            txn.acquire_lease(&lease_name, &incompressible(8, n), None)?;
            Ok(vec![])
        })
        .unwrap();
    let again = st.write_with(&t, &WriteOptions::idempotent(&idem), |_| panic!("an idempotent retry runs no body")).unwrap();
    assert_eq!(again.revision, c.revision);
    assert_eq!(st.get(&t, &table, &key).unwrap().unwrap().value, b"v1");
    let keys: Vec<String> = st.scan(&t, &table, &key[..n - 1], None, 10).unwrap().records.into_iter().map(|r| r.key).collect();
    let mut want = vec![key.clone(), key2.clone()];
    want.sort();
    assert_eq!(keys, want);
    assert_eq!(st.read_stream(&t, &stream, 1, 10).unwrap().events.len(), 1);
    clock.advance(Duration::from_secs(1));
    let token = st.lease(&t, &lease_name).unwrap().unwrap().token;
    st.touch_lease(&t, &lease_name, token, None).unwrap();
    write(st, &t, |txn| {
        txn.put(&table, &key, b"v2", Expect::Any)?;
        txn.delete(&table, &key2, Expect::Any).map(|_| ())
    })
    .unwrap();
    assert_eq!(st.get(&t, &table, &key).unwrap().unwrap().value, b"v2");
    assert_eq!(st.get(&t, &table, &key2).unwrap(), None);
    // The same table and key under another tenant are another record.
    let other = Tenant::new(incompressible(9, n)).unwrap();
    assert_eq!(st.get(&other, &table, &key).unwrap(), None);
    write(st, &other, |txn| txn.put(&table, &key, b"o", Expect::Absent).map(|_| ())).unwrap();
    assert_eq!(st.get(&t, &table, &key).unwrap().unwrap().value, b"v2");
}

/// An amend rewrites a record without taking a revision: the head stays, nothing is appended, a new record gets the
/// head as its revision and an existing one keeps its own; amends of one record from many threads lose nothing; the
/// kernel's own tables are refused.
pub fn amend_takes_no_revision(make: &Make) {
    let (s, _) = open(make);
    let st: Arc<dyn Store> = s.store.clone();
    let t = tenant("t");
    let add = |st: &dyn Store, n: u64| {
        st.amend(&t, "count", "c", &mut |old| {
            let was = old.map(|v| u64::from_be_bytes(v.try_into().expect("8 bytes"))).unwrap_or(0);
            Ok(Some((was + n).to_be_bytes().to_vec()))
        })
        .unwrap()
    };
    assert!(add(st.as_ref(), 1), "on a tenant that has never written");
    assert_eq!((st.head(&t).unwrap(), st.get(&t, "count", "c").unwrap().unwrap().revision), (0, 0));
    assert!(st.tenants().unwrap().is_empty(), "an amend alone does not make a tenant that has written");
    let r = emit(st.as_ref(), &t, "s", "x");
    write(st.as_ref(), &t, |txn| txn.put("t", "k", b"v", Expect::Any)).unwrap();
    let head = st.head(&t).unwrap();
    assert!(add(st.as_ref(), 1));
    assert_eq!(st.get(&t, "count", "c").unwrap().unwrap().revision, 0, "an existing record keeps its revision");
    assert!(st.amend(&t, "t", "k", &mut |old| Ok(old.map(|v| [v, b"w"].concat()))).unwrap());
    assert_eq!(st.get(&t, "t", "k").unwrap().unwrap(), Record { table: "t".into(), key: "k".into(), value: b"vw".to_vec(), revision: head });
    assert!(st.amend(&t, "t", "new", &mut |_| Ok(Some(b"n".to_vec()))).unwrap());
    assert_eq!(st.get(&t, "t", "new").unwrap().unwrap().revision, head, "a new record gets the head");
    assert!(!st.amend(&t, "t", "none", &mut |_| Ok(None)).unwrap(), "None leaves it");
    assert_eq!(st.get(&t, "t", "none").unwrap(), None);
    assert_eq!(st.head(&t).unwrap(), head, "no revision taken");
    assert_eq!(st.read(&t, r + 1, 10).unwrap().events.len(), 0, "nothing appended past the writes");
    let failed = st.amend(&t, "t", "k", &mut |_| Err(Error::caller("no")));
    assert!(matches!(failed, Err(Error::Caller(_))));
    assert!(matches!(st.amend(&t, "kernel.lease", "l", &mut |_| Ok(Some(vec![]))), Err(Error::Invalid(_))));
    assert!(matches!(st.amend(&t, "t", "", &mut |_| Ok(Some(vec![]))), Err(Error::Invalid(_))));
    // Many threads, interleaved with writers: every increment is kept.
    let threads: Vec<_> = (0..4)
        .map(|i| {
            let st = st.clone();
            let t = t.clone();
            std::thread::spawn(move || {
                for _ in 0..25 {
                    st.amend(&t, "count", "c", &mut |old| {
                        let was = old.map(|v| u64::from_be_bytes(v.try_into().expect("8 bytes"))).unwrap_or(0);
                        Ok(Some((was + 1).to_be_bytes().to_vec()))
                    })
                    .unwrap();
                    if i == 0 {
                        emit(st.as_ref(), &t, "s", "y");
                    }
                }
            })
        })
        .collect();
    for h in threads {
        h.join().unwrap();
    }
    let v = st.get(&t, "count", "c").unwrap().unwrap().value;
    assert_eq!(u64::from_be_bytes(v.try_into().unwrap()), 102);
    assert_eq!(st.head(&t).unwrap(), head + 25, "only the writers took revisions");
}

/// A touch extends a lease like a renewal, but takes no revision, appends nothing and leaves the record's revision; a
/// stale or expired token is refused, as for a renewal.
pub fn touch_lease_takes_no_revision(make: &Make) {
    let (s, clock) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    let mut a = None;
    write(st, &t, |txn| {
        a = Some(txn.acquire_lease("l", "a", Some(Duration::from_secs(10)))?);
        Ok(())
    })
    .unwrap();
    let a = a.unwrap();
    let head = st.head(&t).unwrap();
    let record_rev = st.get(&t, "kernel.lease", "l").unwrap().unwrap().revision;
    clock.advance(Duration::from_secs(9));
    let touched = st.touch_lease(&t, "l", a.token, Some(Duration::from_secs(20))).unwrap();
    assert_eq!((touched.token, touched.ttl_ms, touched.expires_at_ms), (a.token, 20_000, START_MS + 9_000 + 20_000));
    assert_eq!(st.lease(&t, "l").unwrap().unwrap(), touched);
    assert_eq!(st.head(&t).unwrap(), head, "a touch takes no revision");
    assert_eq!(st.get(&t, "kernel.lease", "l").unwrap().unwrap().revision, record_rev, "the record keeps its revision");
    assert_eq!(st.read(&t, head + 1, 10).unwrap().events, vec![], "and appends nothing");
    assert_eq!(st.touch_lease(&t, "l", a.token, Some(Duration::from_secs(3600))).unwrap().ttl_ms, 60_000, "clamped like a renewal");
    assert!(matches!(st.touch_lease(&t, "l", a.token + 1, None), Err(Error::StaleToken { current: Some(c), .. }) if c == a.token));
    assert!(matches!(st.touch_lease(&t, "none", a.token, None), Err(Error::StaleToken { current: None, .. })));
    clock.advance(Duration::from_secs(60));
    assert!(matches!(st.touch_lease(&t, "l", a.token, None), Err(Error::StaleToken { current: None, .. })), "an expired lease cannot be touched");
    write(st, &t, |txn| txn.fence("l", a.token).map(|_| ())).unwrap_err();
}

/// A component can read a lease and expire it inside its own transaction: only once it is due, with the same event
/// the reaper writes.
pub fn expire_lease_in_a_transaction(make: &Make) {
    let (s, clock) = open(make);
    let st = s.store.as_ref();
    let t = tenant("t");
    let mut a = None;
    write(st, &t, |txn| {
        a = Some(txn.acquire_lease("l", "a", Some(Duration::from_secs(10)))?);
        Ok(())
    })
    .unwrap();
    let a = a.unwrap();
    let mut seen = None;
    write(st, &t, |txn| {
        seen = Some((txn.lease("l")?, txn.expire_lease("l")?));
        Ok(())
    })
    .unwrap();
    assert_eq!(seen.unwrap(), (Some(a.clone()), None), "not due: nothing changes");
    clock.advance(Duration::from_secs(10));
    let mut gone = None;
    write(st, &t, |txn| {
        gone = Some(txn.expire_lease("l")?);
        Ok(())
    })
    .unwrap();
    assert_eq!(gone.unwrap(), Some(a));
    assert_eq!(st.lease(&t, "l").unwrap(), None);
    let kinds: Vec<String> = st.read_stream(&t, &lease_stream("l"), 1, 10).unwrap().events.into_iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [lease::ACQUIRED, lease::EXPIRED]);
    assert!(lease::reap_expired(st, &t).unwrap().is_empty());
}

/// Several writers in parallel on one tenant (with failed and rolled-back writes among them) and cursor readers
/// following the log meanwhile: the revisions committed are exactly 1..=n, every reader sees each of them once, in
/// order, with all of its events (a reader never sees revision r + 1 before r), and each stream's sequences are
/// gapless. Not in [`store_suite!`](crate::store_suite) (it keeps the suite's list as it was): each backend's tests
/// call it.
pub fn parallel_writers_and_cursor_readers(make: &Make) {
    use std::sync::atomic::AtomicBool;
    let (s, _) = open(make);
    let t = tenant("t");
    const WRITERS: usize = 6;
    const WRITES: usize = 30;
    const READERS: usize = 3;
    let done = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..READERS)
        .map(|_| {
            let (store, t, done) = (s.store.clone(), t.clone(), done.clone());
            std::thread::spawn(move || {
                let mut seen: Vec<(Revision, usize)> = vec![];
                let mut cursor = 1;
                let opts = WaitOptions { limit: 5, timeout: Duration::from_millis(100), poll: Duration::from_millis(20) };
                loop {
                    let finished = done.load(Ordering::SeqCst);
                    let page = wait_from(store.as_ref(), &t, cursor, &opts, None).unwrap();
                    for e in &page.events {
                        match seen.last_mut() {
                            Some((r, n)) if *r == e.revision => *n += 1,
                            _ => seen.push((e.revision, 1)),
                        }
                    }
                    cursor = page.next;
                    if finished && page.events.is_empty() && page.next > page.as_of {
                        return seen;
                    }
                }
            })
        })
        .collect();
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| {
            let (store, t) = (s.store.clone(), t.clone());
            std::thread::spawn(move || {
                let mut committed: Vec<(Revision, usize)> = vec![];
                for i in 0..WRITES {
                    let events = 1 + (i % 3);
                    let batch: Vec<NewEvent> = (0..events).map(|k| NewEvent::new("e", format!("{w}:{i}:{k}"))).collect();
                    let shared = if i % 2 == 0 { "shared" } else { "other" };
                    let r = store.transact(&t, &mut |txn| {
                        txn.append(shared, &batch[..1], ExpectSeq::Any)?;
                        txn.append(&format!("w{w}"), &batch[1..], ExpectSeq::Any)?;
                        match i % 5 {
                            1 => Err(Error::caller("fails")),
                            2 => Ok(TxnEnd::Rollback(vec![])),
                            _ => Ok(TxnEnd::Commit(vec![])),
                        }
                    });
                    if let Ok(Transacted { revision: Some(r), .. }) = r {
                        committed.push((r, events));
                    }
                }
                committed
            })
        })
        .collect();
    let mut all: Vec<(Revision, usize)> = writers.into_iter().flat_map(|h| h.join().unwrap()).collect();
    done.store(true, Ordering::SeqCst);
    all.sort();
    let n = all.len() as Revision;
    assert_eq!(n as usize, WRITERS * WRITES * 3 / 5, "every write that should commit did");
    assert_eq!(all.iter().map(|(r, _)| *r).collect::<Vec<_>>(), (1..=n).collect::<Vec<_>>(), "gapless revisions");
    assert_eq!(s.store.head(&t).unwrap(), n);
    for r in readers {
        assert_eq!(r.join().unwrap(), all, "a cursor reader saw every revision once, in order, whole");
    }
    for stream in ["shared", "other", "w0", "w5"] {
        let p = s.store.read_stream(&t, stream, 1, 10_000).unwrap();
        let seqs: Vec<u64> = p.events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=p.last_seq).collect::<Vec<_>>(), "stream {stream}: gapless sequences");
        let revs: Vec<Revision> = p.events.iter().map(|e| e.revision).collect();
        assert!(revs.windows(2).all(|w| w[0] <= w[1]), "stream {stream}: sequences in revision order");
    }
}
