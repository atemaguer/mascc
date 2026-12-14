//! The board: claims, fencing tokens, leases, expiry and the attempts cap (spec/board.md §6). Every test skips while
//! `mascc board serve` is not built, or has no `tasks` part (src/board.rs).
//!
//! Expiry is by the server's clock alone (§6.3): the expiry tests move the board's clock forward with the test
//! control of §10.2 (`Board::advance`) rather than wait for a lease.

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;
use std::time::Duration;

fn renew(task: &str, token: i64) -> pb::RenewClaimRequest {
    pb::RenewClaimRequest { task: task.into(), claim_token: token, ..Default::default() }
}

fn ready_in(channel: &str) -> pb::ClaimTaskRequest {
    pb::ClaimTaskRequest { which: Some(pb::claim_task_request::Which::ReadyIn(channel.into())), ..Default::default() }
}

/// Move the board's clock past a claim's expiry (§10.2): by its whole lease, and a second more.
fn advance_past(b: &Board, c: &pb::Claim) {
    b.advance(c.lease_ms + 1000);
}

/// board.md §6.1: of concurrent claims of one task exactly one wins; the others fail `not-claimable` reason `claimed`
/// naming the holder.
#[test]
fn concurrent_claims_have_one_winner() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let t = me.new_task("dev", "contended", &[]);
    let n = 8;
    let agents: Vec<Board> = (0..n).map(|i| b.agent(&format!("a{i}"))).collect();
    let results = at_once(n, |i| agents[i].claim(&t.id, None));
    let winners: Vec<usize> = results.iter().enumerate().filter(|(_, r)| r.is_ok()).map(|(i, _)| i).collect();
    assert_eq!(winners.len(), 1, "exactly one: {results:?}");
    let holder = agents[winners[0]].name();
    for r in results.into_iter().filter(|r| r.is_err()) {
        let f = assert_fails(r, "not-claimable", "claimed");
        assert_eq!(f.error.holder.as_deref(), Some(holder.as_str()), "{f:?}");
    }
    let task = me.task(&t.id);
    assert_eq!(task.attempts, 1, "one claim, one attempt");
    assert!(same_actor(task.holder.as_ref().expect("holder"), &agents[winners[0]].actor()));
}

/// board.md §6.1: "the oldest ready task I may claim": concurrent claimants of a channel get distinct tasks, oldest
/// first, and the rest `not-claimable` reason `none-ready`.
#[test]
fn concurrent_claims_of_any_ready_task_get_distinct_tasks() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let tasks: Vec<pb::Item> = (0..3).map(|i| me.new_task("q", &format!("t{i}"), &[])).collect();
    me.new_task("other", "not in q", &[]);
    let n = 6;
    let agents: Vec<Board> = (0..n).map(|i| b.agent(&format!("w{i}"))).collect();
    let results = at_once(n, |i| agents[i].claim_req(ready_in("q")));
    let mut got: Vec<String> = results.iter().filter_map(|r| r.as_ref().ok()).map(|r| r.task.as_ref().expect("task").id.clone()).collect();
    got.sort();
    let mut want: Vec<String> = tasks.iter().map(|t| t.id.clone()).collect();
    want.sort();
    assert_eq!(got, want, "each task once: {results:?}");
    for r in results.into_iter().filter(|r| r.is_err()) {
        assert_fails(r, "not-claimable", "none-ready");
    }
    // One claimant alone gets the oldest.
    let first = me.new_task("q2", "old", &[]);
    me.new_task("q2", "new", &[]);
    assert_eq!(agents[0].claim_req(ready_in("q2")).expect("claim").task.map(|t| t.id), Some(first.id));
}

/// board.md §6.1, §11: a waiting task fails `not-claimable` reason `waiting`; an unknown id and an item that is not a
/// task fail `not-found` reason `task`.
#[test]
fn waiting_and_unknown_tasks_are_not_claimable() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let a = me.new_task("dev", "a", &[]);
    let w = me.new_task("dev", "w", &[&a.id]);
    assert_fails(me.claim(&w.id, None), "not-claimable", "waiting");
    assert_fails(me.claim("no-such-task", None), "not-found", "task");
    let m = me.say("dev", "a message");
    assert_fails(me.claim(&m.id, None), "not-found", "task");
}

/// board.md §6.1: with `wait_ms`, a claim of any ready task that finds none waits until one becomes ready, or fails
/// `none-ready` when the time is up.
#[test]
fn a_claim_waits_for_a_ready_task() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t0 = std::time::Instant::now();
    assert_fails(fx.claim_req(pb::ClaimTaskRequest { wait_ms: Some(700), ..ready_in("q") }), "not-claimable", "none-ready");
    assert!(t0.elapsed() >= Duration::from_millis(600), "it waited: {:?}", t0.elapsed());
    let pre = me.new_task("q", "pre", &[]);
    me.claim(&pre.id, None).expect("take pre, so that q has nothing ready");
    let w = me.new_task("q", "w", &[&pre.id]);
    let got = std::thread::scope(|s| {
        let h = s.spawn(|| fx.claim_req(pb::ClaimTaskRequest { wait_ms: Some(20_000), ..ready_in("q") }));
        std::thread::sleep(Duration::from_millis(500));
        let t1 = std::time::Instant::now();
        me.complete(&pre.id, None).expect("complete pre: w becomes ready");
        let r = h.join().expect("the claimant");
        (r, t1.elapsed())
    });
    let (r, took) = got;
    assert_eq!(r.expect("the waiting claim").task.map(|t| t.id), Some(w.id));
    assert!(took < Duration::from_secs(10), "it returned when w became ready, not at the timeout: {took:?}");
}

/// board.md §6.2: the fencing token is the revision at which the claim was taken: strictly greater than every earlier
/// claim's, never reused.
#[test]
fn fencing_tokens_are_revisions_and_increase() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let t = me.new_task("dev", "t", &[]);
    let r1 = fx.claim(&t.id, None).expect("claim");
    let c1 = r1.claim.as_ref().expect("claim");
    assert_eq!(c1.token, header(&r1.header).revision, "the revision of the claim's write");
    fx.release(&t.id, c1.token).expect("release");
    let c2 = gx.hold(&t.id);
    assert!(c2.token > c1.token);
    let other = me.new_task("dev", "other", &[]);
    let c3 = fx.hold(&other.id);
    assert!(c3.token > c2.token, "greater than every earlier claim's on the board");
    assert_eq!(me.task(&t.id).attempts, 2);
    assert_eq!(c2.attempt, 2);
}

/// board.md §6.2: a write whose token is not the task's current claim's fails `claim-lost` and writes nothing: a
/// renewal, a completion, a release, and a reply into the task's thread that carries the token. The reason is how the
/// token's claim ended (`released`, though the task was claimed again since, with `holder` naming the new holder);
/// another task's token is `stale`.
#[test]
fn a_stale_token_writes_nothing() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let t = me.new_task("dev", "t", &[]);
    let old = fx.hold(&t.id);
    fx.release(&t.id, old.token).expect("release");
    let new = gx.hold(&t.id);
    let before = me.now();
    let progress = pb::RenewClaimRequest { progress: Some("stale progress".into()), ..renew(&t.id, old.token) };
    let f = assert_fails(fx.renew(progress), "claim-lost", "released");
    assert_eq!(f.error.holder.as_deref(), Some(gx.name().as_str()), "the current holder: {f:?}");
    assert_fails(fx.complete(&t.id, Some(old.token)), "claim-lost", "released");
    assert_fails(fx.release(&t.id, old.token), "claim-lost", "released");
    let reply = pb::ReplyRequest { to_item: t.id.clone(), item: Some(note("late result")), claim_token: Some(old.token), ..Default::default() };
    assert_fails(fx.reply_req(reply), "claim-lost", "released");
    assert!(me.events_after(&before.cursor).is_empty(), "nothing written");
    let task = me.task(&t.id);
    assert_eq!(state_of(&task), State::Claimed);
    assert_ne!(task.progress, "stale progress");
    assert!(same_actor(task.holder.as_ref().expect("holder"), &gx.actor()));
    // The current token works, and another task's token does not.
    let other = me.new_task("dev", "other", &[]);
    let oc = gx.hold(&other.id);
    assert_fails(gx.renew(renew(&t.id, oc.token)), "claim-lost", "stale");
    assert!(gx.renew(renew(&t.id, new.token)).is_ok());
}

/// board.md §6.2, §6.5: a token is not a capability: the current token sent by an actor that is not the holder (another
/// profile of its principal, or the principal of a profile's claim) fails `claim-lost` reason `taken`, naming the
/// holder, and writes nothing; the holder's own write with it applies.
#[test]
fn a_token_needs_its_holder() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let t = me.new_task("dev", "t", &[]);
    let c = fx.hold(&t.id);
    let before = me.now();
    let f = assert_fails(gx.renew(pb::RenewClaimRequest { progress: Some("not mine".into()), ..renew(&t.id, c.token) }), "claim-lost", "taken");
    assert_eq!(f.error.holder.as_deref(), Some(fx.name().as_str()), "{f:?}");
    assert_fails(gx.complete(&t.id, Some(c.token)), "claim-lost", "taken");
    assert_fails(gx.release(&t.id, c.token), "claim-lost", "taken");
    let reply = pb::ReplyRequest { to_item: t.id.clone(), item: Some(note("not mine")), claim_token: Some(c.token), ..Default::default() };
    assert_fails(gx.reply_req(reply), "claim-lost", "taken");
    // Nor is the principal of a profile's claim its holder (a profile acts for its principal, not the reverse).
    assert_fails(me.renew(renew(&t.id, c.token)), "claim-lost", "taken");
    assert!(me.events_after(&before.cursor).is_empty(), "nothing written");
    assert!(same_actor(me.task(&t.id).holder.as_ref().expect("holder"), &fx.actor()));
    assert!(fx.renew(renew(&t.id, c.token)).is_ok(), "the holder's own token works");
}

/// board.md §6.3: a renewal starts the lease again from the server's now; with neither progress nor phase it is not
/// an event; with progress it appends `claim.progress` and the task keeps it. `renew_after_ms` is 0.8 of the lease.
#[test]
fn renewal_is_a_heartbeat_that_carries_progress_up() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let l = fx.limits();
    assert!(l.lease_min_ms > 0 && l.lease_min_ms <= l.lease_default_ms && l.lease_default_ms <= l.lease_max_ms, "Open reports the lease bounds: {l:?}");
    let t = me.new_task("dev", "t", &[]);
    let c = fx.hold(&t.id);
    assert_eq!(c.lease_ms, l.lease_default_ms, "no lease asked: the default");
    assert_eq!(c.renew_after_ms, c.lease_ms * 8 / 10, "0.8 of the lease");
    assert!(c.expires_at >= c.taken_at + c.lease_ms - 1000, "{c:?}");
    fx.advance(1000);
    let now = me.now();
    let r = fx.renew(renew(&t.id, c.token)).expect("heartbeat");
    assert_eq!(header(&r.header).revision, now.revision, "a bare heartbeat takes no revision (§6.3)");
    let rc = r.claim.expect("claim");
    assert!(rc.expires_at >= c.expires_at + 1000, "the lease starts again from the server's now: {} > {}", rc.expires_at, c.expires_at);
    assert_eq!(rc.token, c.token, "a renewal keeps the token");
    assert!(me.events_after(&now.cursor).is_empty(), "a bare heartbeat is not an event");
    let cursor = now.cursor;
    let r = fx.renew(pb::RenewClaimRequest { progress: Some("half way".into()), ..renew(&t.id, c.token) }).expect("progress");
    assert_eq!(r.claim.expect("claim").progress, "half way");
    assert_eq!(types_of(&me.events_after(&cursor)), vec![ev::CLAIM_PROGRESS.to_string()]);
    assert_eq!(me.task(&t.id).progress, "half way");
    assert_fails(fx.renew(pb::RenewClaimRequest { progress: Some("x".repeat(1025)), ..renew(&t.id, c.token) }), "invalid", "");
}

/// board.md §6.3: every read shows the claim as its last renewal left it, not as it was taken: a bare heartbeat takes
/// no revision, yet the task read through its thread (`mascc task get`), `GetItem`, `ListTasks` and its channel all
/// show the renewed `expires_at`; so do the events written after it, and `claim.expired` carries the last expiry.
#[test]
fn reads_and_events_show_the_renewed_expiry() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let lease = fx.limits().lease_min_ms * 2;
    let t = me.new_task("dev", "renewed", &[]);
    let c = fx.claim(&t.id, Some(lease)).expect("claim").claim.expect("claim");
    let mut last = c.clone();
    for _ in 0..2 {
        fx.advance(last.renew_after_ms);
        last = fx.renew(pb::RenewClaimRequest { lease_ms: Some(lease), ..renew(&t.id, c.token) }).expect("heartbeat").claim.expect("claim");
    }
    assert!(last.expires_at > c.expires_at, "the renewals moved the expiry: {c:?} → {last:?}");
    let same = |what: &str, got: Option<&pb::Claim>| {
        let got = got.unwrap_or_else(|| panic!("{what}: no claim"));
        assert_eq!((got.expires_at, got.lease_ms, got.renew_after_ms, got.token), (last.expires_at, last.lease_ms, last.renew_after_ms, c.token), "{what}: {got:?}, renewed {last:?}");
    };
    same("the thread's root (task get)", me.task(&t.id).claim.as_ref());
    let got = me.ok("GetItem", |mut s| {
        let id = t.id.clone();
        async move { s.get_item(pb::GetItemRequest { item: id }).await }
    });
    same("GetItem", got.item.as_ref().and_then(|i| i.task.as_ref()).and_then(|t| t.claim.as_ref()));
    let listed = me.list_tasks(pb::ListTasksRequest { channel: "dev".into(), ..Default::default() }).expect("list").tasks;
    same("ListTasks", listed.iter().find(|i| i.id == t.id).and_then(|i| i.task.as_ref()).and_then(|t| t.claim.as_ref()));
    let channel = me.channel_items("dev");
    same("the channel", channel.iter().find(|i| i.id == t.id).and_then(|i| i.task.as_ref()).and_then(|t| t.claim.as_ref()));
    // A write after the heartbeats (a phase) saves and reports the renewed claim, not the one it was taken with.
    let cursor = me.now().cursor;
    let r = fx.renew(pb::RenewClaimRequest { phase: pb::Phase::Active as i32, ..renew(&t.id, c.token) }).expect("phase");
    let last = r.claim.expect("claim");
    let items: Vec<pb::Item> = me.events_after(&cursor).into_iter().filter_map(|e| match e.body {
        Some(pb::event::Body::Item(i)) if i.id == t.id => Some(i),
        _ => None,
    }).collect();
    assert!(!items.is_empty(), "the phase change is an event with the task");
    for i in &items {
        let got = i.task.as_ref().and_then(|t| t.claim.as_ref()).expect("claim");
        assert_eq!(got.expires_at, last.expires_at, "{got:?}");
    }
    let cursor = me.now().cursor;
    fx.advance(last.lease_ms + 1000);
    let w = me.wait_for(&cursor, types_filter(&[ev::CLAIM_EXPIRED]), 10_000);
    let expired = w.events.iter().find_map(|e| match &e.body {
        Some(pb::event::Body::Claim(cl)) if cl.task == t.id => Some(cl.clone()),
        _ => None,
    });
    let expired = expired.unwrap_or_else(|| panic!("claim.expired with its claim: {w:?}"));
    assert_eq!(expired.expires_at, last.expires_at, "claim.expired carries the last expiry: {expired:?}, renewed {last:?}");
}

/// board.md §6.3, §4.3: the claim's lease is the one asked within the bounds; one asked outside them is clamped (not
/// refused; zero is the default), and the claim's `lease_ms` is the lease granted, with `renew_after_ms` 0.8 of it. A renewal's lease is
/// clamped the same way.
#[test]
fn a_claim_takes_the_lease_asked_or_the_nearest_bound() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let l = me.limits();
    let t = me.new_task("dev", "t", &[]);
    let lease = l.lease_min_ms + 1000;
    let c = me.claim(&t.id, Some(lease)).expect("claim").claim.expect("claim");
    assert_eq!(c.lease_ms, lease);
    assert_eq!(c.renew_after_ms, lease * 8 / 10);
    for (asked, granted) in [(l.lease_max_ms + 1, l.lease_max_ms), (l.lease_min_ms - 1, l.lease_min_ms), (-5, l.lease_min_ms), (0, l.lease_default_ms)] {
        let u = me.new_task("dev", &format!("asked {asked}"), &[]);
        let c = me.claim(&u.id, Some(asked)).unwrap_or_else(|f| panic!("a lease of {asked} is clamped, not refused: {f:?}")).claim.expect("claim");
        assert_eq!(c.lease_ms, granted, "asked {asked}: {c:?}");
        assert_eq!(c.renew_after_ms, granted * 8 / 10);
        assert!(c.expires_at >= c.taken_at + granted - 1000 && c.expires_at <= c.taken_at + granted + 1000, "{c:?}");
    }
    let r = me.renew(pb::RenewClaimRequest { lease_ms: Some(l.lease_max_ms * 2), ..renew(&t.id, c.token) }).expect("renew, clamped");
    assert_eq!(r.claim.expect("claim").lease_ms, l.lease_max_ms);
}

/// board.md §6.3, §6.4: a claim cannot be renewed past `max_claim_ms` after it was taken: such a renewal answers with
/// the capped `expires_at` and `capped` true, and at that expiry the claim ends as any other (`claim-lost` reason
/// `expired`, the task open again).
#[test]
fn renewals_are_capped_at_max_claim_ms() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let l = fx.limits();
    assert!(l.max_claim_ms > l.lease_max_ms, "Open reports max_claim_ms (default 4 hours): {l:?}");
    let t = me.new_task("dev", "long", &[]);
    let c = fx.claim(&t.id, Some(l.lease_max_ms)).expect("claim").claim.expect("claim");
    let cap = c.taken_at + l.max_claim_ms;
    let mut last = c.clone();
    let mut n = 0;
    while !last.capped {
        n += 1;
        assert!(n < 1000, "never capped: {last:?}");
        fx.advance(last.renew_after_ms);
        last = fx.renew(pb::RenewClaimRequest { lease_ms: Some(l.lease_max_ms), ..renew(&t.id, c.token) }).expect("renew").claim.expect("claim");
        assert!(last.expires_at <= cap, "never past taken_at + max_claim_ms: {last:?}");
    }
    assert_eq!(last.expires_at, cap, "the capped expiry: {last:?}");
    // The capping renewal was less than a lease before the cap: a lease more is past it.
    fx.advance(l.lease_max_ms + 1000);
    assert_fails(fx.renew(renew(&t.id, c.token)), "claim-lost", "expired");
    assert_eq!(state_of(&me.task(&t.id)), State::Open);
}

/// board.md §6.4, §6.2, §5.1: a claim that is not renewed ends at its expiry: a reader never sees it live after
/// `expires_at` (whether or not the reaper ran), `claim.expired` is appended, the task is open again with its
/// progress kept, and the old token fails `claim-lost` reason `expired`.
#[test]
fn an_expired_claim_reopens_the_task_and_keeps_its_progress() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let lease = fx.limits().lease_min_ms;
    let t = me.new_task("dev", "t", &[]);
    let cursor = me.now().cursor;
    let c = fx.claim(&t.id, Some(lease)).expect("claim").claim.expect("claim");
    let r = fx.renew(pb::RenewClaimRequest { progress: Some("step 1 of 3".into()), lease_ms: Some(lease), ..renew(&t.id, c.token) }).expect("renew");
    advance_past(&fx, &r.claim.expect("claim"));
    let task = me.task(&t.id);
    assert_eq!(state_of(&task), State::Open, "never live after its expiry: {task:?}");
    assert!(task.holder.is_none() && task.claim.is_none(), "{task:?}");
    assert!(task.ready);
    assert_eq!(task.progress, "step 1 of 3", "the progress is kept for the next holder");
    assert_eq!(ids_of_ready(&gx), vec![t.id.clone()], "ready again");
    // The reaper writes claim.expired as an ordinary event.
    let w = me.wait_for(&cursor, types_filter(&[ev::CLAIM_EXPIRED]), 10_000);
    assert!(!w.timed_out && w.events.iter().any(|e| e.subject == t.id || matches!(&e.body, Some(pb::event::Body::Claim(cl)) if cl.task == t.id)), "{w:?}");
    assert_fails(fx.renew(renew(&t.id, c.token)), "claim-lost", "expired");
    let c2 = gx.hold(&t.id);
    assert!(c2.token > c.token);
    assert_eq!(me.task(&t.id).attempts, 2);
}

fn ids_of_ready(b: &Board) -> Vec<String> {
    b.ready_tasks("dev").into_iter().map(|t| t.id).collect()
}

/// board.md §6.4: a claim ending by expiry when `attempts` reached `max_attempts` fails the task (`state_reason`
/// `attempts`) and posts a `blocker` to its owner.
#[test]
fn the_attempts_cap_fails_the_task_at_expiry() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let lease = fx.limits().lease_min_ms;
    let t = me.create_task("dev", pb::TaskDraft { max_attempts: Some(1), ..task_draft("one chance") }).expect("create").task.expect("task");
    let c = fx.claim(&t.id, Some(lease)).expect("claim").claim.expect("claim");
    advance_past(&fx, &c);
    let task = me.task(&t.id);
    assert_eq!(state_of(&task), State::Failed, "{task:?}");
    assert_eq!(task.state_reason.as_deref(), Some("attempts"));
    assert_fails(me.claim(&t.id, None), "not-claimable", "terminal");
    let blocker = me
        .thread_items(&t.id)
        .into_iter()
        .find(|i| i.tier == pb::Tier::Observed as i32 && i.author.as_ref().is_some_and(|a| a.principal == "mascc-board"))
        .unwrap_or_else(|| panic!("a notice to the owner (expired at {}): {:?}", c.expires_at, me.thread_items(&t.id)));
    assert!(blocker.to.iter().any(|a| same_actor(a, &me.actor())), "{blocker:?}");
    assert_eq!(blocker.tier, pb::Tier::Observed as i32);
}

/// board.md §6.4: a release when `attempts` reached `max_attempts` fails the task too; below the cap it reopens it.
#[test]
fn the_attempts_cap_fails_the_task_at_release() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.create_task("dev", pb::TaskDraft { max_attempts: Some(2), ..task_draft("two chances") }).expect("create").task.expect("task");
    let c = fx.hold(&t.id);
    let r = fx.release(&t.id, c.token).expect("release").task.and_then(|t| t.task).expect("task");
    assert_eq!(state_of(&r), State::Open);
    let c = fx.hold(&t.id);
    let r = fx.release(&t.id, c.token).expect("release").task.and_then(|t| t.task).expect("task");
    assert_eq!(state_of(&r), State::Failed, "{r:?}");
    assert_eq!(r.state_reason.as_deref(), Some("attempts"));
    assert_eq!(r.attempts, 2);
}

/// board.md §6.4: the owner may raise `max_attempts` with `AssignTask` before the cap is reached.
#[test]
fn raising_the_cap_before_it_is_reached() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.create_task("dev", pb::TaskDraft { max_attempts: Some(1), ..task_draft("t") }).expect("create").task.expect("task");
    let c = fx.hold(&t.id);
    me.assign(pb::AssignTaskRequest { task: t.id.clone(), max_attempts: Some(3), ..Default::default() }).expect("raise the cap");
    let r = fx.release(&t.id, c.token).expect("release").task.and_then(|t| t.task).expect("task");
    assert_eq!(state_of(&r), State::Open, "{r:?}");
}

/// board.md §6.1: a retry of a claim with the same idempotency key returns the same claim, also after it was renewed.
#[test]
fn a_claim_retry_returns_the_same_claim_after_renewal() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.new_task("dev", "t", &[]);
    let req =
        || pb::ClaimTaskRequest { which: Some(pb::claim_task_request::Which::Task(t.id.clone())), idempotency_key: "claim-1".into(), ..Default::default() };
    let first = fx.claim_req(req()).expect("claim").claim.expect("claim");
    fx.renew(pb::RenewClaimRequest { progress: Some("p".into()), ..renew(&t.id, first.token) }).expect("renew");
    let again = fx.claim_req(req()).expect("the retry");
    assert!(header(&again.header).replayed);
    let c = again.claim.expect("claim");
    assert_eq!((c.id.as_str(), c.token), (first.id.as_str(), first.token));
    assert_eq!(me.task(&t.id).attempts, 1, "no second attempt");
}

/// board.md §6.3: cancellation goes down: after the owner cancels, the holder's renewal fails `claim-lost` reason
/// `canceled`.
#[test]
fn a_cancel_reaches_the_holder_at_its_next_renewal() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.new_task("dev", "t", &[]);
    let c = fx.hold(&t.id);
    me.cancel(&t.id).expect("cancel");
    assert_fails(fx.renew(renew(&t.id, c.token)), "claim-lost", "canceled");
    assert_fails(
        fx.block(pb::BlockTaskRequest { task: t.id.clone(), claim_token: c.token, ask: Some(draft("ask", "?")), ..Default::default() }),
        "claim-lost",
        "",
    );
}

/// board.md §6.3, §6.5: a claimed task changes only through its holder (with the token), its owner or `assign`; the
/// claim's holder and task are reported on the claim.
#[test]
fn the_claim_names_its_task_and_holder() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.new_task("dev", "t", &[]);
    let c = fx.hold(&t.id);
    assert_eq!(c.task, t.id);
    assert!(same_actor(c.holder.as_ref().expect("holder"), &fx.actor()));
    assert_eq!(c.attempt, 1);
    let on_task = me.task(&t.id).claim.expect("the current claim on the task");
    assert_eq!((on_task.id.as_str(), on_task.token), (c.id.as_str(), c.token));
}

/// The CLI's `mascc <args>` as a shell word list, for a command that `mascc task run` starts.
fn mascc_sh() -> String {
    mascc_conformance::mascc_bin().iter().map(|w| format!("'{}'", w.replace('\'', r"'\''"))).collect::<Vec<_>>().join(" ")
}

/// board.md §6.1, §6.7: `mascc task run --ready <channel> --wait-ms N` that finds no ready task waits for one up to N ms,
/// also past the server's longest wait of one claim (`mascc board serve --max-claim-wait-ms`, here 300 ms): it claims
/// again, then runs the command and settles; with none by then it fails `none-ready` (exit 125) and runs nothing.
/// `mascc task claim --ready --wait-ms` waits the same way.
#[test]
fn task_run_waits_for_a_ready_task() {
    let b = board_or_skip!("core", "tasks").restart_with(&["--max-claim-wait-ms", "300"]);
    let me = b.person();
    let t0 = std::time::Instant::now();
    let o = b.cli(&["task", "run", "--project", &b.project, "--ready", "q", "--wait-ms", "2500", "--json", "--", "true"]);
    assert_eq!(o.status.code(), Some(125), "no ready task: a board error: {}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("none-ready"), "{}", String::from_utf8_lossy(&o.stdout));
    assert!(t0.elapsed() >= Duration::from_millis(2400), "it waited its own --wait-ms, not the server's 300 ms: {:?}", t0.elapsed());
    let (o, t, took) = std::thread::scope(|s| {
        let h = s.spawn(|| b.cli(&["task", "run", "--project", &b.project, "--ready", "q", "--wait-ms", "21600000", "--key", "k1", "--", "true"]));
        std::thread::sleep(Duration::from_millis(1500));
        let t1 = std::time::Instant::now();
        let t = me.new_task("q", "late", &[]);
        let o = h.join().expect("task run");
        (o, t, t1.elapsed())
    });
    assert_eq!(o.status.code(), Some(0), "claimed, ran and completed: {}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(state_of(&me.task(&t.id)), State::Done);
    assert!(took < Duration::from_secs(10), "it ran when the task became ready, not at the timeout: {took:?}");
    let (o, t) = std::thread::scope(|s| {
        let h = s.spawn(|| b.cli(&["task", "claim", "--project", &b.project, "--ready", "q", "--wait-ms", "20000", "--json"]));
        std::thread::sleep(Duration::from_millis(1000));
        let t = me.new_task("q", "later", &[]);
        (h.join().expect("task claim"), t)
    });
    assert_eq!(o.status.code(), Some(0), "claimed: {}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains(&t.id), "{}", String::from_utf8_lossy(&o.stdout));
}

/// board.md §6.2, §6.7, §9.1: a profile of the holder's principal acts for it with the current token: the command
/// that `mascc task run` (run by the person) starts writes under its own profile, and blocks, unblocks and renews with
/// `MASCC_BOARD_TASK_TOKEN`; a profile also renews and replies with the token of its principal's own claim. Fencing stays: without the token, or with a token whose claim ended, it fails.
#[test]
fn a_profile_of_the_holder_writes_with_its_token() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let wb = b.agent("wb");
    let t = me.new_task("dev", "asks first", &[]);
    let m = mascc_sh();
    let script = format!(
        "set -e; export MASCC_BOARD_PROFILE=wb; {m} task block 'which way?' --kind ask; {m} task unblock; {m} task renew --progress half; echo \"token $MASCC_BOARD_TASK_TOKEN\""
    );
    let o = b.cli(&["task", "run", &t.id, "--project", &b.project, "--", "sh", "-c", &script]);
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert_eq!(o.status.code(), Some(0), "the command blocked, unblocked and renewed: {out}{}", String::from_utf8_lossy(&o.stderr));
    let task = me.task(&t.id);
    assert_eq!(state_of(&task), State::Done, "task run completed it");
    assert_eq!(task.progress, "half");
    let thread = me.thread_items(&t.id);
    let by_wb = |text: &str| thread.iter().any(|i| i.text == text && i.author.as_ref().is_some_and(|a| same_actor(a, &wb.actor())));
    assert!(by_wb("which way?"), "the ask is the profile's: {thread:?}");
    // The claim ended with the task: its token is stale for the profile as for the holder.
    let token: i64 = out.lines().find_map(|l| l.strip_prefix("token ")).expect("the token").trim().parse().expect("a number");
    let block = pb::BlockTaskRequest { task: t.id.clone(), claim_token: token, ask: Some(draft("ask", "late")), ..Default::default() };
    assert_fails(wb.block(block), "claim-lost", "settled");

    // A claim held by the person: its profile needs the current token; another principal's claim is not its own.
    let t2 = me.new_task("dev", "t2", &[]);
    let c = me.hold(&t2.id);
    assert_fails(wb.unblock(&t2.id, c.token + 1), "claim-lost", "stale");
    assert!(wb.renew(pb::RenewClaimRequest { task: t2.id.clone(), claim_token: c.token, progress: Some("by wb".into()), ..Default::default() }).is_ok());
    let reply = pb::ReplyRequest { to_item: t2.id.clone(), item: Some(note("on it")), claim_token: Some(c.token), ..Default::default() };
    assert!(wb.reply_req(reply).is_ok(), "a reply with the token");
    me.release(&t2.id, c.token).expect("the holder releases");
    assert_fails(wb.renew(renew(&t2.id, c.token)), "claim-lost", "released");
}

fn hand_in(b: &Board, task: &str, token: i64, reason: Option<&str>) -> Result<pb::ReleaseClaimResponse, Fail> {
    let req = pb::ReleaseClaimRequest { task: task.into(), claim_token: token, reason: reason.map(String::from), phase: pb::Phase::InReview as i32 };
    b.call(|mut c| async move { c.release_claim(req).await })
}

/// board.md §6.4, §5.3: the holder hands its work in (`ReleaseClaim` with phase `in_review`): the claim ends, the
/// task waits in `in_review` with no holder and no lease, so no time reopens it (finished work is never redone by an
/// expiry), it is never ready, and the old token is `claim-lost` reason `released`. It does not count against the
/// attempts cap. It is claimed by name only (to review or rework it); the owner settles it.
#[test]
fn a_handed_in_task_waits_in_review_without_a_claim() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let t = me.create_task("dev", pb::TaskDraft { max_attempts: Some(1), ..task_draft("deliver") }).expect("create").task.expect("task");
    let c = fx.hold(&t.id);
    let r = hand_in(&fx, &t.id, c.token, Some("built; waits for its landing")).expect("hand in").task.and_then(|t| t.task).expect("task");
    assert_eq!(state_of(&r), State::InReview, "{r:?}");
    assert!(r.holder.is_none() && r.claim.is_none(), "no holder: {r:?}");
    assert_eq!(r.state_reason.as_deref(), Some("handed-in"));
    assert_eq!(r.progress, "built; waits for its landing");
    assert!(!r.ready);
    assert_fails(fx.renew(renew(&t.id, c.token)), "claim-lost", "released");
    // No lease: an hour later it is still in review, not reopened nor failed by the attempts cap.
    fx.advance(3_600_000);
    let task = me.task(&t.id);
    assert_eq!(state_of(&task), State::InReview, "{task:?}");
    assert!(ids_of_ready(&gx).is_empty());
    assert_fails(gx.claim_req(ready_in("dev")), "not-claimable", "none-ready");
    // Claimed by name to rework it, handed in again, then settled by its owner.
    let c2 = gx.hold(&t.id);
    assert!(c2.token > c.token);
    assert_eq!(state_of(&me.task(&t.id)), State::Claimed);
    hand_in(&gx, &t.id, c2.token, None).expect("hand in again");
    let done = me.complete(&t.id, None).expect("the owner completes").task.and_then(|t| t.task).expect("task");
    assert_eq!(state_of(&done), State::Done);
    // A blocked task is not handed in: it waits on an answer.
    let u = me.new_task("dev", "blocked", &[]);
    let c = fx.hold(&u.id);
    fx.block(pb::BlockTaskRequest { task: u.id.clone(), claim_token: c.token, ..Default::default() }).expect("block");
    assert_fails(hand_in(&fx, &u.id, c.token, None), "wrong-state", "");
}

/// board.md §6.7: `mascc task run --on-success in_review` hands the work in at exit 0 (the task waits in `in_review`
/// with the output's last lines as its progress) instead of completing it; a failure still fails the task;
/// `--on-success done` is the default. `mascc task release --in-review` hands in from the command line.
#[test]
fn task_run_on_success_in_review_hands_the_work_in() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let t = me.new_task("q", "deliver", &[]);
    let o = b.cli(&["task", "run", &t.id, "--project", &b.project, "--on-success", "in_review", "--", "sh", "-c", "echo built"]);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let task = me.task(&t.id);
    assert_eq!(state_of(&task), State::InReview, "{task:?}");
    assert!(task.claim.is_none() && task.holder.is_none(), "{task:?}");
    assert_eq!(task.progress, "built");
    let f = me.new_task("q", "breaks", &[]);
    let o = b.cli(&["task", "run", &f.id, "--project", &b.project, "--on-success", "in_review", "--", "false"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(state_of(&me.task(&f.id)), State::Failed);
    let o = b.cli(&["task", "run", "--project", &b.project, "--on-success", "maybe", "--", "true"]);
    assert_eq!(o.status.code(), Some(2), "wrong usage: {}", String::from_utf8_lossy(&o.stderr));
    let r = me.new_task("q", "by hand", &[]);
    let c = me.hold(&r.id);
    let o = b.cli(&["task", "release", &r.id, "--project", &b.project, "--claim-token", &c.token.to_string(), "--in-review"]);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(state_of(&me.task(&r.id)), State::InReview);
}

/// cli.md `mascc task`, `mascc board`: `task block --wait-ms` waits for the answer to its ask and prints its text (none
/// in time: exit 0, `answer` null, the task stays input_required); `board wait` prints the text of an item it woke
/// on; `task get --thread` and `board read --thread` print the task's text once, each reply as a header line with
/// its own text below it.
#[test]
fn the_cli_prints_the_answer_and_the_task_text_once() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let body = "the task's own text\nits second line";
    let t = me.create_task("dev", pb::TaskDraft { text: body.into(), ..task_draft("answer me") }).expect("create").task.expect("the task");
    let c = me.hold(&t.id);
    let token = c.token.to_string();
    let p = b.project.clone();
    let out = |o: &std::process::Output| String::from_utf8_lossy(&o.stdout).to_string();
    let err = |o: &std::process::Output| String::from_utf8_lossy(&o.stderr).to_string();

    // No answer in time: the wait ends, exit 0, the task still blocked.
    let o = b.cli(&["task", "block", &t.id, "nobody home?", "--claim-token", &token, "--wait-ms", "300", "--project", &p, "--json"]);
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", out(&o)));
    assert!(v["answer"].is_null() && v["waitedMs"] == 300, "{v}");
    assert_eq!(state_of(&me.task(&t.id)), State::InputRequired);
    me.unblock(&t.id, c.token).expect("unblock");

    // The answer comes while `block` waits: it prints the answer's text, and the answer unblocked the task.
    let before = me.now().cursor;
    let o = std::thread::scope(|s| {
        let h = s.spawn(|| b.cli(&["task", "block", &t.id, "which way?", "--claim-token", &token, "--wait-ms", "20000", "--project", &p]));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let ask = loop {
            if let Some(a) = me.thread_items(&t.id).into_iter().find(|i| i.text == "which way?") {
                break a;
            }
            assert!(std::time::Instant::now() < deadline, "the ask was posted");
            std::thread::sleep(Duration::from_millis(50));
        };
        me.reply(&ask.id, draft_named("answer", "left,\nthen right", &[])).expect("answer");
        h.join().expect("task block")
    });
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    let text = out(&o);
    assert!(text.contains(" answer\n") && text.contains("      left,\n      then right\n"), "the answer's header and text: {text}");
    assert_ne!(state_of(&me.task(&t.id)), State::InputRequired, "the answer unblocked it");

    // `board wait` prints what it woke on.
    let o = b.cli(&["board", "wait", "--thread", &t.id, "--kind", "answer", "--cursor", &before, "--timeout-ms", "2000", "--project", &p]);
    let text = out(&o);
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    assert!(text.starts_with("item.posted dev #") && text.contains("    left,\n    then right\n") && text.contains("# cursor "), "{text}");

    // The thread: the task's text once; replies as a header and their own text.
    for args in [vec!["task", "get", &t.id, "--thread"], vec!["board", "read", "--thread", &t.id]] {
        let mut args = args.clone();
        args.extend(["--project", &p]);
        let o = b.cli(&args);
        let text = out(&o);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {}", err(&o));
        assert_eq!(text.matches("its second line").count(), 1, "{args:?}: the task's text once: {text}");
        assert!(text.lines().any(|l| l.starts_with("  ↳ #") && l.ends_with(" ask")), "{args:?}: a reply's header: {text}");
        assert!(text.contains("      which way?\n"), "{args:?}: its text below it: {text}");
    }
}
