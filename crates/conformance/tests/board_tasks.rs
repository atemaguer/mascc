//! The board: tasks, edges, ready and plans (spec/board.md §2.5, §5). Every test skips while `mascc board serve` is
//! not built, or has no `tasks` part (src/board.rs).

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;

fn ids(items: &[pb::Item]) -> Vec<String> {
    items.iter().map(|i| i.id.clone()).collect()
}

fn planned(key: &str, needs: &[&str], parent: Option<&str>) -> pb::PlannedTask {
    pb::PlannedTask {
        key: key.into(),
        task: Some(pb::TaskDraft { needs: needs.iter().map(|s| s.to_string()).collect(), parent: parent.map(Into::into), ..task_draft(key) }),
    }
}

fn plan(channel: &str, tasks: Vec<pb::PlannedTask>, edges: Vec<pb::PlannedEdge>) -> pb::PlanTasksRequest {
    pb::PlanTasksRequest { channel: channel.into(), tasks, edges, idempotency_key: String::new() }
}

fn edge(from: &str, to: &str, kind: &str) -> pb::PlannedEdge {
    pb::PlannedEdge { from_item: from.into(), to_item: to.into(), r#type: kind.into() }
}

/// board.md §5.1, §5.2, §2.3: a new task is an item of kind `task`, a thread of its own, `open` and ready, owned by
/// its creator, with no attempts yet and the board's attempts cap.
#[test]
fn a_new_task_is_open_ready_and_owned_by_its_creator() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let t = me.new_task("dev", "do it", &[]);
    assert_eq!(t.kind, "task");
    assert_eq!(t.thread, t.id);
    assert_eq!(t.title, "do it");
    let task = t.task.as_ref().expect("task fields");
    assert_eq!(state_of(task), State::Open);
    assert!(task.ready);
    assert!(same_actor(task.owner.as_ref().expect("an owner"), &me.actor()), "the creator unless set: {task:?}");
    assert!(task.holder.is_none() && task.claim.is_none());
    assert_eq!(task.attempts, 0);
    let cap = match me.limits().max_attempts {
        0 => 3,
        n => n,
    };
    assert_eq!(cap, 3, "the default attempts cap (§5.1)");
    assert_eq!(task.max_attempts, cap);
    let other = b.agent("fx");
    let d = pb::TaskDraft { owner: Some(other.actor()), max_attempts: Some(5), ..task_draft("owned by fx") };
    let t2 = me.create_task("dev", d).expect("create").task.expect("task");
    let task2 = t2.task.expect("task");
    assert!(same_actor(task2.owner.as_ref().expect("owner"), &other.actor()));
    assert_eq!(task2.max_attempts, 5);
}

/// board.md §5.4: every time a task becomes ready the write appends `task.ready`: when it is created ready (by
/// `CreateTask` or a plan), not when it is created waiting, and when a released claim leaves it open and ready again.
#[test]
fn task_ready_is_appended_whenever_a_task_becomes_ready() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let cursor = me.now().cursor;
    let t = me.new_task("dev", "ready at once", &[]);
    let w = me.new_task("dev", "waiting on t", &[&t.id]);
    let plan = pb::PlanTasksRequest {
        channel: "dev".into(),
        tasks: vec![pb::PlannedTask { key: "p".into(), task: Some(task_draft("planned")) }],
        edges: vec![],
        idempotency_key: String::new(),
    };
    let p = me.plan(plan).expect("plan").ids.get("p").cloned().expect("the planned task's id");
    let ready = |c: &str| -> Vec<(String, i64)> {
        me.events_after(c).into_iter().filter(|e| e.r#type == ev::TASK_READY).map(|e| (e.subject, e.revision)).collect()
    };
    let got = ready(&cursor);
    assert_eq!(got.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>(), vec![t.id.clone(), p.clone()], "not the waiting one ({}): {got:?}", w.id);
    assert_eq!(got[0].1, t.revision, "in the write that created it");
    let cursor = me.now().cursor;
    let fx = b.agent("fx");
    let c = fx.hold(&t.id);
    fx.release(&t.id, c.token).expect("release");
    assert_eq!(ready(&cursor).into_iter().map(|(s, _)| s).collect::<Vec<_>>(), vec![t.id.clone()], "ready again after the release");
}

/// board.md §5.4: a `blocks` prerequisite keeps a task waiting until it is `done`; the write that settles it readies
/// its dependents (answer `readied`, `task.ready` in the same revision).
#[test]
fn a_task_waits_until_its_prerequisite_is_done() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let a = me.new_task("dev", "a", &[]);
    let w = me.new_task("dev", "w", &[&a.id]);
    let wt = w.task.as_ref().expect("task");
    assert_eq!(state_of(wt), State::Open);
    assert!(!wt.ready, "waiting: {wt:?}");
    assert_eq!(ids(&me.ready_tasks("dev")), vec![a.id.clone()], "ReadyTasks lists the ready ones only");
    let cursor = me.now().cursor;
    let r = me.complete(&a.id, None).expect("complete a");
    assert_eq!(r.readied, vec![w.id.clone()]);
    assert!(me.task(&w.id).ready);
    let events = me.events_after(&cursor);
    let ready: Vec<&pb::Event> = events.iter().filter(|e| e.r#type == ev::TASK_READY).collect();
    assert_eq!(ready.len(), 1, "{:?}", types_of(&events));
    assert_eq!(ready[0].subject, w.id);
    assert_eq!(ready[0].revision, header(&r.header).revision, "in the write that settled a");
}

/// board.md §5.4: a `failed` or `canceled` prerequisite readies nothing; in the same write the board posts a
/// `blocker` into the dependent's thread, at the `observed` tier, addressed to the dependent's owner, naming the
/// prerequisite.
#[test]
fn a_failed_or_canceled_prerequisite_posts_a_blocker_to_the_owner() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    for settle in ["fail", "cancel"] {
        let a = me.new_task("dev", &format!("{settle} me"), &[]);
        let w = fx.new_task("dev", "depends", &[&a.id]);
        let r = if settle == "fail" { header(&me.fail_task(&a.id, None).expect("fail").header) } else { header(&me.cancel(&a.id).expect("cancel").header) };
        let wt = fx.task(&w.id);
        assert!(!wt.ready && state_of(&wt) == State::Open, "{settle}: readies nothing: {wt:?}");
        let thread = fx.thread_items(&w.id);
        let blocker = thread
            .iter()
            .find(|i| i.author.as_ref().is_some_and(|a| a.principal == "mascc-board"))
            .unwrap_or_else(|| panic!("{settle}: a notice in the dependent's thread: {thread:?}"));
        assert_eq!(blocker.message_kind_name, "note", "{blocker:?}");
        assert_eq!(blocker.tier, pb::Tier::Observed as i32, "{blocker:?}");
        assert!(blocker.to.iter().any(|t| same_actor(t, &fx.actor())), "addressed to the dependent's owner: {blocker:?}");
        assert!(blocker.refs.iter().any(|r| r.value == a.id) || blocker.text.contains(&a.id), "names the prerequisite: {blocker:?}");
        assert_eq!(blocker.revision, r.revision, "{settle}: in the same write");
    }
}

/// board.md §5.4: rule 2 asks for a task in state `done`: a `blocks` edge from a message keeps the dependent waiting;
/// an annotation edge (`related`, an unknown type) does not affect readiness.
#[test]
fn only_a_done_task_satisfies_a_blocks_edge() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let m = me.say("dev", "a message, never done");
    let w = me.new_task("dev", "w", &[]);
    let l = me.link(&m.id, &w.id, "blocks").expect("link");
    assert!(l.edge.as_ref().expect("edge").blocking);
    assert!(!me.task(&w.id).ready, "a message is never done");
    let x = me.new_task("dev", "x", &[]);
    for kind in ["related", "discovered-from", "validates", "mentions"] {
        let e = me.link(&m.id, &x.id, kind).expect("an annotation").edge.expect("edge");
        assert!(!e.blocking, "{kind} is not blocking");
    }
    assert!(me.task(&x.id).ready);
}

/// board.md §5.4 rule 3: a child is waiting while its parent is waiting; a parent that is not waiting (ready, claimed,
/// or a message) does not hold it.
#[test]
fn a_child_waits_while_its_parent_waits() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let pre = me.new_task("dev", "pre", &[]);
    let parent = me.new_task("dev", "parent", &[&pre.id]);
    let d = pb::TaskDraft { parent: Some(parent.id.clone()), ..task_draft("child") };
    let child = me.create_task("dev", d).expect("child").task.expect("task");
    assert!(!child.task.as_ref().expect("task").ready, "the parent waits, so the child does");
    let r = me.complete(&pre.id, None).expect("complete pre");
    assert!(me.task(&parent.id).ready);
    assert!(me.task(&child.id).ready, "the parent is ready: the child too");
    assert!(r.readied.contains(&child.id), "readied in the same write: {:?}", r.readied);
    // A message as a parent is never waiting.
    let m = me.say("dev", "epic");
    let d = pb::TaskDraft { parent: Some(m.id.clone()), ..task_draft("under a message") };
    assert!(me.create_task("dev", d).expect("child").task.expect("task").task.expect("task").ready);
}

/// board.md §2.5, §10.4: a prerequisite or parent that does not exist fails `not-found`.
#[test]
fn an_unknown_prerequisite_is_not_found() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    assert_fails(me.create_task("dev", pb::TaskDraft { needs: vec!["no-such-item".into()], ..task_draft("t") }), "not-found", "");
    assert_fails(me.create_task("dev", pb::TaskDraft { parent: Some("no-such-item".into()), ..task_draft("t") }), "not-found", "");
    assert!(me.list_tasks(pb::ListTasksRequest::default()).expect("ListTasks").tasks.is_empty(), "nothing created");
    let t = me.new_task("dev", "t", &[]);
    assert_fails(me.link("no-such-item", &t.id, "blocks"), "not-found", "");
}

/// board.md §2.5: a cycle among blocking edges (`blocks` and `parent` together, and an edge to itself) is refused
/// with `cycle` and its path; annotation edges never make one.
#[test]
fn cycles_among_blocking_edges_are_refused() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let a = me.new_task("dev", "a", &[]);
    let bb = me.new_task("dev", "b", &[&a.id]);
    let c = me.new_task("dev", "c", &[&bb.id]);
    let f = assert_fails(me.link(&c.id, &a.id, "blocks"), "cycle", "");
    for id in [&a.id, &bb.id, &c.id] {
        assert!(f.error.path.contains(id), "the path names {id}: {:?}", f.error.path);
    }
    assert_fails(me.link(&c.id, &a.id, "parent"), "cycle", "");
    assert_fails(me.link(&a.id, &a.id, "blocks"), "cycle", "");
    assert!(me.link(&c.id, &a.id, "related").is_ok(), "an annotation closes no cycle");
    assert!(me.task(&a.id).ready, "nothing changed");
}

/// board.md §2.5: one edge per `(from_item, to_item, type)`: adding it again is a no-op (`existed`, no event).
#[test]
fn an_edge_exists_once() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let a = me.new_task("dev", "a", &[]);
    let w = me.new_task("dev", "w", &[]);
    let first = me.link(&a.id, &w.id, "blocks").expect("link");
    assert!(!first.existed);
    let cursor = me.now().cursor;
    let again = me.link(&a.id, &w.id, "blocks").expect("again");
    assert!(again.existed);
    assert_eq!(again.edge.map(|e| e.id), first.edge.map(|e| e.id));
    assert!(me.events_after(&cursor).iter().all(|e| e.r#type != ev::EDGE_ADDED), "a no-op appends no edge.added");
}

/// board.md §2.5, §5.4: removing the last blocking edge readies the dependent (`readied`, `task.ready`).
#[test]
fn unlink_readies() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let a = me.new_task("dev", "a", &[]);
    let w = me.new_task("dev", "w", &[&a.id]);
    let cursor = me.now().cursor;
    let r = me.unlink(&a.id, &w.id, "blocks").expect("unlink");
    assert_eq!(r.readied, vec![w.id.clone()]);
    let t = types_of(&me.events_after(&cursor));
    assert!(t.contains(&ev::EDGE_REMOVED.to_string()) && t.contains(&ev::TASK_READY.to_string()), "{t:?}");
    assert_fails(me.unlink(&a.id, &w.id, "blocks"), "not-found", "");
}

/// board.md §5.3: transitions outside the table fail `wrong-state` naming the current state.
#[test]
fn transitions_outside_the_table_fail_wrong_state() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.new_task("dev", "t", &[]);
    let c = fx.hold(&t.id);
    let f = assert_fails(fx.unblock(&t.id, c.token), "wrong-state", "");
    assert_eq!(f.error.state.as_deref(), Some("claimed"));
    // claimed → in_review → active → in_review (the holder's phases).
    let phase = |p: pb::Phase| fx.renew(pb::RenewClaimRequest { task: t.id.clone(), claim_token: c.token, phase: p as i32, ..Default::default() });
    assert_eq!(phase(pb::Phase::InReview).expect("in review").state, State::InReview as i32);
    assert_eq!(phase(pb::Phase::Active).expect("active").state, State::Active as i32);
    let block = pb::BlockTaskRequest { task: t.id.clone(), claim_token: c.token, ask: Some(draft("ask", "which one?")), ..Default::default() };
    assert_eq!(fx.block(block).expect("block").task.and_then(|t| t.task).map(|t| t.state), Some(State::InputRequired as i32));
    let f = assert_fails(phase(pb::Phase::InReview), "wrong-state", "");
    assert_eq!(f.error.state.as_deref(), Some("input_required"));
    let back = fx.unblock(&t.id, c.token).expect("unblock").task.and_then(|t| t.task).expect("task");
    assert_eq!(state_of(&back), State::Active, "back to the state before the block");
}

/// board.md §5.3, §7.1: an `answer` to the ask that set a task `input_required` returns it to its earlier state in
/// the same write.
#[test]
fn an_answer_to_the_blocking_ask_unblocks() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.new_task("dev", "t", &[]);
    let c = fx.hold(&t.id);
    let r = fx
        .block(pb::BlockTaskRequest { task: t.id.clone(), claim_token: c.token, ask: Some(draft("ask", "A or B?")), ..Default::default() })
        .expect("block");
    let ask = r.ask.expect("the ask");
    assert_eq!(ask.thread, t.id, "in the task's thread");
    assert!(ask.to.iter().any(|a| same_actor(a, &me.actor())), "addressed to the owner unless `to` is set: {ask:?}");
    let blocked = me.task(&t.id);
    assert_eq!(state_of(&blocked), State::InputRequired);
    assert_eq!(blocked.state_before_block, State::Claimed as i32);
    let answer = me.reply(&ask.id, draft("answer", "B")).expect("answer");
    let after = me.task(&t.id);
    assert_eq!(state_of(&after), State::Claimed);
    assert_eq!(me.root(&t.id).revision, header(&answer.header).revision, "in the answer's write");
}

/// board.md §5.3: terminal tasks are immutable: state, fields, labels and blocking edges into them fail `terminal`
/// naming the state; replies, reactions and annotation edges are still allowed.
#[test]
fn terminal_tasks_are_immutable() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let t = me.new_task("dev", "t", &[]);
    me.complete(&t.id, None).expect("complete");
    let other = me.new_task("dev", "other", &[]);
    let checks: Vec<(&str, Result<(), Fail>)> = vec![
        ("complete", me.complete(&t.id, None).map(drop)),
        ("fail", me.fail_task(&t.id, None).map(drop)),
        ("cancel", me.cancel(&t.id).map(drop)),
        ("assign", me.assign(pb::AssignTaskRequest { task: t.id.clone(), max_attempts: Some(9), ..Default::default() }).map(drop)),
        ("label", me.label(pb::LabelRequest { item: t.id.clone(), set: [("a".to_string(), "1".to_string())].into(), ..Default::default() }).map(drop)),
        ("edit", me.edit(pb::EditRequest { item: t.id.clone(), text: Some("changed".into()), ..Default::default() }).map(drop)),
        ("a blocking edge into it", me.link(&other.id, &t.id, "blocks").map(drop)),
    ];
    for (what, r) in checks {
        let f = assert_fails(r, "terminal", "");
        assert_eq!(f.error.state.as_deref(), Some("done"), "{what}: {f:?}");
    }
    assert_fails(me.claim(&t.id, None), "not-claimable", "terminal");
    assert!(me.answer(&t.id, "a reply").thread == t.id);
    assert!(me.react(&t.id, "+1", false).is_ok());
    assert!(me.link(&t.id, &other.id, "supersedes").is_ok(), "a follow-up's edge");
    assert!(me.link(&other.id, &t.id, "related").is_ok(), "an annotation edge into it");
    assert_eq!(state_of(&me.task(&t.id)), State::Done);
}

/// board.md §5.1, §6.1: a pinned task (`for`, `pinned` on the wire) may be claimed by that actor only; others get
/// `not-claimable` reason `pinned` and do not see it in `ReadyTasks`.
#[test]
fn a_pinned_task_is_claimed_by_its_actor_only() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let t = me.create_task("dev", pb::TaskDraft { pinned: Some(fx.actor()), ..task_draft("for fx") }).expect("create").task.expect("task");
    assert!(ids(&gx.ready_tasks("dev")).is_empty(), "not ready for gx");
    assert_eq!(ids(&fx.ready_tasks("dev")), vec![t.id.clone()]);
    assert_fails(gx.claim(&t.id, None), "not-claimable", "pinned");
    let any = pb::ClaimTaskRequest { which: Some(pb::claim_task_request::Which::ReadyIn("dev".into())), ..Default::default() };
    assert_fails(gx.claim_req(any), "not-claimable", "none-ready");
    assert!(fx.claim(&t.id, None).is_ok());
}

/// board.md §5.4: `ReadyTasks` is oldest ready first (by when it became ready, not when it was made), with a channel
/// prefix and labels.
#[test]
fn ready_tasks_oldest_ready_first() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let x = me.new_task("dev/a", "x", &[]);
    let first = me.new_task("dev/a", "first", &[]);
    let late = me.new_task("dev/a", "made early, ready late", &[&x.id]);
    let mid = me
        .create_task("dev/b", pb::TaskDraft { labels: [("area".to_string(), "ui".to_string())].into(), ..task_draft("mid") })
        .expect("create")
        .task
        .expect("task");
    me.new_task("ops", "elsewhere", &[]);
    me.cancel(&x.id).expect("cancel x");
    me.unlink(&x.id, &late.id, "blocks").expect("unlink: late is ready now");
    assert_eq!(ids(&me.ready_tasks("dev/")), vec![first.id.clone(), mid.id.clone(), late.id.clone()]);
    assert_eq!(ids(&me.ready_tasks("dev/a")), vec![first.id.clone(), late.id.clone()]);
    let req = pb::ReadyTasksRequest { channel: "dev/".into(), labels: vec!["area=ui".into()], limit: None };
    assert_eq!(ids(&me.ok("ReadyTasks", |mut c| async move { c.ready_tasks(req).await }).tasks), vec![mid.id.clone()]);
    let req = pb::ReadyTasksRequest { channel: "".into(), labels: vec!["area".into()], limit: None };
    assert_eq!(ids(&me.ok("ReadyTasks", |mut c| async move { c.ready_tasks(req).await }).tasks), vec![mid.id.clone()], "`key` matches any value");
}

/// board.md §5.5: a plan creates its tasks and edges in one write, maps each key to its task's id, and may name
/// existing items by id.
#[test]
fn a_plan_appears_whole() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let existing = me.new_task("dev", "existing", &[]);
    let cursor = me.now().cursor;
    let r = me
        .plan(plan(
            "dev",
            vec![planned("a", &[], None), planned("b", &["a"], None), planned("c", &["b", &existing.id], None), planned("d", &[], Some("c"))],
            vec![edge("a", "d", "related")],
        ))
        .expect("plan");
    assert_eq!(r.ids.len(), 4);
    assert_eq!(r.tasks.len(), 4);
    let id = |k: &str| r.ids.get(k).cloned().unwrap_or_else(|| panic!("key {k}: {:?}", r.ids));
    let events = me.events_after(&cursor);
    let revs: std::collections::BTreeSet<i64> = events.iter().map(|e| e.revision).collect();
    assert_eq!(revs.len(), 1, "one write: {:?}", types_of(&events));
    assert!(me.task(&id("a")).ready);
    for k in ["b", "c", "d"] {
        assert!(!me.task(&id(k)).ready, "{k} waits");
    }
    me.complete(&id("a"), None).expect("a");
    me.complete(&id("b"), None).expect("b");
    assert!(!me.task(&id("c")).ready, "c also waits on the existing task");
    let r = me.complete(&existing.id, None).expect("existing");
    assert!(r.readied.contains(&id("c")) && r.readied.contains(&id("d")), "c, and d whose parent c is ready: {:?}", r.readied);
}

/// board.md §5.5: a plan is cycle-checked as a whole, with the board's existing edges, and a plan that fails creates
/// nothing.
#[test]
fn a_plan_with_a_cycle_or_an_unknown_item_creates_nothing() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let x = me.new_task("dev", "x", &[]);
    let y = me.new_task("dev", "y", &[&x.id]);
    let before = me.now();
    assert_fails(me.plan(plan("dev", vec![planned("a", &["b"], None), planned("b", &["a"], None)], vec![])), "cycle", "");
    // With the board's edges: x blocks y; the plan has p need y and p block x.
    assert_fails(me.plan(plan("dev", vec![planned("p", &[&y.id], None)], vec![edge("p", &x.id, "blocks")])), "cycle", "");
    assert_fails(me.plan(plan("dev", vec![planned("a", &["no-such-item"], None)], vec![])), "not-found", "");
    assert_fails(me.plan(plan("dev", vec![planned("a", &[], None)], vec![edge("a", "zz", "blocks")])), "not-found", "");
    assert!(me.events_after(&before.cursor).is_empty(), "nothing created");
    assert_eq!(me.list_tasks(pb::ListTasksRequest::default()).expect("ListTasks").tasks.len(), 2);
}

/// board.md §5.5: at most 100 tasks per plan locally (the limit `Open` reports).
#[test]
fn a_plan_has_at_most_the_limit_of_tasks() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let limit = match me.limits().tasks_per_plan {
        0 => 100,
        n => n as usize,
    };
    assert_eq!(limit, 100, "locally 100 (§5.5)");
    let tasks = |n: usize| (0..n).map(|i| planned(&format!("t{i}"), &[], None)).collect::<Vec<_>>();
    assert!(me.plan(plan("dev", tasks(limit), vec![])).is_ok());
    assert_fails(me.plan(plan("big", tasks(limit + 1), vec![])), "invalid", "too-large");
}

/// board.md §5.3, §8.2: every transition appends `task.state` with the old state and the reason, and updates
/// `mascc.task` in the same write.
#[test]
fn every_transition_appends_task_state() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.new_task("dev", "t", &[]);
    let cursor = me.now().cursor;
    let c = fx.hold(&t.id);
    fx.complete(&t.id, Some(c.token)).expect("complete");
    let events = me.events_after(&cursor);
    let states: Vec<&pb::TaskStateChange> = events
        .iter()
        .filter_map(|e| match &e.body {
            Some(pb::event::Body::TaskState(s)) if e.r#type == ev::TASK_STATE => Some(s),
            _ => None,
        })
        .collect();
    let pairs: Vec<(i32, i32)> = states.iter().map(|s| (s.old_state, s.task.as_ref().and_then(|t| t.task.as_ref()).map(|t| t.state).unwrap_or(0))).collect();
    assert_eq!(pairs, vec![(State::Open as i32, State::Claimed as i32), (State::Claimed as i32, State::Done as i32)], "{:?}", types_of(&events));
    for s in &states {
        let item = s.task.as_ref().expect("the task");
        let word = state_word(state_of(item.task.as_ref().expect("task")));
        assert_eq!(item.labels.get("mascc.task").map(String::as_str), Some(word), "the label in the same write");
    }
    let taken = events.iter().find(|e| e.r#type == ev::CLAIM_TAKEN).expect("claim.taken");
    let claimed = events.iter().find(|e| e.r#type == ev::TASK_STATE).expect("task.state");
    assert_eq!(taken.revision, claimed.revision, "the claim and its transition: one write");
}

/// board.md §5.3, §6.5: the owner settles a task someone holds without a token, which ends that claim: the holder's
/// next write fails `claim-lost` reason `settled`.
#[test]
fn the_owner_settling_ends_the_claim() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.new_task("dev", "t", &[]);
    let c = fx.hold(&t.id);
    let done = me.complete(&t.id, None).expect("the owner completes").task.and_then(|t| t.task).expect("task");
    assert_eq!(state_of(&done), State::Done);
    assert!(done.holder.is_none() && done.claim.is_none(), "the claim ended: {done:?}");
    assert_fails(fx.renew(pb::RenewClaimRequest { task: t.id.clone(), claim_token: c.token, ..Default::default() }), "claim-lost", "settled");
    assert_fails(fx.complete(&t.id, Some(c.token)), "claim-lost", "settled");
}

/// board.md §5.3: `AssignTask` changes the owner, the pinned actor and the attempts cap, leaves the state, and
/// appends `task.assigned`.
#[test]
fn assign_changes_owner_pin_and_cap() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let t = me.new_task("dev", "t", &[]);
    let cursor = me.now().cursor;
    let r = me
        .assign(pb::AssignTaskRequest { task: t.id.clone(), owner: Some(fx.actor()), pinned: Some(fx.actor()), max_attempts: Some(7), ..Default::default() })
        .expect("assign");
    let task = r.task.and_then(|t| t.task).expect("task");
    assert!(same_actor(task.owner.as_ref().expect("owner"), &fx.actor()));
    assert!(same_actor(task.pinned.as_ref().expect("pinned"), &fx.actor()));
    assert_eq!(task.max_attempts, 7);
    assert_eq!(state_of(&task), State::Open, "unchanged");
    assert!(types_of(&me.events_after(&cursor)).contains(&ev::TASK_ASSIGNED.to_string()));
    let r = me.assign(pb::AssignTaskRequest { task: t.id.clone(), unpin: true, ..Default::default() }).expect("unpin");
    assert!(r.task.and_then(|t| t.task).expect("task").pinned.is_none());
}

/// board.md §5.1 (`ListTasks`): tasks by state, channel prefix, owner and holder.
#[test]
fn list_tasks_filters() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let a = me.new_task("dev/x", "a", &[]);
    let bb = fx.new_task("dev/y", "b", &[]);
    let c = me.new_task("ops", "c", &[]);
    fx.hold(&a.id);
    me.cancel(&c.id).expect("cancel");
    let list = |req: pb::ListTasksRequest| {
        let mut v = ids(&me.list_tasks(req).expect("ListTasks").tasks);
        v.sort();
        v
    };
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    assert_eq!(list(pb::ListTasksRequest { channel: "dev/".into(), ..Default::default() }), sorted(vec![a.id.clone(), bb.id.clone()]));
    assert_eq!(list(pb::ListTasksRequest { states: vec![State::Canceled as i32], ..Default::default() }), vec![c.id.clone()]);
    assert_eq!(list(pb::ListTasksRequest { owner: Some(fx.name()), ..Default::default() }), vec![bb.id.clone()]);
    assert_eq!(list(pb::ListTasksRequest { holder: Some(fx.name()), ..Default::default() }), vec![a.id.clone()]);
}
