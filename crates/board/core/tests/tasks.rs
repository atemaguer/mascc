//! Tasks, edges, readiness, plans and claims (spec/board.md §2.5, §5, §6), each rule one test function, run on both
//! kernel backends (SQLite and in-memory) with a manual clock: leases expire when a test moves the clock.

use mascc_board::*;
use mascc_kernel::{LeaseBounds, ManualClock, StoreConfig};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const START: i64 = 1_800_000_000_000;

struct Fx {
    board: Board,
    clock: Arc<ManualClock>,
    /// What must live as long as the board: its temporary directory, or its Postgres schema. Declared after it.
    _guard: Option<Box<dyn std::any::Any>>,
}

fn store_config(clock: &Arc<ManualClock>) -> StoreConfig {
    // The kernel's own bounds are wider than the board's, so the board's decide.
    StoreConfig { clock: clock.clone(), lease: LeaseBounds { min: Duration::from_millis(1), max: Duration::from_secs(24 * 3600), default: Duration::from_secs(60) } }
}

fn sqlite(config: BoardConfig) -> Fx {
    let clock = Arc::new(ManualClock::new(START));
    let dir = tempfile::tempdir().unwrap();
    let board = Board::open_sqlite_with(&dir.path().join("board.db"), config, store_config(&clock)).unwrap();
    Fx { board, clock, _guard: Some(Box::new(dir)) }
}

fn memory(config: BoardConfig) -> Fx {
    let clock = Arc::new(ManualClock::new(START));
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
    let clock = Arc::new(ManualClock::new(START));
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
    tasks_have_every_field_and_keep_their_labels,
    transitions_follow_the_table,
    terminal_tasks_are_immutable,
    edges_refuse_cycles_and_fail_closed,
    ready_follows_prerequisites_and_parents,
    a_failed_prerequisite_tells_the_dependents_owner,
    plans_appear_whole_or_not_at_all,
    a_plan_with_dependencies_runs_to_done,
    owner_delegate_pinning_and_assign,
    duplicate_claims_have_one_winner,
    claim_retries_and_claimability,
    claim_waits_for_a_ready_task,
    fencing_tokens_and_claim_lost_reasons,
    heartbeats_carry_progress_up_and_take_no_revision,
    leases_are_clamped_and_claims_capped,
    a_dead_workers_task_reopens_with_its_thread_and_progress,
    a_stalled_workers_late_write_is_refused,
    the_attempts_cap_fails_the_task_and_tells_the_owner,
    cancellation_reaches_the_holder,
    run_settles_by_outcome,
    run_hands_in_on_success,
    run_stops_on_a_lost_claim,
    the_reaper_thread_expires_claims,
    grants_decide_who_creates_claims_and_assigns,
    claims_wake_the_claimant_and_a_lost_claim_its_holder,
    reassigning_a_claimed_task_ends_its_claim,
    only_an_answer_to_the_blocking_ask_unblocks,
    an_observer_renews_moves_and_settles_from_observed_work,
);

fn ada() -> Caller {
    Caller::person("ada")
}
fn bob() -> Caller {
    Caller::person("bob")
}
fn fx() -> Caller {
    Caller::agent(&Principal::person("ada").unwrap(), "fx")
}
fn gx() -> Caller {
    Caller::agent(&Principal::person("ada").unwrap(), "gx")
}
fn none() -> WriteOptions {
    WriteOptions::default()
}
fn quick() -> WaitOptions {
    WaitOptions { limit: 1000, timeout: Duration::from_millis(50) }
}
fn new(b: &Board, who: &Caller, ch: &str, title: &str) -> Item {
    b.create_task(who, ch, &TaskDraft::new(title), &none()).unwrap().0.task
}
fn needing(b: &Board, ch: &str, title: &str, needs: &[&str]) -> Item {
    b.create_task(&ada(), ch, &TaskDraft { needs: needs.iter().map(|s| s.to_string()).collect(), ..TaskDraft::new(title) }, &none()).unwrap().0.task
}
fn claim(b: &Board, who: &Caller, id: &str) -> Claimed {
    b.claim_task(who, &ClaimRequest::task(id), &none()).unwrap().0
}
fn get(b: &Board, id: &str) -> Item {
    b.task(&ada(), id).unwrap().0
}
fn t(i: &Item) -> &Task {
    i.task.as_ref().unwrap()
}
fn state(b: &Board, id: &str) -> TaskState {
    t(&get(b, id)).state
}
fn head(b: &Board) -> u64 {
    b.store().head(b.tenant()).unwrap()
}
fn cursor(b: &Board) -> String {
    b.whoami(&ada()).unwrap().2.cursor.to_string()
}
fn since(b: &Board, c: &str) -> Vec<Event> {
    b.wait(&ada(), Some(c), &Filter::default(), &quick()).unwrap().events
}
fn kinds(es: &[Event]) -> Vec<String> {
    es.iter().map(|e| e.event_type.trim_start_matches("mascc.board.").trim_end_matches(".v1").to_string()).collect()
}
fn done(r: &str) -> TaskResult {
    TaskResult { text: r.to_string(), ..Default::default() }
}
fn complete(b: &Board, who: &Caller, id: &str, token: Option<u64>) -> Settled {
    b.complete_task(who, id, token, &done("ok"), None).unwrap().0
}
fn lost(e: BoardError) -> String {
    assert_eq!(e.code, Code::ClaimLost, "{e}");
    e.reason.unwrap()
}
fn thread(b: &Board, id: &str) -> Vec<Item> {
    b.read(&ada(), &ReadRequest::thread(id)).unwrap().items
}

fn tasks_have_every_field_and_keep_their_labels(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let c = cursor(b);
    let d = TaskDraft {
        text: "the parser for **v2**".into(),
        labels: [("area".to_string(), "parser".to_string())].into(),
        refs: vec![Ref::new("file", "src/parse.rs")],
        pinned: Some(fx().actor()),
        acceptance: Some(Acceptance { text: "all tests pass".into(), command: Some("cargo test".into()) }),
        scope: vec!["src/parse.rs".into(), "parse::Parser".into()],
        max_attempts: Some(5),
        ..TaskDraft::new("Write the parser")
    };
    let (created, h) = b.create_task(&fx(), "dev", &d, &none()).unwrap();
    let i = created.task;
    assert_eq!((i.kind.as_str(), i.message_kind.as_deref(), i.is_root(), i.tier), ("task", None, true, Tier::Agent));
    assert_eq!(i.revision, h.revision);
    let task = t(&i);
    assert_eq!(task.state, TaskState::Open);
    assert!(task.ready, "no prerequisites: ready at once");
    assert_eq!(task.owner, Some(fx().actor()), "the owner is the creator unless set");
    assert_eq!(task.pinned, Some(fx().actor()));
    assert_eq!(task.acceptance.as_ref().unwrap().command.as_deref(), Some("cargo test"));
    assert_eq!(task.scope.len(), 2);
    assert_eq!((task.attempts, task.max_attempts), (0, 5));
    assert_eq!((task.holder.as_ref(), task.result.as_ref(), task.progress.as_ref()), (None, None, None));
    assert_eq!(i.labels.get(LABEL_TASK).map(String::as_str), Some("ready"));
    assert_eq!(i.labels.get("area").map(String::as_str), Some("parser"));
    let es = since(b, &c);
    assert_eq!(kinds(&es), ["channel.created", "item.posted", "task.ready"]);
    assert!(es.iter().all(|e| e.revision == h.revision), "one write");
    assert_eq!(new(b, &ada(), "dev", "x").task.unwrap().max_attempts, 3, "the default attempts cap");
    // The reserved labels are the board's.
    let bad = TaskDraft { labels: [("mascc.task".to_string(), "done".to_string())].into(), ..TaskDraft::new("cheat") };
    assert!(b.create_task(&ada(), "dev", &bad, &none()).unwrap_err().is(Code::Invalid, "reserved-label"));
    let e = b.label(&ada(), &i.id, &LabelChange { set: [("mascc.holder".to_string(), "me".to_string())].into(), ..Default::default() }, &none()).unwrap_err();
    assert!(e.is(Code::Invalid, "reserved-label"));
    // Client labels still work on a task, and one filter finds tasks by state.
    b.label(&ada(), &i.id, &LabelChange { set: [("prio".to_string(), "high".to_string())].into(), ..Default::default() }, &none()).unwrap();
    let (found, _, _) = b.list_tasks(&ada(), &TaskQuery { labels: vec!["mascc.task=ready".into(), "prio=high".into()], ..Default::default() }).unwrap();
    assert_eq!(found.iter().map(|x| x.id.clone()).collect::<Vec<_>>(), std::slice::from_ref(&i.id));
    // The core's reads see the task too; a task cannot be deleted.
    assert_eq!(b.get(&ada(), &i.id).unwrap().0.task.unwrap().state, TaskState::Open);
    assert!(b.delete(&fx(), &i.id, &none()).unwrap_err().code == Code::WrongState);
    let (threads, _) = b.threads(&ada(), "dev", 10).unwrap();
    assert!(threads.iter().any(|th| th.root.id == i.id && th.task_state == Some(TaskState::Open)));
    // Too large.
    assert!(b.create_task(&ada(), "dev", &TaskDraft::new("t".repeat(257)), &none()).unwrap_err().is(Code::Invalid, "too-large"));
    let labels: BTreeMap<String, String> = (0..31).map(|n| (format!("k{n}"), "v".to_string())).collect();
    assert!(b.create_task(&ada(), "dev", &TaskDraft { labels, ..TaskDraft::new("x") }, &none()).unwrap_err().is(Code::Invalid, "too-large"));
    assert!(b.create_task(&ada(), "Dev", &TaskDraft::new("x"), &none()).unwrap_err().is(Code::Invalid, "channel"));
    // Idempotent creation.
    let o = WriteOptions::idempotent("t-1");
    let (a1, h1) = b.create_task(&ada(), "dev", &TaskDraft::new("once"), &o).unwrap();
    let (a2, h2) = b.create_task(&ada(), "dev", &TaskDraft::new("once"), &o).unwrap();
    assert_eq!((a1.task.id.clone(), h2.replayed, h1.replayed), (a2.task.id, true, false));
    assert!(b.create_task(&ada(), "dev", &TaskDraft::new("other"), &o).unwrap_err().is(Code::Conflict, "idempotency-key-reused"));
}

fn transitions_follow_the_table(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "work");
    let c = cursor(b);
    let cl = claim(b, &fx(), &i.id);
    assert_eq!(t(&cl.task).state, TaskState::Claimed);
    assert_eq!(t(&cl.task).holder, Some(fx().actor()));
    assert_eq!(cl.task.labels.get(LABEL_HOLDER).map(String::as_str), Some("fx via ada"));
    assert_eq!(cl.task.labels.get(LABEL_TASK).map(String::as_str), Some("claimed"));
    assert_eq!(t(&cl.task).attempts, 1);
    let es = since(b, &c);
    assert!(kinds(&es).starts_with(&["claim.taken".to_string()]), "{:?}", kinds(&es));
    let st = es.iter().find(|e| e.event_type == "mascc.board.task.state.v1").unwrap();
    assert_eq!((st.data["old_state"].as_str(), st.data["reason"].as_str()), (Some("open"), Some("claimed")));
    assert_eq!(st.actor, Some(fx().actor()), "task and claim events are about the holder");
    let tk = cl.claim.token;
    let phase = |p| b.renew_claim(&fx(), &i.id, tk, &Renew { phase: Some(p), ..Default::default() });
    assert_eq!(phase(TaskState::Active).unwrap().0.state, TaskState::Active);
    assert_eq!(phase(TaskState::InReview).unwrap().0.state, TaskState::InReview);
    assert_eq!(phase(TaskState::Active).unwrap().0.state, TaskState::Active, "in_review back to active");
    assert!(phase(TaskState::Done).unwrap_err().is(Code::Invalid, "field"), "a phase is active or in_review");
    // Block with an ask; the answer returns the task to where it was.
    let (bl, _) = b.block_task(&fx(), &i.id, tk, Some(&AskDraft::new("which format?")), None, &none()).unwrap();
    assert_eq!(t(&bl.task).state, TaskState::InputRequired);
    assert_eq!(t(&bl.task).state_before_block, Some(TaskState::Active));
    let ask = bl.ask.unwrap();
    assert_eq!((ask.message_kind, ask.thread.as_str(), ask.to.clone()), (Some("ask".to_string()), i.id.as_str(), vec![ada().actor()]), "to the owner");
    assert!(phase(TaskState::Active).unwrap_err().code == Code::WrongState, "not while input_required");
    assert!(b.block_task(&fx(), &i.id, tk, None, None, &none()).unwrap_err().code == Code::WrongState);
    let c2 = cursor(b);
    b.reply(&ada(), &Reply { message_kind: "answer".into(), ..Reply::new(&ask.id, "JSON") }, &none()).unwrap();
    assert_eq!(state(b, &i.id), TaskState::Active);
    let w = b.wait(&ada(), Some(&c2), &Filter { task_states: vec![TaskState::Active], ..Default::default() }, &quick()).unwrap();
    assert_eq!(w.events.len(), 1, "Wait for a state sees the unblock");
    assert_eq!(w.events[0].data["reason"].as_str(), Some("answered"));
    // An answer to another ask does not unblock it; UnblockTask does.
    let blk = b.block_task(&fx(), &i.id, tk, Some(&AskDraft::new("stuck")), None, &none()).unwrap().0;
    assert_eq!(blk.ask.unwrap().message_kind.as_deref(), Some("ask"));
    let other = b.reply(&fx(), &Reply { message_kind: "ask".into(), ..Reply::new(&i.id, "unrelated?") }, &none()).unwrap().0.item;
    b.reply(&ada(), &Reply { message_kind: "answer".into(), ..Reply::new(&other.id, "no") }, &none()).unwrap();
    assert_eq!(state(b, &i.id), TaskState::InputRequired);
    assert_eq!(t(&b.unblock_task(&fx(), &i.id, tk).unwrap().0).state, TaskState::Active);
    assert!(b.unblock_task(&fx(), &i.id, tk).unwrap_err().code == Code::WrongState);
    for k in ["note", "blocker"] {
        let bad = AskDraft { message_kind: Some(k.into()), ..AskDraft::new("x") };
        assert!(b.block_task(&fx(), &i.id, tk, Some(&bad), None, &none()).unwrap_err().is(Code::Invalid, "kind"), "{k}");
    }
    // Release: open again, ready; then a new claim, and done by the holder.
    let (r, _) = b.release_claim(&fx(), &i.id, tk, Some("half done: see thread")).unwrap();
    assert_eq!((t(&r).state, t(&r).ready, t(&r).holder.clone()), (TaskState::Open, true, None));
    assert_eq!(t(&r).progress.as_deref(), Some("half done: see thread"));
    assert_eq!(t(&r).state_reason.as_deref(), Some("released"));
    assert!(!r.labels.contains_key(LABEL_HOLDER));
    let cl2 = claim(b, &gx(), &i.id);
    assert_eq!(cl2.claim.progress.as_deref(), Some("half done: see thread"), "the next holder starts from the progress");
    let s = complete(b, &gx(), &i.id, Some(cl2.claim.token));
    assert_eq!((t(&s.task).state, t(&s.task).verified.as_deref(), t(&s.task).holder.clone()), (TaskState::Done, Some("declared"), None));
    assert_eq!(t(&s.task).result.as_ref().unwrap().text, "ok");
    assert_eq!(s.task.labels.get(LABEL_TASK).map(String::as_str), Some("done"));
    // Owner settles an open task without a claim; a result too large is refused.
    let j = new(b, &ada(), "dev", "small");
    assert!(b.fail_task(&ada(), &j.id, None, &done(&"x".repeat(4097)), None).unwrap_err().is(Code::Invalid, "too-large"));
    assert!(b.fail_task(&ada(), &j.id, None, &done("no"), Some(1)).unwrap_err().is(Code::Conflict, "revision"));
    let s = b.fail_task(&ada(), &j.id, None, &done("no"), None).unwrap().0;
    assert_eq!((t(&s.task).state, t(&s.task).state_reason.as_deref()), (TaskState::Failed, Some("owner")));
}

fn terminal_tasks_are_immutable(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    let other = new(b, &ada(), "dev", "y");
    complete(b, &ada(), &i.id, None);
    let term = |e: BoardError| assert_eq!(e.code, Code::Terminal, "{e}");
    term(b.complete_task(&ada(), &i.id, None, &done("again"), None).unwrap_err());
    term(b.fail_task(&ada(), &i.id, None, &done("no"), None).unwrap_err());
    term(b.cancel_task(&ada(), &i.id, None, None).unwrap_err());
    term(b.assign_task(&ada(), &i.id, &AssignTask { max_attempts: Some(9), ..Default::default() }, None).unwrap_err());
    term(b.edit(&ada(), &i.id, &Edit { text: Some("new".into()), ..Default::default() }, &none()).unwrap_err());
    term(b.label(&ada(), &i.id, &LabelChange { set: [("a".to_string(), "b".to_string())].into(), ..Default::default() }, &none()).unwrap_err());
    term(b.link(&ada(), &other.id, &i.id, EdgeType::BLOCKS, None, &none()).unwrap_err());
    let e = b.claim_task(&fx(), &ClaimRequest::task(&i.id), &none()).unwrap_err();
    assert!(e.is(Code::NotClaimable, "terminal"));
    // Replies, reactions and annotation edges are still allowed; a follow-up is a new task with an edge.
    b.reply(&bob(), &Reply::new(&i.id, "nice"), &none()).unwrap();
    b.react(&bob(), &i.id, "+1", true).unwrap();
    let follow = new(b, &ada(), "dev", "follow-up");
    let ((e, existed), _) = b.link(&ada(), &follow.id, &i.id, EdgeType::SUPERSEDES, None, &none()).unwrap();
    assert!(!existed && !e.blocking);
    b.link(&ada(), &i.id, &follow.id, EdgeType::BLOCKS, None, &none()).unwrap();
    assert!(t(&get(b, &follow.id)).ready, "a done prerequisite does not block");
    assert_eq!(state(b, &i.id), TaskState::Done);
}

fn edges_refuse_cycles_and_fail_closed(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let a = new(b, &ada(), "dev", "a");
    let bb = new(b, &ada(), "dev", "b");
    let c = new(b, &ada(), "dev", "c");
    let cur = cursor(b);
    let ((e, existed), h) = b.link(&ada(), &a.id, &bb.id, EdgeType::BLOCKS, Some(serde_json::json!({"why": "api first"})), &none()).unwrap();
    assert!(!existed && e.blocking && e.edge_type == "blocks" && e.revision == h.revision);
    assert_eq!(e.author, ada().actor());
    assert!(!t(&get(b, &bb.id)).ready, "b waits on a");
    assert_eq!(get(b, &bb.id).labels.get(LABEL_TASK).map(String::as_str), Some("waiting"));
    assert_eq!(kinds(&since(b, &cur)), ["edge.added", "item.labeled"]);
    let again = b.link(&ada(), &a.id, &bb.id, EdgeType::BLOCKS, None, &none()).unwrap();
    assert!(again.0 .1, "the same edge again is a no-op");
    assert_eq!(again.1.revision, h.revision, "and takes no revision");
    b.link(&ada(), &bb.id, &c.id, EdgeType::PARENT, None, &none()).unwrap();
    // c → a closes a → b → c → a, across edge types.
    let e = b.link(&ada(), &c.id, &a.id, EdgeType::BLOCKS, None, &none()).unwrap_err();
    assert_eq!(e.code, Code::Cycle);
    assert_eq!(e.details.path, [c.id.clone(), a.id.clone(), bb.id.clone(), c.id.clone()]);
    assert!(b.link(&ada(), &a.id, &a.id, EdgeType::PARENT, None, &none()).unwrap_err().code == Code::Cycle);
    // Annotations are not cycle-checked and do not block; an unknown type is an annotation.
    b.link(&ada(), &c.id, &a.id, EdgeType::RELATED, None, &none()).unwrap();
    let ((x, _), _) = b.link(&ada(), &c.id, &a.id, "mentions", None, &none()).unwrap();
    assert!(!x.blocking);
    assert!(t(&get(b, &a.id)).ready);
    assert!(b.link(&ada(), &c.id, &a.id, "Bad Type", None, &none()).unwrap_err().is(Code::Invalid, "field"));
    // An unknown item is not-found; an item the board cannot resolve (another board) blocks: fails closed.
    assert!(b.link(&ada(), "nope", &a.id, EdgeType::BLOCKS, None, &none()).unwrap_err().is(Code::NotFound, "item"));
    b.link(&ada(), "mascc://local/local/other#01ABC", &a.id, EdgeType::BLOCKS, None, &none()).unwrap();
    assert!(!t(&get(b, &a.id)).ready, "an unresolvable prerequisite blocks");
    // A message as a `blocks` prerequisite blocks for ever (it is never done); as a parent it never waits.
    let m = b.post(&ada(), &Post::new("dev", "a message"), &none()).unwrap().0.item;
    let d = new(b, &ada(), "dev", "d");
    b.link(&ada(), &m.id, &d.id, EdgeType::PARENT, None, &none()).unwrap();
    assert!(t(&get(b, &d.id)).ready);
    b.link(&ada(), &m.id, &d.id, EdgeType::BLOCKS, None, &none()).unwrap();
    assert!(!t(&get(b, &d.id)).ready);
    // Unlink readies; by id or by ends.
    let (u, _) = b.unlink(&ada(), &UnlinkBy::Ends { from_item: m.id.clone(), to_item: d.id.clone(), edge_type: "blocks".into() }).unwrap();
    assert_eq!(u.readied, std::slice::from_ref(&d.id));
    let (into, _, _) = b.edges(&ada(), &a.id).unwrap();
    let ext = into.iter().find(|e| e.from_item.starts_with("mascc://")).unwrap().clone();
    let (u, _) = b.unlink(&ada(), &UnlinkBy::Id(ext.id.clone())).unwrap();
    assert_eq!(u.readied, std::slice::from_ref(&a.id));
    assert!(b.unlink(&ada(), &UnlinkBy::Id(ext.id)).unwrap_err().code == Code::NotFound);
    let (_, out, _) = b.edges(&ada(), &a.id).unwrap();
    assert_eq!(out.len(), 1);
    assert!(b.link(&ada(), &a.id, "x|y", EdgeType::BLOCKS, None, &none()).unwrap_err().is(Code::Invalid, "field"));
}

fn ready_follows_prerequisites_and_parents(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let a = new(b, &ada(), "dev", "a");
    let c = new(b, &ada(), "dev/ui", "c (a parent)");
    let bb = needing(b, "dev", "b needs a", &[&a.id]);
    assert!(!t(&bb).ready);
    let d = b.create_task(&ada(), "dev/ui", &TaskDraft { parent: Some(c.id.clone()), ..TaskDraft::new("d, a child of c") }, &none()).unwrap().0.task;
    assert!(t(&d).ready, "a parent that is not waiting does not hold its child");
    // c waits on b: so its child waits too; when c stops waiting, d is ready again.
    b.link(&ada(), &bb.id, &c.id, EdgeType::BLOCKS, None, &none()).unwrap();
    assert!(!t(&get(b, &c.id)).ready && !t(&get(b, &d.id)).ready, "a waiting parent holds its child");
    let names = |v: Vec<Item>| v.into_iter().map(|i| i.title).collect::<Vec<_>>();
    assert_eq!(names(b.ready_tasks(&fx(), "", &[], 0).unwrap().0), ["a"]);
    let cur = cursor(b);
    let cl = claim(b, &fx(), &a.id);
    let s = complete(b, &fx(), &a.id, Some(cl.claim.token));
    assert_eq!(s.readied, std::slice::from_ref(&bb.id), "the write that settles a prerequisite readies its dependents");
    let ready_ev: Vec<Event> = since(b, &cur).into_iter().filter(|e| e.event_type == "mascc.board.task.ready.v1").collect();
    assert_eq!(ready_ev.len(), 1);
    assert_eq!(ready_ev[0].subject.as_deref(), Some(bb.id.as_str()));
    assert_eq!(ready_ev[0].revision, b.task(&ada(), &a.id).unwrap().0.revision, "in the same write");
    let cb = claim(b, &gx(), &bb.id);
    complete(b, &gx(), &bb.id, Some(cb.claim.token));
    assert!(t(&get(b, &c.id)).ready && t(&get(b, &d.id)).ready, "c is ready, so d is");
    // Oldest ready first, with filters; a claimed parent does not hold its child either.
    assert_eq!(names(b.ready_tasks(&fx(), "", &[], 0).unwrap().0), ["c (a parent)", "d, a child of c"]);
    assert_eq!(names(b.ready_tasks(&fx(), "dev/", &[], 0).unwrap().0).len(), 2);
    assert_eq!(names(b.ready_tasks(&fx(), "dev", &[], 0).unwrap().0).len(), 0, "exact channel");
    assert_eq!(names(b.ready_tasks(&fx(), "", &[], 1).unwrap().0).len(), 1);
    assert!(b.ready_tasks(&fx(), "", &["area".into()], 0).unwrap().0.is_empty());
    claim(b, &fx(), &c.id);
    assert!(t(&get(b, &d.id)).ready);
    // A ready task that gets a prerequisite is waiting again.
    let e = needing(b, "dev", "e", &[]);
    b.link(&ada(), &d.id, &e.id, EdgeType::BLOCKS, None, &none()).unwrap();
    assert_eq!(get(b, &e.id).labels.get(LABEL_TASK).map(String::as_str), Some("waiting"));
    assert!(b.create_task(&ada(), "dev", &TaskDraft { needs: vec!["nope".into()], ..TaskDraft::new("x") }, &none()).unwrap_err().is(Code::NotFound, "item"));
}

fn a_failed_prerequisite_tells_the_dependents_owner(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let a = new(b, &ada(), "dev", "a");
    let dep = b.create_task(&bob(), "dev", &TaskDraft { needs: vec![a.id.clone()], ..TaskDraft::new("bob's") }, &none()).unwrap().0.task;
    let cl = claim(b, &fx(), &a.id);
    let s = b.fail_task(&fx(), &a.id, Some(cl.claim.token), &done("cannot"), None).unwrap().0;
    assert!(s.readied.is_empty(), "a failed prerequisite readies nothing");
    assert!(!t(&get(b, &dep.id)).ready);
    let items = thread(b, &dep.id);
    let blocker = items.last().unwrap();
    assert_eq!((blocker.message_kind.as_deref(), blocker.tier), (Some("note"), Tier::Observed));
    assert_eq!(blocker.to, [bob().actor()], "addressed to the dependent's owner");
    assert!(blocker.text.contains(&a.id) && blocker.text.contains("failed"));
    assert_eq!(blocker.refs, [Ref::item(a.id.clone())]);
    // The owner decides: unlink, and the task is ready.
    let (u, _) = b.unlink(&bob(), &UnlinkBy::Ends { from_item: a.id.clone(), to_item: dep.id.clone(), edge_type: "blocks".into() }).unwrap();
    assert_eq!(u.readied, std::slice::from_ref(&dep.id));
    // Canceled too.
    let x = new(b, &ada(), "dev", "x");
    let y = needing(b, "dev", "y", &[&x.id]);
    b.cancel_task(&ada(), &x.id, Some("not wanted"), None).unwrap();
    assert_eq!(thread(b, &y.id).last().unwrap().message_kind.as_deref(), Some("note"));
    // The owner is woken at once (reason `task`), the notice first.
    let w = b.inbox(&ada(), &InboxRequest::default()).unwrap().wakes;
    let n = thread(b, &y.id).last().unwrap().id.clone();
    assert!(w.iter().any(|w| w.reason == "task" && w.first_item == n && w.priority == 2), "{w:?}");
}

fn plans_appear_whole_or_not_at_all(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let existing = new(b, &ada(), "dev", "spec");
    let pt = |key: &str, d: TaskDraft| PlannedTask { key: key.into(), task: d };
    let plan = PlanRequest {
        channel: "dev/plan".into(),
        tasks: vec![
            pt("api", TaskDraft { needs: vec![existing.id.clone()], ..TaskDraft::new("API") }),
            pt("impl", TaskDraft { needs: vec!["api".into()], ..TaskDraft::new("implement") }),
            pt("docs", TaskDraft::new("docs")),
            pt("epic", TaskDraft::new("the epic")),
        ],
        edges: vec![
            PlannedEdge { from_item: "impl".into(), to_item: "docs".into(), edge_type: "blocks".into() },
            PlannedEdge { from_item: "epic".into(), to_item: "api".into(), edge_type: "parent".into() },
            PlannedEdge { from_item: "docs".into(), to_item: existing.id.clone(), edge_type: "related".into() },
        ],
    };
    let cur = cursor(b);
    let (p, h) = b.plan_tasks(&ada(), &plan, &WriteOptions::idempotent("plan-1")).unwrap();
    assert_eq!(p.ids.len(), 4);
    assert_eq!(p.tasks.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["API", "implement", "docs", "the epic"]);
    assert_eq!(p.edges.len(), 5);
    assert!(since(b, &cur).iter().all(|e| e.revision == h.revision), "one write");
    let ready: BTreeMap<String, bool> = p.tasks.iter().map(|i| (i.title.clone(), t(i).ready)).collect();
    assert_eq!(ready, [("API".to_string(), false), ("docs".into(), false), ("implement".into(), false), ("the epic".into(), true)].into());
    assert_eq!(b.plan_tasks(&ada(), &plan, &WriteOptions::idempotent("plan-1")).unwrap().0.ids, p.ids, "a retry is the same plan");
    // A cycle anywhere: nothing is created, not even the channel.
    let head0 = head(b);
    let bad = PlanRequest {
        channel: "dev/bad".into(),
        tasks: vec![pt("x", TaskDraft { needs: vec!["y".into()], ..TaskDraft::new("x") }), pt("y", TaskDraft::new("y"))],
        edges: vec![PlannedEdge { from_item: "x".into(), to_item: "y".into(), edge_type: "parent".into() }],
    };
    assert_eq!(b.plan_tasks(&ada(), &bad, &none()).unwrap_err().code, Code::Cycle);
    // Also with the board's existing edges.
    let into_existing = PlanRequest {
        channel: "dev/bad".into(),
        tasks: vec![pt("z", TaskDraft { needs: vec![p.ids["impl"].clone()], ..TaskDraft::new("z") })],
        edges: vec![PlannedEdge { from_item: "z".into(), to_item: existing.id.clone(), edge_type: "blocks".into() }],
    };
    assert_eq!(b.plan_tasks(&ada(), &into_existing, &none()).unwrap_err().code, Code::Cycle);
    let unknown = PlanRequest { channel: "dev/bad".into(), tasks: vec![pt("z", TaskDraft { needs: vec!["nope".into()], ..TaskDraft::new("z") })], edges: vec![] };
    assert_eq!(b.plan_tasks(&ada(), &unknown, &none()).unwrap_err().code, Code::NotFound);
    assert_eq!(head(b), head0, "no failed plan wrote anything");
    assert!(b.read(&ada(), &ReadRequest::channel("dev/bad")).unwrap_err().is(Code::NotFound, "channel"));
    let dup = PlanRequest { channel: "dev".into(), tasks: vec![pt("k", TaskDraft::new("1")), pt("k", TaskDraft::new("2"))], edges: vec![] };
    assert!(b.plan_tasks(&ada(), &dup, &none()).unwrap_err().is(Code::Invalid, "field"));
    let big = PlanRequest { channel: "dev".into(), tasks: (0..101).map(|n| pt(&format!("t{n}"), TaskDraft::new("t"))).collect(), edges: vec![] };
    assert!(b.plan_tasks(&ada(), &big, &none()).unwrap_err().is(Code::Invalid, "too-large"));
    let full = PlanRequest { channel: "dev/full".into(), tasks: (0..100).map(|n| pt(&format!("t{n}"), TaskDraft::new("t"))).collect(), edges: vec![] };
    assert_eq!(b.plan_tasks(&ada(), &full, &none()).unwrap().0.tasks.len(), 100);
    assert!(b.plan_tasks(&ada(), &PlanRequest { channel: "dev".into(), ..Default::default() }, &none()).unwrap_err().is(Code::Invalid, "field"));
}

fn a_plan_with_dependencies_runs_to_done(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let pt = |key: &str, needs: &[&str]| PlannedTask { key: key.into(), task: TaskDraft { needs: needs.iter().map(|s| s.to_string()).collect(), ..TaskDraft::new(key) } };
    let plan = PlanRequest {
        channel: "build".into(),
        tasks: vec![pt("lexer", &[]), pt("parser", &["lexer"]), pt("checker", &["parser"]), pt("docs", &[]), pt("release", &["checker", "docs"])],
        edges: vec![],
    };
    let (p, _) = b.plan_tasks(&ada(), &plan, &none()).unwrap();
    // Two workers take whatever is ready until nothing is left.
    let mut order = vec![];
    let workers = [fx(), gx()];
    for round in 0..20 {
        let w = &workers[round % 2];
        match b.claim_task(w, &ClaimRequest::ready_in("build"), &none()) {
            Ok((c, _)) => {
                order.push(c.task.title.clone());
                b.reply(w, &Reply { claim_token: Some(c.claim.token), ..Reply::new(&c.task.id, "done, see refs") }, &none()).unwrap();
                complete(b, w, &c.task.id, Some(c.claim.token));
            }
            Err(e) if e.is(Code::NotClaimable, "none-ready") => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(order, ["lexer", "docs", "parser", "checker", "release"], "oldest ready first, each after its prerequisites");
    let (all, _, _) = b.list_tasks(&ada(), &TaskQuery { channel: "build".into(), ..Default::default() }).unwrap();
    assert!(all.iter().all(|i| t(i).state == TaskState::Done), "the plan ran to done");
    assert_eq!(all.len(), p.ids.len());
    let (dn, _, _) = b.list_tasks(&ada(), &TaskQuery { states: vec![TaskState::Done], holder: None, owner: Some(ada().actor()), ..Default::default() }).unwrap();
    assert_eq!(dn.len(), 5);
    let (page, more, _) = b.list_tasks(&ada(), &TaskQuery { channel: "build".into(), limit: 2, ..Default::default() }).unwrap();
    assert!(more && page.len() == 2);
    let (rest, more, _) = b.list_tasks(&ada(), &TaskQuery { channel: "build".into(), before: Some(page[1].id.clone()), ..Default::default() }).unwrap();
    assert!(!more && rest.len() == 3);
}

fn owner_delegate_pinning_and_assign(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = b.create_task(&ada(), "dev", &TaskDraft { pinned: Some(gx().actor()), ..TaskDraft::new("for gx") }, &none()).unwrap().0.task;
    assert!(b.claim_task(&fx(), &ClaimRequest::task(&i.id), &none()).unwrap_err().is(Code::NotClaimable, "pinned"));
    assert!(b.ready_tasks(&fx(), "", &[], 0).unwrap().0.is_empty(), "not ready for fx");
    assert_eq!(b.ready_tasks(&gx(), "", &[], 0).unwrap().0.len(), 1);
    assert!(b.claim_task(&fx(), &ClaimRequest::ready_in("dev"), &none()).unwrap_err().is(Code::NotClaimable, "none-ready"));
    // Assign: the owner unpins and hands accountability to bob; bob is the owner now.
    let (a, _) = b.assign_task(&ada(), &i.id, &AssignTask { unpin: true, owner: Some(bob().actor()), ..Default::default() }, None).unwrap();
    assert_eq!((t(&a).pinned.clone(), t(&a).owner.clone()), (None, Some(bob().actor())));
    assert_eq!(t(&a).state, TaskState::Open, "assign leaves the state");
    let w = b.wait(&ada(), None, &Filter::default(), &quick()).unwrap();
    assert!(w.events.is_empty());
    assert!(b.assign_task(&fx(), &i.id, &AssignTask { max_attempts: Some(1), ..Default::default() }, None).is_ok(), "locally everyone has assign");
    // The holder (delegate) is not the owner; the owner settles a held task without a token, ending the claim.
    let cl = claim(b, &fx(), &i.id);
    assert_eq!((t(&cl.task).owner.clone(), t(&cl.task).holder.clone()), (Some(bob().actor()), Some(fx().actor())));
    let s = complete(b, &bob(), &i.id, None);
    assert_eq!(t(&s.task).state_reason.as_deref(), Some("owner"));
    assert_eq!(lost(b.renew_claim(&fx(), &i.id, cl.claim.token, &Renew::default()).unwrap_err()), "settled");
    assert!(b.assign_task(&ada(), &i.id, &AssignTask { pinned: Some(fx().actor()), unpin: true, ..Default::default() }, None).unwrap_err().is(Code::Invalid, "field"));
}

fn duplicate_claims_have_one_winner(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "contended");
    let wins = AtomicUsize::new(0);
    let claimed = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for n in 0..8 {
            let (b, wins, claimed, id) = (b.clone(), &wins, &claimed, i.id.clone());
            s.spawn(move || {
                let who = Caller::agent(&Principal::person("ada").unwrap(), &format!("w{n}"));
                match b.claim_task(&who, &ClaimRequest::task(&id), &WriteOptions::default()) {
                    Ok(_) => wins.fetch_add(1, Ordering::SeqCst),
                    Err(e) if e.is(Code::NotClaimable, "claimed") => {
                        assert!(e.details.holder.is_some(), "the error names the holder");
                        claimed.fetch_add(1, Ordering::SeqCst)
                    }
                    Err(e) => panic!("{e}"),
                };
            });
        }
    });
    assert_eq!((wins.load(Ordering::SeqCst), claimed.load(Ordering::SeqCst)), (1, 7), "exactly one winner");
    assert_eq!(t(&get(b, &i.id)).attempts, 1);
    // Of "any ready task" too: four tasks, eight claimants, four winners, each a different task.
    for n in 0..4 {
        new(b, &ada(), "pool", &format!("p{n}"));
    }
    let got = std::sync::Mutex::new(vec![]);
    std::thread::scope(|s| {
        for n in 0..8 {
            let (b, got) = (b.clone(), &got);
            s.spawn(move || {
                let who = Caller::agent(&Principal::person("ada").unwrap(), &format!("v{n}"));
                if let Ok((c, _)) = b.claim_task(&who, &ClaimRequest::ready_in("pool"), &WriteOptions::default()) {
                    got.lock().unwrap().push(c.task.id);
                }
            });
        }
    });
    let mut got = got.into_inner().unwrap();
    got.sort();
    got.dedup();
    assert_eq!(got.len(), 4);
}

fn claim_retries_and_claimability(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    let o = WriteOptions::idempotent("claim-x-1");
    let (c1, h1) = b.claim_task(&fx(), &ClaimRequest::task(&i.id), &o).unwrap();
    assert_eq!(c1.claim.token, h1.revision, "the token is the revision of the claim");
    f.clock.advance(Duration::from_secs(60));
    let (r, _) = b.renew_claim(&fx(), &i.id, c1.claim.token, &Renew::default()).unwrap();
    let (c2, h2) = b.claim_task(&fx(), &ClaimRequest::task(&i.id), &o).unwrap();
    assert!(h2.replayed);
    assert_eq!(c2.claim.token, c1.claim.token, "the same claim");
    assert_eq!(c2.claim.expires_at, r.claim.expires_at, "as it is now, after the renewal");
    assert!(b.claim_task(&fx(), &ClaimRequest::task(&i.id), &none()).unwrap_err().is(Code::NotClaimable, "claimed"), "a second claim without the key is refused, even by the holder");
    assert!(b.claim_task(&fx(), &ClaimRequest::ready_in("dev"), &o).unwrap_err().is(Code::Conflict, "idempotency-key-reused"));
    // What cannot be claimed.
    let m = b.post(&ada(), &Post::new("dev", "a message"), &none()).unwrap().0.item;
    assert!(b.claim_task(&fx(), &ClaimRequest::task(&m.id), &none()).unwrap_err().is(Code::NotFound, "task"));
    assert!(b.claim_task(&fx(), &ClaimRequest::task("01NOPE"), &none()).unwrap_err().is(Code::NotFound, "task"));
    let w = needing(b, "dev", "w", &[&i.id]);
    assert!(b.claim_task(&fx(), &ClaimRequest::task(&w.id), &none()).unwrap_err().is(Code::NotClaimable, "waiting"));
    assert!(b.claim_task(&fx(), &ClaimRequest::ready_in("dev"), &none()).unwrap_err().is(Code::NotClaimable, "none-ready"));
    // The brief is the task's own text, whatever the thread holds.
    let j = new(b, &ada(), "dev", "with a brief");
    b.reply(&ada(), &Reply { message_kind: "brief".into(), ..Reply::new(&j.id, "objective: X; prove with `make`") }, &none()).unwrap();
    let cj = claim(b, &gx(), &j.id);
    assert_eq!(cj.task.title.as_str(), "with a brief");
    let (m1, _) = b.meter(&ada()).unwrap();
    assert_eq!(m1.counters.get("claims_taken"), Some(&2));
}

fn claim_waits_for_a_ready_task(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let started = std::time::Instant::now();
    std::thread::scope(|s| {
        let waiter = s.spawn(|| b.claim_task(&fx(), &ClaimRequest::ready_in("jobs").wait_ms(20_000), &none()));
        std::thread::sleep(Duration::from_millis(100));
        new(b, &ada(), "jobs", "late");
        let (c, _) = waiter.join().unwrap().unwrap();
        assert_eq!(c.task.title, "late");
    });
    assert!(started.elapsed() < Duration::from_secs(15), "woken by task.ready, not by the timeout");
    let t0 = std::time::Instant::now();
    let e = b.claim_task(&fx(), &ClaimRequest::ready_in("jobs").wait_ms(200), &none()).unwrap_err();
    assert!(e.is(Code::NotClaimable, "none-ready"));
    assert!(t0.elapsed() >= Duration::from_millis(200));
}

fn fencing_tokens_and_claim_lost_reasons(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    let c1 = claim(b, &fx(), &i.id);
    // A token is not a capability: the holder's token in another's hands is `taken`.
    assert_eq!(lost(b.renew_claim(&gx(), &i.id, c1.claim.token, &Renew::default()).unwrap_err()), "taken");
    let e = b.complete_task(&gx(), &i.id, Some(c1.claim.token), &done("mine"), None).unwrap_err();
    assert_eq!(e.details.holder.as_deref(), Some("fx via ada"));
    assert_eq!(lost(b.renew_claim(&fx(), &i.id, c1.claim.token + 1000, &Renew::default()).unwrap_err()), "stale");
    // A reply into the task's thread with the token is fenced too.
    b.reply(&fx(), &Reply { claim_token: Some(c1.claim.token), ..Reply::new(&i.id, "progress") }, &none()).unwrap();
    assert_eq!(lost(b.reply(&gx(), &Reply { claim_token: Some(c1.claim.token), ..Reply::new(&i.id, "me too") }, &none()).unwrap_err()), "taken");
    b.release_claim(&fx(), &i.id, c1.claim.token, None).unwrap();
    let c2 = claim(b, &gx(), &i.id);
    assert!(c2.claim.token > c1.claim.token, "tokens only grow");
    let h = head(b);
    for e in [
        b.renew_claim(&fx(), &i.id, c1.claim.token, &Renew { progress: Some("stale".into()), ..Default::default() }).unwrap_err(),
        b.complete_task(&fx(), &i.id, Some(c1.claim.token), &done("late"), None).unwrap_err(),
        b.release_claim(&fx(), &i.id, c1.claim.token, None).unwrap_err(),
        b.reply(&fx(), &Reply { claim_token: Some(c1.claim.token), ..Reply::new(&i.id, "late") }, &none()).unwrap_err(),
        b.block_task(&fx(), &i.id, c1.claim.token, None, None, &none()).unwrap_err(),
    ] {
        assert_eq!(lost(e.clone()), "released", "how the token's claim ended, also after a new claim");
        assert_eq!(e.details.holder.as_deref(), Some("gx via ada"), "and who holds it now");
    }
    assert_eq!(head(b), h, "a stale token writes nothing");
    assert_eq!(lost(b.renew_claim(&gx(), &i.id, c1.claim.token, &Renew::default()).unwrap_err()), "released");
    // Another task's token.
    let j = new(b, &ada(), "dev", "j");
    let cj = claim(b, &fx(), &j.id);
    assert_eq!(lost(b.renew_claim(&fx(), &i.id, cj.claim.token, &Renew::default()).unwrap_err()), "stale");
    // A token in a thread that is not a task's.
    let m = b.post(&ada(), &Post::new("dev", "m"), &none()).unwrap().0.item;
    assert_eq!(lost(b.reply(&fx(), &Reply { claim_token: Some(cj.claim.token), ..Reply::new(&m.id, "x") }, &none()).unwrap_err()), "stale");
    // Expired (before and after the reaper) and settled.
    f.clock.advance(Duration::from_secs(301));
    assert_eq!(lost(b.renew_claim(&fx(), &j.id, cj.claim.token, &Renew::default()).unwrap_err()), "expired");
    assert_eq!(state(b, &j.id), TaskState::Open, "a reader never sees an expired claim as live");
    assert_eq!(lost(b.renew_claim(&fx(), &j.id, cj.claim.token, &Renew::default()).unwrap_err()), "expired");
    let c3 = claim(b, &gx(), &i.id).claim;
    assert!(c3.token > c2.claim.token, "a claim of a task whose claim expired ends that one and takes a new one");
    complete(b, &ada(), &j.id, None);
    let cur = cursor(b);
    let e = b.complete_task(&gx(), &i.id, Some(c2.claim.token), &done("late"), None).unwrap_err();
    assert_eq!(lost(e), "expired");
    assert!(since(b, &cur).is_empty());
}

fn heartbeats_carry_progress_up_and_take_no_revision(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    let c = claim(b, &fx(), &i.id).claim;
    assert_eq!((c.lease_ms, c.renew_after_ms, c.expires_at, c.capped), (300_000, 240_000, START + 300_000, false), "the default lease, renew at 0.8");
    f.clock.advance(Duration::from_secs(200));
    let (h0, cur) = (head(b), cursor(b));
    let (r, h) = b.renew_claim(&fx(), &i.id, c.token, &Renew::default()).unwrap();
    assert_eq!(h.revision, h0, "a bare heartbeat takes no revision");
    assert_eq!(head(b), h0);
    assert!(since(b, &cur).is_empty(), "and is not an event");
    assert_eq!(r.claim.expires_at, START + 200_000 + 300_000, "the lease starts again from the server's now");
    assert_eq!(r.claim.token, c.token);
    assert_eq!(t(&get(b, &i.id)).claim.as_ref().unwrap().expires_at, START + 500_000, "readers see the renewed expiry");
    f.clock.advance(Duration::from_secs(299));
    assert_eq!(state(b, &i.id), TaskState::Claimed, "still live thanks to the heartbeat");
    // Progress up: an event, kept on the task.
    let (r, h) = b.renew_claim(&fx(), &i.id, c.token, &Renew { progress: Some("3 of 5 files".into()), ..Default::default() }).unwrap();
    assert!(h.revision > h0);
    let es = since(b, &cur);
    assert_eq!(kinds(&es), ["claim.progress"]);
    assert_eq!(es[0].actor, Some(fx().actor()));
    assert_eq!(r.claim.progress.as_deref(), Some("3 of 5 files"));
    assert_eq!(t(&get(b, &i.id)).progress.as_deref(), Some("3 of 5 files"));
    assert!(b.renew_claim(&fx(), &i.id, c.token, &Renew { progress: Some("x".repeat(1025)), ..Default::default() }).unwrap_err().is(Code::Invalid, "too-large"));
    // A phase that is the current state is a bare heartbeat too.
    b.renew_claim(&fx(), &i.id, c.token, &Renew { phase: Some(TaskState::Active), ..Default::default() }).unwrap();
    let h1 = head(b);
    assert_eq!(b.renew_claim(&fx(), &i.id, c.token, &Renew { phase: Some(TaskState::Active), ..Default::default() }).unwrap().1.revision, h1);
}

fn leases_are_clamped_and_claims_capped(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let lease = |ms: i64| {
        let i = new(b, &ada(), "dev", "x");
        b.claim_task(&fx(), &ClaimRequest::task(&i.id).lease_ms(ms), &none()).unwrap().0.claim
    };
    assert_eq!(lease(1).lease_ms, 30_000, "below the bounds: the lower bound");
    assert_eq!(lease(-7).lease_ms, 30_000);
    assert_eq!(lease(10 * 3_600_000).lease_ms, 3_600_000, "above: the upper bound");
    assert_eq!(lease(0).lease_ms, 300_000, "zero: the default");
    let c = lease(60_000);
    assert_eq!((c.lease_ms, c.renew_after_ms), (60_000, 48_000));
    assert_eq!(b.renew_claim(&fx(), &c.task, c.token, &Renew { lease_ms: Some(5), ..Default::default() }).unwrap().0.claim.lease_ms, 30_000);
    // The cap: no renewal past max_claim_ms after the claim was taken.
    let f = mk(BoardConfig { tasks: TaskSettings { max_claim: Duration::from_secs(600), ..Default::default() }, ..BoardConfig::local() });
    let b = &f.board;
    let i = new(b, &ada(), "dev", "long");
    let c = b.claim_task(&fx(), &ClaimRequest::task(&i.id).lease_ms(300_000), &none()).unwrap().0.claim;
    assert!(!c.capped);
    f.clock.advance(Duration::from_secs(250));
    let r = b.renew_claim(&fx(), &i.id, c.token, &Renew::default()).unwrap().0.claim;
    assert_eq!((r.expires_at, r.capped), (START + 550_000, false));
    f.clock.advance(Duration::from_secs(200));
    let r = b.renew_claim(&fx(), &i.id, c.token, &Renew { progress: Some("almost".into()), ..Default::default() }).unwrap().0.claim;
    assert_eq!((r.expires_at, r.capped), (START + 600_000, true), "capped at taken_at + max_claim_ms");
    let r = b.renew_claim(&fx(), &i.id, c.token, &Renew::default()).unwrap().0.claim;
    assert_eq!((r.expires_at, r.capped), (START + 600_000, true));
    f.clock.advance(Duration::from_secs(150));
    assert_eq!(lost(b.renew_claim(&fx(), &i.id, c.token, &Renew::default()).unwrap_err()), "expired", "at the cap the claim ends");
    let after = get(b, &i.id);
    assert_eq!((t(&after).state, t(&after).state_reason.as_deref(), t(&after).progress.as_deref()), (TaskState::Open, Some("expired"), Some("almost")));
    let c4 = b.claim_task(&fx(), &ClaimRequest::task(&i.id).lease_ms(3_600_000), &none()).unwrap().0.claim;
    assert_eq!((c4.lease_ms, c4.capped), (600_000, true), "a lease longer than the cap is cut to it");
    assert_eq!(b.task_settings().max_claim, Duration::from_secs(600));
}

fn a_dead_workers_task_reopens_with_its_thread_and_progress(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "migrate the schema");
    b.reply(&ada(), &Reply { message_kind: "brief".into(), ..Reply::new(&i.id, "objective: v16; prove with the conformance suite") }, &none()).unwrap();
    let c = claim(b, &fx(), &i.id).claim;
    b.renew_claim(&fx(), &i.id, c.token, &Renew { progress: Some("tables done; data copy at 40%".into()), phase: Some(TaskState::Active), ..Default::default() }).unwrap();
    b.reply(&fx(), &Reply { claim_token: Some(c.token), refs: vec![Ref::new("commit", "abc123")], ..Reply::new(&i.id, "WIP commit") }, &none()).unwrap();
    // fx dies: no more heartbeats. Its lease runs out by the server's clock.
    f.clock.advance(Duration::from_secs(299));
    assert_eq!(b.reap_expired_claims().unwrap(), Vec::<String>::new(), "not yet");
    assert_eq!(state(b, &i.id), TaskState::Active);
    f.clock.advance(Duration::from_secs(1));
    let cur = cursor(b);
    assert_eq!(b.reap_expired_claims().unwrap(), std::slice::from_ref(&i.id));
    let es = since(b, &cur);
    let ks = kinds(&es);
    assert!(ks.contains(&"claim.expired".to_string()) && ks.contains(&"task.state".to_string()) && ks.contains(&"task.ready".to_string()), "{ks:?}");
    let expired = es.iter().find(|e| e.event_type == "mascc.board.claim.expired.v1").unwrap();
    assert_eq!((expired.actor.clone(), expired.data["claim"]["token"].as_u64()), (Some(fx().actor()), Some(c.token)));
    assert!(es.iter().all(|e| e.revision == es[0].revision), "one ordinary write");
    assert!(b.reap_expired_claims().unwrap().is_empty());
    let after = get(b, &i.id);
    let task = t(&after);
    assert_eq!((task.state, task.ready, task.holder.clone(), task.claim.clone()), (TaskState::Open, true, None, None));
    assert_eq!(task.state_reason.as_deref(), Some("expired"));
    assert_eq!(task.progress.as_deref(), Some("tables done; data copy at 40%"), "the last progress is kept");
    assert_eq!(thread(b, &i.id).len(), 3, "its thread is kept");
    // The next worker starts from it: the progress, the brief, the thread.
    let (n, _) = b.claim_task(&gx(), &ClaimRequest::ready_in("dev"), &none()).unwrap();
    assert_eq!(n.task.id, i.id);
    assert_eq!(n.claim.progress.as_deref(), Some("tables done; data copy at 40%"));
    assert_eq!(n.claim.attempt, 2);
    assert_eq!(thread(b, &n.task.id).len(), 3, "the thread, its brief among it");
    assert_eq!(lost(b.renew_claim(&fx(), &i.id, c.token, &Renew::default()).unwrap_err()), "expired");
}

fn a_stalled_workers_late_write_is_refused(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    let a = claim(b, &fx(), &i.id).claim;
    // fx stalls past its expiry; before any reaper runs, its write is already refused.
    f.clock.advance(Duration::from_secs(301));
    let h = head(b);
    let late = b.reply(&fx(), &Reply { claim_token: Some(a.token), ..Reply::new(&i.id, "back, here is my result") }, &none()).unwrap_err();
    assert_eq!(lost(late), "expired");
    assert_eq!(head(b), h, "nothing written");
    // gx takes the task (the claim finds the old one due and ends it in the same write).
    let g = claim(b, &gx(), &i.id).claim;
    assert!(g.token > a.token);
    b.renew_claim(&gx(), &i.id, g.token, &Renew { progress: Some("gx's work".into()), ..Default::default() }).unwrap();
    let h = head(b);
    let writes: Vec<BoardError> = vec![
        b.complete_task(&fx(), &i.id, Some(a.token), &done("fx's stale result"), None).unwrap_err(),
        b.renew_claim(&fx(), &i.id, a.token, &Renew { progress: Some("fx overwrites".into()), ..Default::default() }).unwrap_err(),
        b.renew_claim(&fx(), &i.id, a.token, &Renew::default()).unwrap_err(),
        b.release_claim(&fx(), &i.id, a.token, None).unwrap_err(),
        b.block_task(&fx(), &i.id, a.token, Some(&AskDraft::new("?")), None, &none()).unwrap_err(),
        b.unblock_task(&fx(), &i.id, a.token).unwrap_err(),
        b.fail_task(&fx(), &i.id, Some(a.token), &done("x"), None).unwrap_err(),
    ];
    for e in writes {
        assert_eq!(e.details.holder.as_deref(), Some("gx via ada"));
        assert_eq!(lost(e), "expired");
    }
    assert_eq!(head(b), h, "the stalled holder overwrote nothing");
    let now = get(b, &i.id);
    assert_eq!((t(&now).progress.as_deref(), t(&now).holder.clone()), (Some("gx's work"), Some(gx().actor())));
    let s = complete(b, &gx(), &i.id, Some(g.token));
    assert_eq!(t(&s.task).result.as_ref().unwrap().text, "ok");
}

fn the_attempts_cap_fails_the_task_and_tells_the_owner(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let dep_owner = bob();
    let i = b.create_task(&ada(), "dev", &TaskDraft { max_attempts: Some(2), ..TaskDraft::new("flaky") }, &none()).unwrap().0.task;
    let dep = b.create_task(&dep_owner, "dev", &TaskDraft { needs: vec![i.id.clone()], ..TaskDraft::new("after flaky") }, &none()).unwrap().0.task;
    let c = claim(b, &fx(), &i.id).claim;
    f.clock.advance(Duration::from_secs(300));
    b.reap_expired_claims().unwrap();
    assert_eq!(state(b, &i.id), TaskState::Open, "one claim ended: below the cap");
    let c2 = claim(b, &gx(), &i.id).claim;
    assert_eq!(c2.attempt, 2);
    let (r, _) = b.release_claim(&gx(), &i.id, c2.token, Some("gave up")).unwrap();
    assert_eq!((t(&r).state, t(&r).state_reason.as_deref()), (TaskState::Failed, Some("attempts")), "the attempts cap at release");
    let owner_note = thread(b, &i.id).into_iter().rev().find(|x| x.author == inbox::board_actor()).unwrap();
    assert_eq!((owner_note.to.clone(), owner_note.tier), (vec![ada().actor()], Tier::Observed), "the owner is told");
    assert_eq!(thread(b, &dep.id).last().unwrap().to, [dep_owner.actor()], "and so is the owner of what waited on it");
    assert_eq!(lost(b.renew_claim(&fx(), &i.id, c.token, &Renew::default()).unwrap_err()), "expired");
    // At expiry too; and the owner may raise the cap before it is reached.
    let j = b.create_task(&ada(), "dev", &TaskDraft { max_attempts: Some(1), ..TaskDraft::new("one shot") }, &none()).unwrap().0.task;
    b.assign_task(&ada(), &j.id, &AssignTask { max_attempts: Some(2), ..Default::default() }, None).unwrap();
    claim(b, &fx(), &j.id);
    f.clock.advance(Duration::from_secs(300));
    assert_eq!(state(b, &j.id), TaskState::Open, "raised in time");
    claim(b, &fx(), &j.id);
    f.clock.advance(Duration::from_secs(300));
    let after = get(b, &j.id);
    assert_eq!((t(&after).state, t(&after).state_reason.as_deref(), t(&after).attempts), (TaskState::Failed, Some("attempts"), 2), "the attempts cap at expiry");
}

fn cancellation_reaches_the_holder(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    let c = claim(b, &fx(), &i.id).claim;
    let (s, _) = b.cancel_task(&ada(), &i.id, Some("not needed"), None).unwrap();
    assert_eq!((t(&s.task).state, t(&s.task).holder.clone()), (TaskState::Canceled, None));
    let e = b.renew_claim(&fx(), &i.id, c.token, &Renew::default()).unwrap_err();
    assert_eq!(e.next(), Code::ClaimLost.next());
    assert_eq!(lost(e), "canceled", "cancellation down");
    assert!(b.store().lease(b.tenant(), &format!("board/local|main/{}", i.id)).unwrap().is_none(), "the lease is released");
}

fn run_settles_by_outcome(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "ci", "build");
    let opts = RunOptions { renew_every: Some(Duration::from_millis(5)), ..RunOptions::new(ClaimRequest::ready_in("ci")) };
    let out = run(b, &fx(), &opts, |ctx| {
        assert_eq!(ctx.task().id, i.id);
        assert!(ctx.token() > 0);
        ctx.progress("compiling");
        ctx.phase(TaskState::Active);
        while ctx.renewals() < 3 {
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(TaskResult { text: "built".into(), refs: vec![Ref::new("commit", "abc")], ..Default::default() })
    })
    .unwrap();
    let RunOutcome::Completed(s) = out else { panic!("{out:?}") };
    assert_eq!((t(&s.task).state, t(&s.task).result.as_ref().unwrap().text.as_str()), (TaskState::Done, "built"));
    assert_eq!(t(&s.task).progress.as_deref(), Some("compiling"), "progress went up with a renewal");
    let j = new(b, &ada(), "ci", "test");
    let out = run(b, &fx(), &RunOptions::new(ClaimRequest::task(&j.id)), |_| Err(TaskResult { text: "3 tests failed".into(), ..Default::default() })).unwrap();
    let RunOutcome::Failed(s) = out else { panic!("{out:?}") };
    assert_eq!((t(&s.task).state, t(&s.task).result.as_ref().unwrap().text.as_str()), (TaskState::Failed, "3 tests failed"));
    let e = run(b, &fx(), &RunOptions::new(ClaimRequest::ready_in("ci")), |_| Ok(TaskResult::default())).unwrap_err();
    assert!(e.is(Code::NotClaimable, "none-ready"));
}

fn run_hands_in_on_success(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "ci", "deliver");
    let opts = RunOptions { hand_in: true, ..RunOptions::new(ClaimRequest::task(&i.id)) };
    let out = run(b, &fx(), &opts, |_| Ok(TaskResult { text: "built".into(), ..Default::default() })).unwrap();
    let RunOutcome::HandedIn(item) = out else { panic!("{out:?}") };
    assert_eq!((t(&item).state, t(&item).holder.clone(), t(&item).progress.as_deref()), (TaskState::InReview, None, Some("built")));
    assert!(t(&item).claim.is_none());
    f.clock.advance(Duration::from_secs(7200));
    b.reap_expired_claims().unwrap();
    assert_eq!(t(&get(b, &i.id)).state, TaskState::InReview, "no lease: time does not reopen it");
    let e = b.claim_task(&gx(), &ClaimRequest::ready_in("ci"), &Default::default()).unwrap_err();
    assert!(e.is(Code::NotClaimable, "none-ready"), "never ready: {e:?}");
    let c = claim(b, &gx(), &i.id);
    assert_eq!(t(&c.task).state, TaskState::Claimed, "claimed by name, to rework it");
    let j = new(b, &ada(), "ci", "breaks");
    let out = run(b, &fx(), &RunOptions { hand_in: true, ..RunOptions::new(ClaimRequest::task(&j.id)) }, |_| Err(TaskResult { text: "red".into(), ..Default::default() })).unwrap();
    assert!(matches!(out, RunOutcome::Failed(_)), "a failure still fails: {out:?}");
}

fn run_stops_on_a_lost_claim(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "ci", "long job");
    let told = Arc::new(AtomicUsize::new(0));
    let t2 = told.clone();
    let opts = RunOptions {
        renew_every: Some(Duration::from_millis(5)),
        on_lost: Some(Arc::new(move |e: &BoardError| {
            assert_eq!(e.reason.as_deref(), Some("canceled"));
            t2.fetch_add(1, Ordering::SeqCst);
        })),
        ..RunOptions::new(ClaimRequest::task(&i.id))
    };
    let out = run(b, &fx(), &opts, |ctx| {
        b.cancel_task(&ada(), &i.id, Some("stop"), None).unwrap();
        assert!(ctx.wait_lost(Duration::from_secs(20)), "the next renewal brings the cancellation down");
        Ok(TaskResult { text: "should not be recorded".into(), ..Default::default() })
    })
    .unwrap();
    let RunOutcome::Lost { task, error } = out else { panic!("{out:?}") };
    assert_eq!((task, error.reason.as_deref()), (i.id.clone(), Some("canceled")));
    assert_eq!(told.load(Ordering::SeqCst), 1);
    let after = get(b, &i.id);
    assert_eq!(t(&after).state, TaskState::Canceled);
    assert!(t(&after).result.as_ref().unwrap().text == "stop", "nothing was settled by the run");
}

fn the_reaper_thread_expires_claims(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    claim(b, &fx(), &i.id);
    let cur = cursor(b);
    let reaper = b.spawn_reaper(Duration::from_millis(10));
    f.clock.advance(Duration::from_secs(301));
    let w = b.wait(&ada(), Some(&cur), &Filter { types: vec!["mascc.board.claim.expired.v1".into()], ..Default::default() }, &WaitOptions { limit: 10, timeout: Duration::from_secs(20) }).unwrap();
    assert_eq!(w.events.len(), 1, "the reaper wrote the expiry as an ordinary event");
    drop(reaper);
    let reaped = w.events[0].revision;
    let raw = b.get(&ada(), &i.id).unwrap().0;
    assert_eq!(t(&raw).state, TaskState::Open, "the core's reads see it too, once reaped");
    assert!(raw.revision >= reaped);
}

fn grants_decide_who_creates_claims_and_assigns(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    let everyone = |v: &str| Grant::new(Subject::Everyone, Pattern::Any, Verbs::parse(v).unwrap());
    b.put_grant(&ada(), Grant::new(Subject::Principal(Principal::person("ada").unwrap()), Pattern::Any, Verbs::ALL), None).unwrap();
    b.put_grant(&ada(), everyone("read,post"), None).unwrap();
    let e = b.claim_task(&bob(), &ClaimRequest::task(&i.id), &none()).unwrap_err();
    assert_eq!((e.code, e.details.verb.as_deref()), (Code::Forbidden, Some("claim")));
    assert!(b.ready_tasks(&bob(), "", &[], 0).unwrap().0.is_empty(), "ready lists only what the caller may claim");
    assert!(b.claim_task(&bob(), &ClaimRequest::ready_in("dev"), &none()).unwrap_err().is(Code::NotClaimable, "none-ready"));
    let mine = new(b, &bob(), "dev", "bob's own");
    assert!(b.assign_task(&bob(), &mine.id, &AssignTask { max_attempts: Some(5), ..Default::default() }, None).is_ok(), "the owner assigns its own task");
    assert_eq!(b.assign_task(&bob(), &i.id, &AssignTask { max_attempts: Some(5), ..Default::default() }, None).unwrap_err().code, Code::Forbidden, "not another's without assign");
    assert_eq!(b.cancel_task(&bob(), &i.id, None, None).unwrap_err().code, Code::Forbidden);
    assert_eq!(b.complete_task(&bob(), &i.id, None, &done("x"), None).unwrap_err().code, Code::Forbidden);
    b.put_grant(&ada(), everyone("read"), None).unwrap();
    assert_eq!(b.create_task(&bob(), "dev", &TaskDraft::new("y"), &none()).unwrap_err().code, Code::Forbidden, "creating needs post");
    assert_eq!(b.link(&bob(), &mine.id, &i.id, EdgeType::BLOCKS, None, &none()).unwrap_err().code, Code::Forbidden);
    // The holder needs claim for its holder's calls too.
    b.put_grant(&ada(), everyone("read,post,claim"), None).unwrap();
    let c = claim(b, &bob(), &i.id).claim;
    b.put_grant(&ada(), everyone("read,post"), None).unwrap();
    assert_eq!(b.renew_claim(&bob(), &i.id, c.token, &Renew::default()).unwrap_err().code, Code::Forbidden);
}

fn claims_wake_the_claimant_and_a_lost_claim_its_holder(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    b.reply(&ada(), &Reply { message_kind: "brief".into(), ..Reply::new(&i.id, "do X") }, &none()).unwrap();
    claim(b, &fx(), &i.id);
    let all = InboxRequest { due_only: false, ..Default::default() };
    let w = b.inbox(&fx(), &all).unwrap().wakes;
    let bw = w.iter().find(|w| w.reason == "brief").expect("the claimant is woken with the task");
    assert_eq!((bw.thread.as_str(), bw.first_item.as_str()), (i.id.as_str(), i.id.as_str()));
    b.cancel_task(&ada(), &i.id, None, None).unwrap();
    let w = b.inbox(&fx(), &all).unwrap().wakes;
    assert!(w.iter().any(|w| w.thread == i.id && (w.reason == "task" || w.count > 1)), "a lost claim wakes its holder: {w:?}");
    // The board's own notice to an owner wakes the owner.
    let a = new(b, &ada(), "dev", "a");
    let d = b.create_task(&bob(), "dev", &TaskDraft { needs: vec![a.id.clone()], ..TaskDraft::new("d") }, &none()).unwrap().0.task;
    b.fail_task(&ada(), &a.id, None, &done("no"), None).unwrap();
    let w = b.inbox(&bob(), &all).unwrap().wakes;
    assert!(w.iter().any(|w| w.thread == d.id), "the dependent's owner is woken: {w:?}");
    assert_eq!(thread(b, &d.id).last().unwrap().author.to_string(), "mascc-board");
}

/// §3.2, §6.6: an observer (an application reporting what it saw) passes the fence in the holder's place for
/// `RenewClaim` and `CompleteTask`: it renews, moves the task to active (reason `observed`), and settles it done with
/// `verified: observed`, with the claim's token or (unclaimed work that landed) without one. Another service may not,
/// and an observer is still no holder for the other claimant calls, nor may it register `mascc.` schemas.
fn an_observer_renews_moves_and_settles_from_observed_work(mk: &Make) {
    let obs = Caller::new(Principal::service("workbench").unwrap());
    let other = Caller::new(Principal::service("ci").unwrap());
    let f = mk(BoardConfig { observers: vec![obs.principal.clone()], ..BoardConfig::local() });
    let b = &f.board;
    assert_eq!(b.tier_of(&obs), Tier::Observed);
    assert_eq!(b.tier_of(&other), Tier::Agent);
    let i = new(b, &ada(), "dev", "x");
    let c = claim(b, &fx(), &i.id).claim;
    f.clock.advance(Duration::from_secs(200));
    // A heartbeat on the holder's behalf.
    let (r, _) = b.renew_claim(&obs, &i.id, c.token, &Renew::default()).unwrap();
    assert_eq!((r.claim.expires_at, r.claim.holder.clone()), (START + 500_000, fx().actor()), "renewed, and still fx's");
    assert_eq!(lost(b.renew_claim(&other, &i.id, c.token, &Renew::default()).unwrap_err()), "taken", "a service that is no observer is no holder");
    // Active, observed.
    let (r, _) = b.renew_claim(&obs, &i.id, c.token, &Renew { phase: Some(TaskState::Active), ..Default::default() }).unwrap();
    assert_eq!(r.state, TaskState::Active);
    assert_eq!(t(&get(b, &i.id)).state_reason.as_deref(), Some("observed"));
    // Still no holder for the rest.
    assert_eq!(lost(b.release_claim(&obs, &i.id, c.token, None).unwrap_err()), "taken");
    // Done, observed, with the token: the claim ends.
    let s = complete(b, &obs, &i.id, Some(c.token));
    assert_eq!((t(&s.task).state, t(&s.task).verified.as_deref(), t(&s.task).state_reason.as_deref()), (TaskState::Done, Some("observed"), Some("observed")));
    assert_eq!(lost(b.renew_claim(&fx(), &i.id, c.token, &Renew::default()).unwrap_err()), "settled");
    // Unclaimed work that landed: without a token.
    let j = new(b, &ada(), "dev", "y");
    let s = complete(b, &obs, &j.id, None);
    assert_eq!(t(&s.task).verified.as_deref(), Some("observed"));
    // A holder's own done is declared.
    let k = new(b, &ada(), "dev", "z");
    let ck = claim(b, &fx(), &k.id).claim;
    assert_eq!(t(&complete(b, &fx(), &k.id, Some(ck.token)).task).verified.as_deref(), Some("declared"));
    // Another service's done (by `assign`, which everyone has locally) is declared.
    let l = new(b, &ada(), "dev", "w");
    assert_eq!(t(&b.complete_task(&other, &l.id, None, &done("x"), None).unwrap().0.task).verified.as_deref(), Some("declared"));
    // The mascc. schemas are the board's own: not an observer's either.
    let doc = serde_json::json!({"type": "object"});
    assert!(b.register_schema(&obs, "mascc.work", 1, doc.clone(), None).unwrap_err().is(Code::Invalid, "reserved-schema"));
    assert!(b.register_schema(&ada(), "mascc.other", 1, doc.clone(), None).unwrap_err().is(Code::Invalid, "reserved-schema"));
    assert!(b.register_schema(&other, "mascc.other", 1, doc, None).unwrap_err().is(Code::Invalid, "reserved-schema"));
}

/// §6.5: pinning a claimed task to another actor ends the claim (`claim-lost` reason `reassigned`, the holder woken)
/// and opens the task for the pinned actor; pinning it to its holder, changing the owner or the cap keeps the claim.
fn reassigning_a_claimed_task_ends_its_claim(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    let c = claim(b, &fx(), &i.id).claim;
    let keep = |a: AssignTask| {
        let (it, _) = b.assign_task(&ada(), &i.id, &a, None).unwrap();
        assert_eq!((t(&it).state, t(&it).holder.clone()), (TaskState::Claimed, Some(fx().actor())), "{a:?} keeps the claim");
    };
    keep(AssignTask { pinned: Some(fx().actor()), ..Default::default() });
    keep(AssignTask { owner: Some(bob().actor()), ..Default::default() });
    keep(AssignTask { max_attempts: Some(5), ..Default::default() });
    keep(AssignTask { unpin: true, ..Default::default() });
    b.renew_claim(&fx(), &i.id, c.token, &Renew::default()).unwrap();
    let cur = cursor(b);
    let (it, h) = b.assign_task(&bob(), &i.id, &AssignTask { pinned: Some(gx().actor()), ..Default::default() }, None).unwrap();
    assert_eq!((t(&it).state, t(&it).holder.clone(), t(&it).pinned.clone()), (TaskState::Open, None, Some(gx().actor())));
    assert_eq!(t(&it).state_reason.as_deref(), Some("reassigned"));
    assert!(t(&it).ready && !it.labels.contains_key(LABEL_HOLDER));
    assert_eq!(it.labels.get(LABEL_TASK).map(String::as_str), Some("ready"));
    let es = since(b, &cur);
    assert_eq!(kinds(&es).iter().filter(|k| k.as_str() != "item.labeled").cloned().collect::<Vec<_>>(), vec!["task.assigned", "claim.released", "task.state", "task.ready"]);
    assert!(es.iter().all(|e| e.revision == h.revision), "one write");
    let rel = es.iter().find(|e| e.event_type == "mascc.board.claim.released.v1").unwrap();
    assert_eq!(rel.data["reason"].as_str(), Some("reassigned"));
    // The holder's next write fails, and it was told at once.
    assert_eq!(lost(b.renew_claim(&fx(), &i.id, c.token, &Renew::default()).unwrap_err()), "reassigned");
    assert_eq!(lost(b.complete_task(&fx(), &i.id, Some(c.token), &done("late"), None).unwrap_err()), "reassigned");
    let all = InboxRequest { due_only: false, ..Default::default() };
    let w = b.inbox(&fx(), &all).unwrap().wakes;
    assert!(w.iter().any(|w| w.thread == i.id && (w.reason == "task" || w.count > 1)), "the holder is woken: {w:?}");
    // The pinned actor claims it; the ended claim counted as an attempt, but did not fail the task.
    assert!(b.claim_task(&fx(), &ClaimRequest::task(&i.id), &none()).unwrap_err().is(Code::NotClaimable, "pinned"));
    let c2 = claim(b, &gx(), &i.id);
    assert_eq!(t(&c2.task).attempts, 2);
    // A reassigned input_required task leaves its block behind: an answer to the old ask changes nothing.
    let (bl, _) = b.block_task(&gx(), &i.id, c2.claim.token, Some(&AskDraft::new("which?")), None, &none()).unwrap();
    b.assign_task(&ada(), &i.id, &AssignTask { pinned: Some(fx().actor()), ..Default::default() }, None).unwrap();
    assert_eq!(state(b, &i.id), TaskState::Open);
    assert!(t(&get(b, &i.id)).state_before_block.is_none());
    b.reply(&ada(), &Reply { message_kind: "answer".into(), ..Reply::new(&bl.ask.unwrap().id, "this") }, &none()).unwrap();
    assert_eq!(state(b, &i.id), TaskState::Open);
}

/// §5.3, §7.1: only an `answer` to the ask that `BlockTask` posted unblocks the task, in the answer's own write and
/// with one `task.state`; an answer to another ask in the thread, even the holder's after a block without an ask,
/// does not.
fn only_an_answer_to_the_blocking_ask_unblocks(mk: &Make) {
    let f = mk(BoardConfig::local());
    let b = &f.board;
    let i = new(b, &ada(), "dev", "x");
    let tk = claim(b, &fx(), &i.id).claim.token;
    // Blocked without an ask: the holder's later ask is not the one that blocked it.
    b.block_task(&fx(), &i.id, tk, None, None, &none()).unwrap();
    let ask = b.reply(&fx(), &Reply { message_kind: "ask".into(), to: vec![ada().actor()], ..Reply::new(&i.id, "and the port?") }, &none()).unwrap().0.item;
    b.reply(&ada(), &Reply { message_kind: "answer".into(), ..Reply::new(&ask.id, "5432") }, &none()).unwrap();
    assert_eq!(state(b, &i.id), TaskState::InputRequired);
    b.unblock_task(&fx(), &i.id, tk).unwrap();
    // Blocked with an ask: its answer unblocks, once.
    let (bl, _) = b.block_task(&fx(), &i.id, tk, Some(&AskDraft::new("which database?")), None, &none()).unwrap();
    let blocking = bl.ask.unwrap();
    let cur = cursor(b);
    let ans = b.reply(&ada(), &Reply { message_kind: "answer".into(), ..Reply::new(&blocking.id, "Postgres") }, &none()).unwrap().0.item;
    let it = get(b, &i.id);
    assert_eq!((t(&it).state, t(&it).state_reason.as_deref()), (TaskState::Claimed, Some("answered")));
    assert_eq!(it.labels.get(LABEL_TASK).map(String::as_str), Some("claimed"));
    let states: Vec<Event> = since(b, &cur).into_iter().filter(|e| e.event_type == "mascc.board.task.state.v1").collect();
    assert_eq!(states.len(), 1, "one task.state");
    assert_eq!((states[0].revision, states[0].data["old_state"].as_str()), (ans.revision, Some("input_required")));
    // A second answer to the same ask changes nothing.
    b.reply(&ada(), &Reply { message_kind: "answer".into(), ..Reply::new(&blocking.id, "really") }, &none()).unwrap();
    assert_eq!(state(b, &i.id), TaskState::Claimed);
    // The ask's author is woken by the answer (the inbox's part).
    let all = InboxRequest { due_only: false, ..Default::default() };
    assert!(b.inbox(&fx(), &all).unwrap().wakes.iter().any(|w| w.thread == i.id), "the asker is woken");
}
