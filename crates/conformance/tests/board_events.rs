//! The board: the event log, revisions, cursors, `Events`, `Wait` and retention (spec/board.md §8, §2.10, §2.11).
//! Every test skips while `mascc board serve` is not built (src/board.rs).

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;
use std::collections::BTreeSet;
use std::time::Duration;

fn posted_ids(events: &[pb::Event]) -> Vec<String> {
    events.iter().filter(|e| e.r#type == ev::ITEM_POSTED).map(|e| e.subject.clone()).collect()
}

fn wait_req(cursor: Option<&str>, filter: pb::EventFilter, timeout_ms: i64, limit: Option<i32>) -> pb::WaitRequest {
    pb::WaitRequest { cursor: cursor.map(Into::into), filter: Some(filter), timeout_ms: Some(timeout_ms), limit }
}

/// board.md §8.1, §2.10: every write takes the next revision; its events carry it, in order; every response's
/// header has the tenant's revision after the call and a cursor.
#[test]
fn every_write_takes_the_next_revision() {
    let b = board_or_skip!();
    let me = b.person();
    let start = me.now();
    let mut revs = vec![];
    for i in 0..5 {
        let r = me.post("dev", note(&format!("{i}"))).expect("post");
        let h = header(&r.header);
        assert!(!h.cursor.is_empty());
        assert_eq!(r.item.as_ref().expect("item").revision, h.revision);
        revs.push(h.revision);
    }
    assert!(revs.windows(2).all(|w| w[1] > w[0]), "increasing: {revs:?}");
    assert!(revs[0] > start.revision);
    let events = me.events_after(&start.cursor);
    let er: Vec<i64> = events.iter().map(|e| e.revision).collect();
    assert!(er.windows(2).all(|w| w[1] >= w[0]), "events in revision order: {er:?}");
    let distinct: BTreeSet<i64> = er.iter().copied().collect();
    assert_eq!(distinct.into_iter().collect::<Vec<_>>(), revs, "one revision per write, the events of a write share it");
    assert_eq!(me.now().revision, *revs.last().expect("revs"), "a read's header: the revision now");
}

/// board.md §8.2: each event has the CloudEvents shape: a unique id, `source` `mascc://<organisation>/<project>/<board>`,
/// a versioned type, the subject, a time, its revision and cursor, and the channel and thread when it has them.
#[test]
fn events_have_the_cloudevents_shape() {
    let b = board_or_skip!();
    let me = b.person();
    let start = me.now().cursor;
    let root = me.say("dev", "root");
    let reply = me.answer(&root.id, "reply");
    let events = me.events_after(&start);
    let ids: BTreeSet<&str> = events.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids.len(), events.len(), "unique ids");
    for e in &events {
        assert_eq!(e.source, format!("mascc://{}/{}/main", me.open.organisation, PROJECT), "{e:?}");
        assert!(e.r#type.starts_with("mascc.board.") && e.r#type.ends_with(".v1"), "{e:?}");
        assert!(e.time > 0 && !e.cursor.is_empty() && e.revision > 0, "{e:?}");
        assert_eq!(e.channel.as_deref(), Some("dev"), "{e:?}");
    }
    let p = events.iter().find(|e| e.r#type == ev::ITEM_POSTED && e.subject == reply.id).expect("the reply's event");
    assert_eq!(p.thread.as_deref(), Some(root.id.as_str()));
    assert_eq!(event_item(p).map(|i| i.id.as_str()), Some(reply.id.as_str()), "the body is the item");
}

/// board.md §8.3: a cursor is between two events: reading from an event's cursor gives the events after it, never it
/// again, never missing the next.
#[test]
fn a_cursor_is_between_events() {
    let b = board_or_skip!();
    let me = b.person();
    let start = me.now().cursor;
    for i in 0..6 {
        me.say(&format!("c{}", i % 2), &format!("{i}"));
    }
    let all = me.events_after(&start);
    for k in 0..all.len() {
        let rest = me.events_after(&all[k].cursor);
        let want: Vec<&str> = all[k + 1..].iter().map(|e| e.id.as_str()).collect();
        let got: Vec<&str> = rest.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(got, want, "after event {k}");
    }
}

/// board.md §2.11, §8.3: an item's id is accepted wherever a cursor is: the position just after the event that
/// created the item.
#[test]
fn an_item_id_is_a_cursor() {
    let b = board_or_skip!();
    let me = b.person();
    let a = me.say("dev", "a");
    let bb = me.say("dev", "b");
    let after_a = me.events_after(&a.id);
    assert_eq!(posted_ids(&after_a), vec![bb.id.clone()], "{:?}", types_of(&after_a));
    // The first post's channel.created comes before its item.posted, so neither is after the id.
    assert!(after_a.iter().all(|e| e.r#type != ev::CHANNEL_CREATED));
    let s = me.events(pb::EventsRequest { cursor: Some(a.id.clone()), ..Default::default() }).expect("Events from an id");
    drop(s);
}

/// board.md §8.3, §8.6: a client that reads, then waits from the read's cursor, loses nothing between the two: a post
/// made after the read and before the wait is returned at once.
#[test]
fn nothing_is_lost_between_a_read_and_a_wait() {
    let b = board_or_skip!();
    let me = b.person();
    let fx = b.agent("fx");
    me.say("dev", "old");
    let r = fx.read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), ..Default::default() }).expect("read");
    let cursor = header(&r.header).cursor;
    let new = me.say("dev", "between the read and the wait");
    let t0 = std::time::Instant::now();
    let w = fx.wait_for(&cursor, pb::EventFilter { channels: vec!["dev".into()], ..Default::default() }, 20_000);
    assert!(!w.timed_out && t0.elapsed() < Duration::from_secs(10), "returned at once: {:?}", t0.elapsed());
    assert_eq!(posted_ids(&w.events), vec![new.id]);
}

/// board.md §8.3, §8.5: under concurrent writes, a reader that loops `Read` once then `Wait` from each answer's
/// cursor sees every item exactly once.
#[test]
fn a_wait_loop_sees_every_item_exactly_once() {
    let b = board_or_skip!();
    let me = b.person();
    let fx = b.agent("fx");
    let n = 60;
    let read = fx.read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), ..Default::default() });
    let mut cursor = match read {
        Ok(r) => header(&r.header).cursor,
        Err(_) => fx.now().cursor,
    };
    let posted: Vec<String> = std::thread::scope(|s| {
        let writer = s.spawn(|| (0..n).map(|i| me.say("dev", &format!("{i}")).id).collect::<Vec<_>>());
        let mut seen = vec![];
        let filter = pb::EventFilter { channels: vec!["dev".into()], types: vec![ev::ITEM_POSTED.into()], ..Default::default() };
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while seen.len() < n && std::time::Instant::now() < deadline {
            let w = fx.wait(wait_req(Some(&cursor), filter.clone(), 2000, Some(7))).expect("wait");
            seen.extend(posted_ids(&w.events));
            cursor = w.cursor;
        }
        let posted = writer.join().expect("the writer");
        assert_eq!(seen, posted, "every item once, in order");
        posted
    });
    assert_eq!(posted.len(), n);
}

/// board.md §8.5: `Wait` returns as soon as an event matches, with the cursor after the last event it examined; with
/// none, at the timeout (`timed_out`), with a cursor to continue from.
#[test]
fn wait_returns_on_a_match_or_at_the_timeout() {
    let b = board_or_skip!();
    let me = b.person();
    let start = me.now().cursor;
    let t0 = std::time::Instant::now();
    let w = me.wait_for(&start, pb::EventFilter { channels: vec!["quiet".into()], ..Default::default() }, 400);
    assert!(w.timed_out && w.events.is_empty(), "{w:?}");
    assert!(t0.elapsed() >= Duration::from_millis(350), "{:?}", t0.elapsed());
    assert!(!w.cursor.is_empty());
    me.say("noisy", "not for the waiter");
    let x = me.say("quiet", "for the waiter");
    let w = me.wait_for(&w.cursor, pb::EventFilter { channels: vec!["quiet".into()], ..Default::default() }, 5000);
    assert_eq!(posted_ids(&w.events), vec![x.id.clone()], "only the matching events: {:?}", types_of(&w.events));
    let next = me.say("noisy", "later");
    let rest = me.events_after(&w.cursor);
    assert_eq!(posted_ids(&rest), vec![next.id], "the cursor is after the last event examined");
}

/// board.md §8.5: with `limit`, a `Wait` returns at most that many matches and its cursor is after the last one
/// returned: a chain of waits gets each match once.
#[test]
fn wait_limit_loses_nothing() {
    let b = board_or_skip!();
    let me = b.person();
    let start = me.now().cursor;
    let ids: Vec<String> = (0..5).map(|i| me.say("dev", &format!("{i}")).id).collect();
    let filter = types_filter(&[ev::ITEM_POSTED]);
    let mut cursor = start;
    let mut got = vec![];
    for _ in 0..3 {
        let w = me.wait(wait_req(Some(&cursor), filter.clone(), 200, Some(2))).expect("wait");
        assert!(w.events.len() <= 2);
        got.extend(posted_ids(&w.events));
        cursor = w.cursor;
    }
    assert_eq!(got, ids);
}

/// board.md §8.5: a filter matches when every non-empty list matches: channels (exact, or a prefix ending in `/`),
/// threads, types, `to_me`, labels (`key=value`, or `key`), task states and actors.
#[test]
fn wait_filters() {
    let b = board_or_skip!();
    let me = b.person();
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let start = me.now().cursor;
    let dev = me.say("dev", "dev");
    let rev = me.say("dev/reviews", "reviews");
    let root = me.say("ops", "ops root");
    let reply = me.answer(&root.id, "ops reply");
    let to_gx = fx.post("misc", draft_to("note", "for gx", &[gx.actor()])).expect("post").item.expect("item");
    let labeled = me.post("misc", pb::ItemDraft { labels: [("area".to_string(), "ui".to_string())].into(), ..note("ui") }).expect("post").item.expect("item");
    let posts = |f: pb::EventFilter, who: &Board| {
        let f = pb::EventFilter { types: vec![ev::ITEM_POSTED.into()], ..f };
        posted_ids(&who.wait(wait_req(Some(&start), f, 200, Some(100))).expect("wait").events)
    };
    assert_eq!(posts(pb::EventFilter { channels: vec!["dev".into()], ..Default::default() }, &me), vec![dev.id.clone()], "exact");
    assert_eq!(posts(pb::EventFilter { channels: vec!["dev/".into()], ..Default::default() }, &me), vec![rev.id.clone()], "a prefix ending in /");
    assert_eq!(posts(pb::EventFilter { threads: vec![root.id.clone()], ..Default::default() }, &me), vec![root.id.clone(), reply.id.clone()]);
    assert_eq!(posts(pb::EventFilter { to_me: true, ..Default::default() }, &gx), vec![to_gx.id.clone()]);
    assert!(posts(pb::EventFilter { to_me: true, ..Default::default() }, &fx).is_empty(), "the author is not addressed");
    assert_eq!(posts(pb::EventFilter { labels: vec!["area=ui".into()], ..Default::default() }, &me), vec![labeled.id.clone()]);
    assert_eq!(posts(pb::EventFilter { labels: vec!["area".into()], ..Default::default() }, &me), vec![labeled.id.clone()]);
    assert!(posts(pb::EventFilter { labels: vec!["area=db".into()], ..Default::default() }, &me).is_empty());
    assert!(
        posts(pb::EventFilter { channels: vec!["dev".into()], threads: vec![root.id.clone()], ..Default::default() }, &me).is_empty(),
        "every list must match"
    );
    let types = me.wait(wait_req(Some(&start), types_filter(&[ev::CHANNEL_CREATED]), 200, Some(100))).expect("wait").events;
    assert!(types.iter().all(|e| e.r#type == ev::CHANNEL_CREATED) && types.len() == 4, "{:?}", types_of(&types));
}

/// board.md §8.5: `task_states` matches tasks entering those states.
#[test]
fn wait_for_a_task_state() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.new_task("dev", "t", &[]);
    let cursor = me.now().cursor;
    let c = fx.hold(&t.id);
    std::thread::scope(|s| {
        let h = s.spawn(|| me.wait_for(&cursor, pb::EventFilter { task_states: vec![State::Done as i32], ..Default::default() }, 20_000));
        std::thread::sleep(Duration::from_millis(300));
        fx.complete(&t.id, Some(c.token)).expect("complete");
        let w = h.join().expect("waiter");
        assert!(!w.timed_out);
        assert_eq!(w.events.len(), 1, "only the transition into done: {:?}", types_of(&w.events));
        assert_eq!(w.events[0].subject, t.id);
    });
}

/// board.md §8.4: `Events` with no cursor starts at the log's end when the request arrives (`started`,
/// `from_current`): an event written before it is not sent, one written after always is.
#[test]
fn events_without_a_cursor_start_at_the_end() {
    let b = board_or_skip!();
    let me = b.person();
    let fx = b.agent("fx");
    me.say("dev", "before");
    let mut s = fx.events(pb::EventsRequest::default()).expect("Events");
    assert!(s.started.from_current);
    let after = me.say("dev", "after");
    let got = s.take(2, Duration::from_secs(10));
    assert_eq!(posted_ids(&got), vec![after.id], "{:?}", types_of(&got));
}

/// board.md §8.4: `Events` from a cursor replays the events after it, then follows live ones, in revision order,
/// none twice.
#[test]
fn events_replay_then_follow() {
    let b = board_or_skip!();
    let me = b.person();
    let fx = b.agent("fx");
    let start = me.now().cursor;
    let old: Vec<String> = (0..3).map(|i| me.say("dev", &format!("old {i}")).id).collect();
    let mut s =
        fx.events(pb::EventsRequest { cursor: Some(start.clone()), filter: Some(types_filter(&[ev::ITEM_POSTED])), ..Default::default() }).expect("Events");
    assert!(!s.started.from_current);
    let new: Vec<String> = (0..3).map(|i| me.say("dev", &format!("new {i}")).id).collect();
    let got = s.take(6, Duration::from_secs(10));
    let want: Vec<String> = old.into_iter().chain(new).collect();
    assert_eq!(posted_ids(&got), want);
    let revs: Vec<i64> = got.iter().map(|e| e.revision).collect();
    assert!(revs.windows(2).all(|w| w[1] > w[0]));
}

/// board.md §8.4: an idle subscriber gets `progress` with the current cursor after `progress_ms`.
#[test]
fn an_idle_stream_gets_progress() {
    let b = board_or_skip!();
    let me = b.person();
    let fx = b.agent("fx");
    let mut s = fx
        .events(pb::EventsRequest {
            filter: Some(pb::EventFilter { channels: vec!["never".into()], ..Default::default() }),
            progress_ms: Some(300),
            ..Default::default()
        })
        .expect("Events");
    me.say("dev", "does not match");
    let ms = s.until(Duration::from_secs(5), |r| r.iter().any(|m| matches!(m.response, Some(pb::events_response::Response::Progress(_)))));
    let p = ms
        .iter()
        .find_map(|m| match &m.response {
            Some(pb::events_response::Response::Progress(p)) => Some(p.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a progress within 5 s: {ms:?}"));
    assert!(!p.cursor.is_empty());
    assert!(me.events_after(&p.cursor).is_empty(), "the progress cursor is the current one");
}

/// board.md §8.4: a subscriber that reads too slowly gets `gap` with the cursor to resume from (every event up to it
/// was sent, none after it), and the stream ends; resuming from that cursor loses nothing and repeats nothing. A
/// server that keeps up instead sends everything: the invariant is the same.
#[test]
fn a_slow_subscriber_resumes_after_a_gap_without_loss() {
    let b = board_or_skip!();
    let me = b.person();
    let slow = Board::connect_window(&b.socket, 1024);
    let start = me.now().cursor;
    let mut s = slow
        .events(pb::EventsRequest { cursor: Some(start.clone()), filter: Some(types_filter(&[ev::ITEM_POSTED])), buffer: Some(16), ..Default::default() })
        .expect("Events");
    let big = "x".repeat(8 * 1024);
    let n = 400;
    let posted: Vec<String> = (0..n).map(|i| me.say("dev", &format!("{i} {big}")).id).collect();
    let mut got: Vec<String> = vec![];
    let ms = s
        .until(Duration::from_secs(60), |r| stream_events(r).len() >= n || r.iter().any(|m| matches!(m.response, Some(pb::events_response::Response::Gap(_)))));
    got.extend(posted_ids(&stream_events(&ms)));
    let gap = ms.iter().find_map(|m| match &m.response {
        Some(pb::events_response::Response::Gap(g)) => Some(g.clone()),
        _ => None,
    });
    if let Some(g) = gap {
        let after_gap = s.until(Duration::from_secs(2), |_| false);
        assert!(s.ended || stream_events(&after_gap).is_empty(), "the stream ends after a gap");
        assert!(!g.resume_from.is_empty());
        let rest = me.events_after(&g.resume_from);
        got.extend(posted_ids(&rest));
    }
    assert_eq!(got, posted, "every event once, in order (gap or not)");
}

/// board.md §8.1, §8.3: revisions never go backwards nor are reused across a restart, and a cursor taken before the
/// restart still reads from where it was.
#[test]
fn revisions_and_cursors_survive_a_restart() {
    let b = board_or_skip!();
    let before = b.person().say("dev", "before");
    let cursor = b.person().now();
    let b = b.restart(&[]);
    let me = b.person();
    let after = me.say("dev", "after");
    assert!(after.revision > cursor.revision, "{} > {}", after.revision, cursor.revision);
    assert_eq!(after.seq, before.seq + 1, "seq continues");
    assert_eq!(posted_ids(&me.events_after(&cursor.cursor)), vec![after.id.clone()]);
    assert_eq!(posted_ids(&me.events_after(&before.id)), vec![after.id]);
}

/// board.md §8.3: locally the log is kept whole (but for the test control): a cursor from before every write still
/// reads the whole log, never `compacted`.
#[test]
fn locally_the_log_is_kept_whole() {
    let b = board_or_skip!();
    let me = b.person();
    let first = header(&me.open.header).cursor;
    let ids: Vec<String> = (0..300).map(|i| me.say(&format!("c{}", i % 7), "x").id).collect();
    let mut cursor = first;
    let mut got = vec![];
    loop {
        let w = me.wait(wait_req(Some(&cursor), types_filter(&[ev::ITEM_POSTED]), 1, Some(100))).expect("never compacted locally");
        if w.events.is_empty() {
            break;
        }
        got.extend(posted_ids(&w.events));
        cursor = w.cursor;
    }
    assert_eq!(got, ids);
}

/// board.md §8.3, §11: a client must not build cursors: a made-up one fails `invalid` reason `cursor`.
#[test]
fn a_made_up_cursor_is_invalid() {
    let b = board_or_skip!();
    let me = b.person();
    me.say("dev", "x");
    for bad in ["garbage", "0", "-1", "\u{0}"] {
        assert_fails(me.wait(wait_req(Some(bad), pb::EventFilter::default(), 10, None)), "invalid", "cursor");
    }
    let r = me.read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), after: Some("garbage".into()), ..Default::default() });
    assert_fails(r, "invalid", "cursor");
}

/// board.md §8.6: each read answer is a consistent snapshot at its header's cursor: under concurrent posts, the items
/// a `Read` returned and the events after its cursor are, together, every item once.
#[test]
fn a_read_is_a_snapshot_at_its_cursor() {
    let b = board_or_skip!();
    let me = b.person();
    let fx = b.agent("fx");
    let n = 80;
    let (snapshot, posted) = std::thread::scope(|s| {
        let writer = s.spawn(|| (0..n).map(|i| me.say("dev", &format!("{i}")).id).collect::<Vec<_>>());
        std::thread::sleep(Duration::from_millis(30));
        let r = fx.read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), limit: Some(500), ..Default::default() });
        (r, writer.join().expect("writer"))
    });
    let snapshot = match snapshot {
        Ok(r) => r,
        Err(f) if f.code() == "not-found" => return, // read before the channel's first post: nothing to compare
        Err(f) => panic!("read: {f:?}"),
    };
    let mut seen: Vec<String> = snapshot.items.iter().map(|i| i.id.clone()).collect();
    let h = header(&snapshot.header);
    assert!(snapshot.items.iter().all(|i| i.revision <= h.revision), "nothing newer than the snapshot");
    seen.extend(posted_ids(&fx.events_after(&h.cursor)));
    assert_eq!(seen, posted);
}

/// board.md §8.3, §10.2: compaction (here the local test control, as a hosted board's retention): a cursor behind
/// the oldest fails `compacted` with `oldest_cursor` (`Wait` and `Events`); reading from `oldest_cursor` gives every
/// event that is left; items are never compacted, so a snapshot is whole.
#[test]
fn a_cursor_behind_compaction_fails_compacted() {
    let b = board_or_skip!();
    let me = b.person();
    let old = me.now().cursor;
    let early: Vec<String> = (0..5).map(|i| me.say("dev", &format!("early {i}")).id).collect();
    let cut = me.now().cursor;
    let late: Vec<String> = (0..3).map(|i| me.say("dev", &format!("late {i}")).id).collect();
    me.compact(&cut);
    let f = assert_fails(me.wait(wait_req(Some(&old), pb::EventFilter::default(), 10, None)), "compacted", "");
    let oldest = f.error.oldest_cursor.clone().expect("oldest_cursor");
    let f = me.events(pb::EventsRequest { cursor: Some(old.clone()), ..Default::default() }).map(drop).expect_err("Events from behind");
    assert_eq!(f.code(), "compacted", "{f:?}");
    assert_fails(me.wait(wait_req(Some(&early[0]), pb::EventFilter::default(), 10, None)), "compacted", "");
    assert_eq!(posted_ids(&me.events_after(&oldest)), late, "every event that is left");
    let items: Vec<String> = me.channel_items("dev").into_iter().map(|i| i.id).collect();
    assert_eq!(items, early.into_iter().chain(late).collect::<Vec<_>>(), "items are never compacted");
}

/// board.md §4.3, §8.5, §8.6: a `Read` limit above 500, a `Wait` limit above 1,000 and a `Wait` timeout above 5 minutes
/// are clamped, never refused.
#[test]
fn read_and_wait_bounds_are_clamped() {
    let b = board_or_skip!();
    let me = b.person();
    let start = me.now().cursor;
    for i in 0..3 {
        me.say("dev", &format!("{i}"));
    }
    let r = me
        .read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), limit: Some(10_000), ..Default::default() })
        .expect("a Read limit above 500 is clamped");
    assert_eq!(r.items.len(), 3);
    let t0 = std::time::Instant::now();
    let w = me.wait(wait_req(Some(&start), types_filter(&[ev::ITEM_POSTED]), 3_600_000, Some(1_000_000))).expect("clamped, not refused");
    assert_eq!(w.events.len(), 3);
    assert!(t0.elapsed() < Duration::from_secs(10), "it returned on the match: {:?}", t0.elapsed());
}

/// board.md §8.5; cli.md `mascc board wait`: one `Wait` waits at most the server's longest wait (here
/// `--max-wait-ms 300`), and `mascc board wait --timeout-ms N` waits again from the cursor it returned until N is up
/// or an event comes.
#[test]
fn board_wait_waits_past_the_servers_cap() {
    let b = board_or_skip!("core").restart_with(&["--max-wait-ms", "300"]);
    let me = b.person();
    let p = b.project.clone();
    let from = me.now().cursor;
    // The server's own cap: one call asked for 5 s answers after about 300 ms.
    let t0 = std::time::Instant::now();
    let r = me.wait(wait_req(Some(&from), pb::EventFilter { channels: vec!["w".into()], ..Default::default() }, 5000, None)).expect("wait");
    assert!(r.timed_out && t0.elapsed() < Duration::from_millis(3000), "capped at 300 ms: {:?}", t0.elapsed());

    // No event: the CLI waits its whole --timeout-ms, then says it timed out.
    let t0 = std::time::Instant::now();
    let o = b.cli(&["board", "wait", "--channel", "w", "--cursor", &from, "--timeout-ms", "2000", "--project", &p, "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).expect("json");
    assert!(v["timedOut"] == true && v["events"].as_array().is_some_and(Vec::is_empty), "{v}");
    assert!(t0.elapsed() >= Duration::from_millis(1900), "it waited its own 2 s, not the server's 300 ms: {:?}", t0.elapsed());

    // An event after several of the server's waits wakes it.
    let child = b.cli_spawn(&["board", "wait", "--channel", "w", "--cursor", &from, "--timeout-ms", "21600000", "--project", &p, "--json"]);
    std::thread::sleep(Duration::from_millis(1200));
    let posted = me.post("w", draft("note", "late")).expect("post");
    let o = child.wait_with_output().expect("board wait");
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).expect("json");
    assert_eq!(v["timedOut"], false, "{v}");
    assert!(v.to_string().contains(&posted.item.expect("the item").id), "{v}");
}

/// cli.md `mascc board wait`: a wait whose server goes away (restarts) fails as `unavailable` reason `transport`, not
/// `internal`, and its `next` names the cursor to wait again from.
#[test]
fn a_wait_whose_server_goes_away_is_unavailable() {
    let b = board_or_skip!("core");
    let me = b.person();
    let p = b.project.clone();
    let from = me.now().cursor;
    drop(me);
    let child = b.cli_spawn(&["board", "wait", "--channel", "w", "--cursor", &from, "--timeout-ms", "60000", "--project", &p, "--json"]);
    std::thread::sleep(Duration::from_millis(800));
    let b = b.restart(&[]);
    let o = child.wait_with_output().expect("board wait");
    assert_eq!(o.status.code(), Some(1), "an error: {}", String::from_utf8_lossy(&o.stdout));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&o.stdout)));
    let e = &v["error"];
    assert_eq!(e["code"], "unavailable", "{v}");
    assert_eq!(e["reason"], "transport", "{v}");
    assert!(e["next"].as_str().is_some_and(|n| n.contains(&format!("--cursor {from}"))), "{v}");
    // The wait again, as next says, works on the restarted server.
    let o = b.cli(&["board", "wait", "--channel", "w", "--cursor", &from, "--timeout-ms", "200", "--project", &p, "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
}
