//! Tasks (spec/board.md §5): tasks as items of kind `task` with every field of §5.1, the state categories and
//! transitions of §5.2–§5.3 (terminal tasks immutable), what edges (core, `edges.rs`) mean for readiness: cycle
//! refusal among blocking edges, edges from unresolvable items failing closed, readiness computed in the write that
//! changes its inputs (§5.4, with `task.ready`), plans created in one write (§5.5), owner and pinning, and the settle
//! calls (`CompleteTask`, `FailTask`, `CancelTask`) and `AssignTask`. Claims are in `claims.rs`.
//!
//! # Records
//!
//! | Table | Key after the scope | Value |
//! |---|---|---|
//! | `board.task` | `<task>` | the task's channel, since when it is ready, the ask that blocked it |
//!
//! A blocking edge from an end the board cannot resolve (an external reference) blocks (§2.5).

use super::model::{kinds, Acceptance, Task, TaskResult, TaskState};
use crate::EdgeType;
use super::{terminal_err, types};
use crate::events::types as core_types;
use crate::channel;
use crate::inbox::board_actor;
use crate::model::{Actor, DataBlock, Item, Ref, Tier};
use crate::part::{
    board_item, check_client_labels, check_edge_type, check_end, check_refs, check_text, digest, get_json, is_external, scan_json, Board, BoardError, Caller, Code, Ctx, Edge, Header, Idem, Outcome,
    Rd, Result, Snap, StoredItem, WriteOptions, MAX_LABELS, MAX_TEXT, wake_for,
};
use super::reasons;
use mascc_identity::Verb;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::Duration;

pub(crate) const TASK: &str = "board.task";

/// The label the board keeps with a task's state as a word (§3.5).
pub const LABEL_TASK: &str = "mascc.task";
/// The label the board keeps with a task's holder (§3.5).
pub const LABEL_HOLDER: &str = "mascc.holder";
/// The most bytes of a task result's text (§5.1).
pub const MAX_RESULT_TEXT: usize = 4_096;
/// The most entries of a task's scope.
pub const MAX_SCOPE: usize = 256;

/// Leases, caps and limits of tasks and claims (§5.5, §6.3, §6.4), with the local defaults of the specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSettings {
    /// A lease asked below this gets this (§4.3). Default 30 s.
    pub lease_min: Duration,
    /// A lease asked above this gets this. Default 1 hour.
    pub lease_max: Duration,
    /// The lease when none is asked. Default 5 minutes.
    pub lease_default: Duration,
    /// A claim cannot be renewed past this long after it was taken (`max_claim_ms`). Default 4 hours.
    pub max_claim: Duration,
    /// `max_attempts` of a task that sets none. Default 3.
    pub max_attempts: u32,
    /// The most tasks of one plan. Default 100.
    pub max_plan: usize,
    /// The longest `wait_ms` of a claim. Default 5 minutes.
    pub max_claim_wait: Duration,
}

impl Default for TaskSettings {
    fn default() -> TaskSettings {
        TaskSettings {
            lease_min: Duration::from_secs(30),
            lease_max: Duration::from_secs(3600),
            lease_default: Duration::from_secs(300),
            max_claim: Duration::from_secs(4 * 3600),
            max_attempts: 3,
            max_plan: 100,
            max_claim_wait: Duration::from_secs(300),
        }
    }
}

impl TaskSettings {
    /// The lease granted for a request, in ms (§4.3): absent or zero is the default; outside the bounds, clamped.
    pub fn grant_lease(&self, requested_ms: Option<i64>) -> i64 {
        let (min, max) = (self.lease_min.as_millis() as i64, (self.lease_max.as_millis() as i64).max(self.lease_min.as_millis() as i64));
        match requested_ms {
            None | Some(0) => (self.lease_default.as_millis() as i64).clamp(min, max),
            Some(ms) => ms.clamp(min, max),
        }
    }
}

/// A new task (`CreateTask`, a task of `PlanTasks`). Build with `..Default::default()`: fields may be added.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TaskDraft {
    pub title: String,
    pub text: String,
    pub labels: BTreeMap<String, String>,
    pub data: Vec<DataBlock>,
    pub refs: Vec<Ref>,
    /// Who is accountable. None: the caller.
    pub owner: Option<Actor>,
    /// `for`: the only actor that may claim it.
    pub pinned: Option<Actor>,
    pub acceptance: Option<Acceptance>,
    pub scope: Vec<String>,
    /// None or 0: the board's default.
    pub max_attempts: Option<u32>,
    /// Items this task waits on (`blocks` edges into it). In a plan, a task's key or an item id.
    pub needs: Vec<String>,
    /// Its parent (a `parent` edge into it). In a plan, a task's key or an item id.
    pub parent: Option<String>,
}

impl TaskDraft {
    pub fn new(title: impl Into<String>) -> TaskDraft {
        TaskDraft { title: title.into(), ..Default::default() }
    }
}

/// The answer of `CreateTask`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TaskCreated {
    pub task: Item,
    pub edges: Vec<Edge>,
}

/// One task of a plan: a key local to the request, and the task.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PlannedTask {
    pub key: String,
    pub task: TaskDraft,
}

/// An extra edge of a plan; either end a key of the plan or an item id.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PlannedEdge {
    pub from_item: String,
    pub to_item: String,
    pub edge_type: String,
}

/// `PlanTasks` (§5.5).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PlanRequest {
    pub channel: String,
    pub tasks: Vec<PlannedTask>,
    pub edges: Vec<PlannedEdge>,
}

/// The answer of `PlanTasks`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Planned {
    /// Each key's task id.
    pub ids: BTreeMap<String, String>,
    /// The tasks, in the plan's order, as the write left them.
    pub tasks: Vec<Item>,
    pub edges: Vec<Edge>,
}

/// The answer of `CompleteTask`, `FailTask` and `CancelTask`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Settled {
    pub task: Item,
    /// Tasks this one readied.
    pub readied: Vec<String>,
}

/// `AssignTask` (§5.3): what changes. Build with `..Default::default()`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AssignTask {
    pub owner: Option<Actor>,
    pub pinned: Option<Actor>,
    /// Unpin the task: anyone with `claim` may claim it.
    pub unpin: bool,
    pub max_attempts: Option<u32>,
}

/// The request `BlockTask` posts in the task's thread; addressed to the task's owner unless `to` is set.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AskDraft {
    /// A request's kind (§7.1): `ask` (the default), or another the board registers. `blocker`, a kind of earlier
    /// versions, is taken as `ask`.
    pub message_kind: Option<String>,
    pub title: String,
    pub text: String,
    pub to: Vec<Actor>,
    pub labels: BTreeMap<String, String>,
    pub data: Vec<DataBlock>,
    pub refs: Vec<Ref>,
}

impl AskDraft {
    pub fn new(text: impl Into<String>) -> AskDraft {
        AskDraft { text: text.into(), ..Default::default() }
    }
}

/// The answer of `BlockTask`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Blocked {
    pub task: Item,
    pub ask: Option<Item>,
}

/// `ListTasks` (§5.4): filters, each ignored when empty. Build with `..Default::default()`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskQuery {
    /// A channel, or a prefix ending in `/`. Empty: every channel the caller may read.
    pub channel: String,
    pub states: Vec<TaskState>,
    pub owner: Option<Actor>,
    pub holder: Option<Actor>,
    /// `key=value`, or `key` for any value; all must match.
    pub labels: Vec<String>,
    /// Only tasks created before this task (its id): the next page of a listing.
    pub before: Option<String>,
    /// Default 50, at most 500.
    pub limit: usize,
}

/// A task's own record beside its item.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct TaskRec {
    pub channel: String,
    /// The revision at which it last became ready (None: not ready).
    #[serde(default)]
    pub ready_since: Option<u64>,
    /// The ask whose answer unblocks it (§5.3).
    #[serde(default)]
    pub blocked_by: Option<String>,
}

pub(crate) fn board_caller() -> Caller {
    Caller::new(board_actor().principal)
}

/// The state as the `mascc.task` label's word (§3.5).
pub fn state_word(t: &Task) -> &'static str {
    match t.state {
        TaskState::Open if t.ready => "ready",
        TaskState::Open => "waiting",
        s => s.as_str(),
    }
}

/// Whether a label filter (`key=value`, or `key`) matches.
pub(crate) fn labels_match(filters: &[String], labels: &BTreeMap<String, String>) -> bool {
    filters.iter().all(|l| match l.split_once('=') {
        Some((k, v)) => labels.get(k).is_some_and(|x| x == v),
        None => labels.contains_key(l),
    })
}

pub(crate) fn check_result(r: &TaskResult) -> Result<()> {
    if r.text.len() > MAX_RESULT_TEXT {
        return Err(BoardError::too_large(format!("result.text: {} bytes, at most {MAX_RESULT_TEXT}", r.text.len())));
    }
    check_refs(&r.refs)
}

fn check_draft(d: &TaskDraft) -> Result<()> {
    check_text(&d.title, &d.text)?;
    check_refs(&d.refs)?;
    check_client_labels(&d.labels, &[])?;
    if d.labels.len() > MAX_LABELS - 2 {
        return Err(BoardError::too_large(format!("labels: {}, at most {} on a task (the board keeps two)", d.labels.len(), MAX_LABELS - 2)));
    }
    if let Some(a) = &d.acceptance {
        if a.text.len() > MAX_TEXT || a.command.as_ref().is_some_and(|c| c.len() > MAX_TEXT) {
            return Err(BoardError::too_large(format!("acceptance: at most {MAX_TEXT} bytes each")));
        }
    }
    if d.scope.len() > MAX_SCOPE {
        return Err(BoardError::too_large(format!("scope: {} entries, at most {MAX_SCOPE}", d.scope.len())));
    }
    for n in d.needs.iter().chain(d.parent.iter()) {
        check_end("needs/parent", n)?;
    }
    Ok(())
}

pub(crate) fn idem(op: &str, opts: &WriteOptions, req: &impl Serialize) -> Option<Idem> {
    opts.idempotency_key.as_ref().map(|k| Idem { key: k.clone(), digest: digest(op, &(req, opts)) })
}

pub(crate) fn header_of(board: &Board, snap: &Snap) -> Header {
    Header { revision: snap.head, cursor: board.cursor_of(snap), replayed: false }
}

/// The task of a stored item that is a task.
pub(crate) fn task_of(s: &StoredItem) -> &Task {
    s.item.task.as_ref().expect("a task item has its task fields")
}

pub(crate) fn task_mut(s: &mut StoredItem) -> &mut Task {
    s.item.task.as_mut().expect("a task item has its task fields")
}

pub(crate) fn wrong_state(id: &str, state: TaskState, what: &str) -> BoardError {
    BoardError::new(Code::WrongState, Some(state.as_str()), format!("task {id} is {}: {what}", state.as_str())).with(|d| d.state = Some(state.as_str().to_string()))
}

/// Called in every post's transaction: a reply that answers the request that blocked a task (the one `BlockTask`
/// posted, kept as the task's `blocked_by`: an `answer` to its `ask`) returns the task to its earlier state (§5.3,
/// §7.1). The one place that does: the inbox only wakes the request's author.
pub(crate) fn on_item_posted(ctx: &mut Ctx, item: &Item, parent: Option<&Item>) -> Result<()> {
    let Some(p) = parent else { return Ok(()) };
    if !crate::part::answers(&ctx.board.config().inbox.requests, p, item.message_kind.as_deref()) {
        return Ok(());
    }
    let board = ctx.board.clone();
    let Ok(mut s) = board.load(ctx, &item.thread) else { return Ok(()) };
    if !s.item.is_task() || task_of(&s).state != TaskState::InputRequired {
        return Ok(());
    }
    let rec = board.task_rec(ctx, &s.item.id)?;
    if rec.blocked_by.as_deref() != Some(p.id.as_str()) {
        return Ok(());
    }
    let back = task_of(&s).state_before_block.unwrap_or(TaskState::Claimed);
    board.set_state(ctx, &mut s, back, "answered")?;
    Ok(())
}

impl Board {
    pub(crate) fn settings(&self) -> &TaskSettings {
        &self.config().tasks
    }

    /// The board's settings for tasks and claims (what `Open` reports as limits).
    pub fn task_settings(&self) -> &TaskSettings {
        self.settings()
    }

    /// Load a task: `not-found` reason `task` for an item that is not one.
    pub(crate) fn load_task(&self, rd: &mut dyn Rd, id: &str) -> Result<StoredItem> {
        let s = self.load(rd, id).map_err(|e| if e.code == Code::NotFound { BoardError::not_found("task", format!("no task {id} on this board")) } else { e })?;
        if !s.item.is_task() {
            return Err(BoardError::not_found("task", format!("{id} is not a task")));
        }
        Ok(s)
    }

    pub(crate) fn task_rec(&self, rd: &mut dyn Rd, id: &str) -> Result<TaskRec> {
        Ok(get_json::<TaskRec>(rd, TASK, &self.key(&[id]))?.unwrap_or_default())
    }

    pub(crate) fn put_task_rec(&self, ctx: &mut Ctx, id: &str, r: &TaskRec) -> Result<()> {
        ctx.put(TASK, &self.key(&[id]), r)
    }

    /// Set the reserved labels from the task's state and holder; whether they changed.
    pub(crate) fn sync_labels(item: &mut Item) -> bool {
        let Some(t) = &item.task else { return false };
        let word = state_word(t).to_string();
        let holder = t.holder.as_ref().map(|h| h.to_string());
        let before = item.labels.clone();
        item.labels.insert(LABEL_TASK.to_string(), word);
        match holder {
            Some(h) => item.labels.insert(LABEL_HOLDER.to_string(), h),
            None => item.labels.remove(LABEL_HOLDER),
        };
        item.labels != before
    }

    fn emit_item(&self, ctx: &mut Ctx, ty: &str, item: &Item) -> Result<u64> {
        ctx.emit(ty, Some(&item.id), Some(&item.channel), Some(&item.thread), None, serde_json::to_value(item).expect("items serialise"))
    }

    fn emit_task(&self, ctx: &mut Ctx, ty: &str, item: &Item, extra: serde_json::Value) -> Result<u64> {
        let mut body = serde_json::json!({ "task": item });
        if let (Some(b), serde_json::Value::Object(x)) = (body.as_object_mut(), extra) {
            b.extend(x);
        }
        let holder = item.task.as_ref().and_then(|t| t.holder.clone());
        ctx.emit(ty, Some(&item.id), Some(&item.channel), Some(&item.thread), holder.as_ref(), body)
    }

    /// Save a task after a change of its fields, with its reserved labels kept and `item.labeled` when they moved.
    pub(crate) fn save_task(&self, ctx: &mut Ctx, s: &mut StoredItem) -> Result<()> {
        s.item.revision = ctx.revision();
        let moved = Board::sync_labels(&mut s.item);
        self.save(ctx, s)?;
        if moved {
            self.emit_item(ctx, core_types::ITEM_LABELED, &s.item)?;
        }
        Ok(())
    }

    /// Refuse a blocking edge from `from` to `to` that closes a cycle of blocking edges (`cycle`, with the path).
    pub(crate) fn refuse_cycle(&self, rd: &mut dyn Rd, from: &str, to: &str, ty: &str) -> Result<()> {
        let path = if from == to { Some(vec![to.to_string()]) } else { self.blocking_path(rd, to, from)? };
        if let Some(p) = path {
            let mut cycle = vec![from.to_string()];
            cycle.extend(p);
            return Err(BoardError::new(Code::Cycle, None, format!("a {ty} edge from {from} to {to} closes a cycle of blocking edges: {}", cycle.join(" → "))).with(|d| d.path = cycle));
        }
        Ok(())
    }

    /// A path of blocking edges from `start` to `target`, if there is one.
    fn blocking_path(&self, rd: &mut dyn Rd, start: &str, target: &str) -> Result<Option<Vec<String>>> {
        let mut prev: HashMap<String, String> = HashMap::new();
        let mut seen: BTreeSet<String> = BTreeSet::from([start.to_string()]);
        let mut queue = VecDeque::from([start.to_string()]);
        while let Some(n) = queue.pop_front() {
            if n == target {
                let mut path = vec![n.clone()];
                let mut cur = n;
                while let Some(p) = prev.get(&cur) {
                    path.push(p.clone());
                    cur = p.clone();
                }
                path.reverse();
                return Ok(Some(path));
            }
            if is_external(&n) {
                continue;
            }
            for e in self.edges_out_of(rd, &n)? {
                if e.blocking && seen.insert(e.to_item.clone()) {
                    prev.insert(e.to_item.clone(), n.clone());
                    queue.push_back(e.to_item);
                }
            }
        }
        Ok(None)
    }

    // ---- readiness (§5.4) ----

    /// Whether task `id` in `state` is ready now: open, and every blocking edge into it satisfied and resolvable.
    pub(crate) fn ready_now(&self, rd: &mut dyn Rd, id: &str, state: TaskState) -> Result<bool> {
        if state != TaskState::Open {
            return Ok(false);
        }
        for e in self.edges_into(rd, id)? {
            if !e.blocking {
                continue;
            }
            if is_external(&e.from_item) {
                return Ok(false);
            }
            let Ok(from) = self.load(rd, &e.from_item) else { return Ok(false) };
            let ok = match (e.edge_type.as_str(), &from.item.task) {
                (EdgeType::BLOCKS, Some(t)) => t.state == TaskState::Done,
                (EdgeType::BLOCKS, None) => false,
                (_, Some(t)) => t.state != TaskState::Open || t.ready,
                (_, None) => true,
            };
            if !ok {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Recompute readiness of `start` and, through `parent` edges, of what their waiting depends on; append
    /// `task.ready` for each task that became ready. The tasks readied.
    pub(crate) fn refresh(&self, ctx: &mut Ctx, start: Vec<String>) -> Result<Vec<String>> {
        let mut work: VecDeque<String> = start.into();
        let mut readied = vec![];
        let mut steps = 0usize;
        while let Some(id) = work.pop_front() {
            steps += 1;
            if steps > 100_000 {
                return Err(BoardError::internal("readiness did not settle"));
            }
            let Ok(mut s) = self.load(ctx, &id) else { continue };
            let Some(t) = &s.item.task else { continue };
            let ready = self.ready_now(ctx, &id, t.state)?;
            if ready == t.ready {
                continue;
            }
            task_mut(&mut s).ready = ready;
            self.save_task(ctx, &mut s)?;
            let mut rec = self.task_rec(ctx, &id)?;
            rec.ready_since = ready.then(|| ctx.revision());
            self.put_task_rec(ctx, &id, &rec)?;
            if ready {
                self.emit_task(ctx, types::TASK_READY, &s.item, serde_json::json!({}))?;
                readied.push(id.clone());
            }
            for e in self.edges_out_of(ctx, &id)? {
                if e.edge_type == EdgeType::PARENT {
                    work.push_back(e.to_item);
                }
            }
        }
        Ok(readied)
    }

    /// Move a task to `new` (saving it), append `task.state` (and `task.ready` when it is open and ready), and refresh
    /// what depends on it. A failed or canceled task posts a notice to the owner of each dependent it blocks. The
    /// tasks readied.
    pub(crate) fn set_state(&self, ctx: &mut Ctx, s: &mut StoredItem, new: TaskState, reason: &str) -> Result<Vec<String>> {
        let id = s.item.id.clone();
        let old = task_of(s).state;
        let ready = self.ready_now(ctx, &id, new)?;
        {
            let t = task_mut(s);
            t.state = new;
            t.state_reason = Some(reason.to_string());
            t.ready = ready;
            if new != TaskState::InputRequired {
                t.state_before_block = None;
            }
        }
        self.save_task(ctx, s)?;
        let mut rec = self.task_rec(ctx, &id)?;
        let was_ready = rec.ready_since.is_some();
        rec.ready_since = if ready { rec.ready_since.or(Some(ctx.revision())) } else { None };
        if new != TaskState::InputRequired {
            rec.blocked_by = None;
        }
        self.put_task_rec(ctx, &id, &rec)?;
        self.emit_task(ctx, types::TASK_STATE, &s.item, serde_json::json!({ "old_state": old.as_str(), "reason": reason }))?;
        let mut readied = vec![];
        if ready && (!was_ready || old != TaskState::Open) {
            self.emit_task(ctx, types::TASK_READY, &s.item, serde_json::json!({}))?;
            readied.push(id.clone());
        }
        let dependents: Vec<Edge> = self.edges_out_of(ctx, &id)?.into_iter().filter(|e| e.blocking).collect();
        readied.extend(self.refresh(ctx, dependents.iter().map(|e| e.to_item.clone()).collect())?);
        if matches!(new, TaskState::Failed | TaskState::Canceled) {
            for e in dependents.iter().filter(|e| e.edge_type == EdgeType::BLOCKS) {
                let Ok(d) = self.load(ctx, &e.to_item) else { continue };
                let Some(dt) = &d.item.task else { continue };
                if dt.state.is_terminal() {
                    continue;
                }
                let to: Vec<Actor> = dt.owner.iter().cloned().collect();
                let text = format!(
                    "Prerequisite {} ({:?}) is {}: it will never be done, so this task waits for ever. Remove the edge (Unlink), link another prerequisite, or cancel this task.",
                    id,
                    s.item.title,
                    new.as_str()
                );
                self.post_board_item(ctx, &d, to, text, vec![Ref::item(id.clone())])?;
            }
        }
        Ok(readied)
    }

    /// Post a notice from the board itself (`service:mascc-board`, the `observed` tier, kind `note`) as a reply in
    /// `root`'s thread, and wake its addressees at once (reason `task`).
    pub(crate) fn post_board_item(&self, ctx: &mut Ctx, root: &StoredItem, to: Vec<Actor>, text: String, refs: Vec<Ref>) -> Result<Item> {
        let item = board_item(ctx, root, to.clone(), text, refs);
        let item = self.insert(ctx, item, Some(root))?.item;
        for a in &to {
            wake_for(ctx, a, &item, reasons::TASK, true, false)?;
        }
        Ok(item)
    }

    // ---- permissions ----

    /// The owner (with `post` on the channel), or anyone with `assign` there.
    pub(crate) fn check_owner_or_assign(&self, ctx: &mut Ctx, s: &StoredItem) -> Result<()> {
        let caller = ctx.caller;
        if task_of(s).owner.as_ref() == Some(&caller.actor()) && self.check(ctx, caller, Some(&s.item.channel), Verb::Post).is_ok() {
            return Ok(());
        }
        self.check(ctx, caller, Some(&s.item.channel), Verb::Assign)
    }

    fn check_task_revision(s: &StoredItem, if_revision: Option<u64>) -> Result<()> {
        match if_revision {
            Some(r) if r != s.item.revision => Err(BoardError::conflict("revision", format!("task {} is at revision {}, not {r}", s.item.id, s.item.revision)).with(|d| d.current_revision = Some(s.item.revision))),
            _ => Ok(()),
        }
    }

    // ---- create and plan ----

    fn new_task_item(&self, ctx: &Ctx, channel: &str, d: &TaskDraft, ready: bool) -> Item {
        let id = crate::part::new_id(ctx.now_ms());
        let mut task = Task::open();
        task.ready = ready;
        task.owner = Some(d.owner.clone().unwrap_or_else(|| ctx.caller.actor()));
        task.pinned = d.pinned.clone();
        task.acceptance = d.acceptance.clone();
        task.scope = d.scope.clone();
        task.max_attempts = match d.max_attempts {
            None | Some(0) => self.settings().max_attempts,
            Some(n) => n,
        };
        let mut item = Item {
            thread: id.clone(),
            id,
            kind: kinds::TASK.to_string(),
            message_kind: None,
            channel: channel.to_string(),
            seq: 0,
            short_key: String::new(),
            reply_to: None,
            author: ctx.caller.actor(),
            tier: self.tier_of(ctx.caller),
            to: vec![],
            title: d.title.clone(),
            text: d.text.clone(),
            labels: d.labels.clone(),
            data: d.data.clone(),
            refs: d.refs.clone(),
            reactions: vec![],
            task: Some(task),
            revision: ctx.revision(),
            created_at: ctx.now_ms(),
            edited_at: None,
            deleted: false,
            hops: 0,
            proposal_status: None,
        };
        Board::sync_labels(&mut item);
        item
    }

    /// Insert one task (ready if it has no blocking edge coming), with its record; `task.ready` if ready.
    fn insert_task(&self, ctx: &mut Ctx, channel: &str, d: &TaskDraft, ready: bool) -> Result<Item> {
        self.check_blocks(ctx, &d.data)?;
        let item = self.new_task_item(ctx, channel, d, ready);
        let posted = self.insert(ctx, item, None)?;
        let rec = TaskRec { channel: channel.to_string(), ready_since: ready.then(|| ctx.revision()), blocked_by: None };
        self.put_task_rec(ctx, &posted.item.id, &rec)?;
        if ready {
            self.emit_task(ctx, types::TASK_READY, &posted.item, serde_json::json!({}))?;
        }
        Ok(posted.item)
    }

    /// Create a task in a channel (§5.1, `CreateTask`), with `blocks` edges from `needs` and a `parent` edge. Needs
    /// `post` on the channel. A need or parent that is not an item of the board fails with `not-found`.
    pub fn create_task(&self, caller: &Caller, channel: &str, d: &TaskDraft, opts: &WriteOptions) -> Result<(TaskCreated, Header)> {
        channel::parse(channel)?;
        check_draft(d)?;
        self.write(caller, idem("create_task", opts, &(channel, d)), |ctx| {
            self.check(ctx, caller, Some(channel), Verb::Post)?;
            let deps = !d.needs.is_empty() || d.parent.is_some();
            let item = self.insert_task(ctx, channel, d, !deps)?;
            let mut edges = vec![];
            for n in &d.needs {
                let n = self.resolve_id(ctx, caller, n)?;
                edges.push(self.add_edge(ctx, &n, &item.id, EdgeType::BLOCKS, None)?.0);
            }
            if let Some(p) = &d.parent {
                let p = self.resolve_id(ctx, caller, p)?;
                edges.push(self.add_edge(ctx, &p, &item.id, EdgeType::PARENT, None)?.0);
            }
            self.refresh(ctx, vec![item.id.clone()])?;
            let task = self.load(ctx, &item.id)?.item;
            Ok(Outcome::Changed(TaskCreated { task, edges }))
        })
    }

    /// Create a set of tasks and the edges among them (and to existing items) in one write (§5.5, `PlanTasks`): the
    /// plan appears whole or not at all, cycle-checked as a whole with the board's edges. Needs `post`.
    pub fn plan_tasks(&self, caller: &Caller, p: &PlanRequest, opts: &WriteOptions) -> Result<(Planned, Header)> {
        channel::parse(&p.channel)?;
        if p.tasks.is_empty() {
            return Err(BoardError::field("tasks: at least one"));
        }
        if p.tasks.len() > self.settings().max_plan {
            return Err(BoardError::too_large(format!("tasks: {}, at most {} in one plan", p.tasks.len(), self.settings().max_plan)));
        }
        let mut keys = BTreeSet::new();
        for t in &p.tasks {
            if t.key.is_empty() || t.key.len() > 128 || t.key.contains('|') {
                return Err(BoardError::field(format!("tasks[].key {:?}: 1 to 128 bytes, without '|'", t.key)));
            }
            if !keys.insert(t.key.as_str()) {
                return Err(BoardError::field(format!("tasks[].key {:?} is given twice", t.key)));
            }
            check_draft(&t.task)?;
        }
        for e in &p.edges {
            check_end("edges[].from_item", &e.from_item)?;
            check_end("edges[].to_item", &e.to_item)?;
            check_edge_type(&e.edge_type)?;
        }
        self.write(caller, idem("plan_tasks", opts, p), |ctx| {
            self.check(ctx, caller, Some(&p.channel), Verb::Post)?;
            let targets: BTreeSet<&str> = p.edges.iter().filter(|e| EdgeType::is_blocking(&e.edge_type)).map(|e| e.to_item.as_str()).collect();
            let mut ids: BTreeMap<String, String> = BTreeMap::new();
            for t in &p.tasks {
                let deps = !t.task.needs.is_empty() || t.task.parent.is_some() || targets.contains(t.key.as_str());
                let item = self.insert_task(ctx, &p.channel, &t.task, !deps)?;
                ids.insert(t.key.clone(), item.id);
            }
            // A plan's own key first, then a short key of the board (§15.4), else an id.
            let resolve = |ctx: &mut Ctx, s: &str| -> Result<String> {
                match ids.get(s) {
                    Some(id) => Ok(id.clone()),
                    None => self.resolve_id(ctx, caller, s),
                }
            };
            let mut wanted: Vec<(String, String, String)> = vec![];
            for t in &p.tasks {
                let me = ids[&t.key].clone();
                for n in &t.task.needs {
                    wanted.push((resolve(ctx, n)?, me.clone(), EdgeType::BLOCKS.to_string()));
                }
                if let Some(par) = &t.task.parent {
                    wanted.push((resolve(ctx, par)?, me.clone(), EdgeType::PARENT.to_string()));
                }
            }
            for e in &p.edges {
                wanted.push((resolve(ctx, &e.from_item)?, resolve(ctx, &e.to_item)?, e.edge_type.clone()));
            }
            let mut edges = vec![];
            for (from, to, ty) in wanted {
                let (e, existed) = self.add_edge(ctx, &from, &to, &ty, None)?;
                if !existed {
                    edges.push(e);
                }
            }
            let all: Vec<String> = p.tasks.iter().map(|t| ids[&t.key].clone()).collect();
            let touched: Vec<String> = all.iter().cloned().chain(edges.iter().map(|e| e.to_item.clone())).collect();
            self.refresh(ctx, touched)?;
            let mut tasks = vec![];
            for id in &all {
                tasks.push(self.load(ctx, id)?.item);
            }
            Ok(Outcome::Changed(Planned { ids: ids.clone(), tasks, edges }))
        })
    }

    // ---- settle, cancel, assign ----

    /// Settle a task as `done` or `failed`: the holder with its token, or the owner or `assign` without one (which
    /// ends any claim: the holder's next write fails with `claim-lost` reason `settled`).
    fn settle(&self, caller: &Caller, id: &str, to: TaskState, token: Option<u64>, result: &TaskResult, if_revision: Option<u64>) -> Result<(Settled, Header)> {
        check_result(result)?;
        // An observer (§3.2) completes a task from observed work (§6.6): with the claim's token or
        // without one (unclaimed work that landed), on `sync`. Its done is `observed`.
        let observed = to == TaskState::Done && self.tier_of(caller) == Tier::Observed;
        self.write(caller, None, |ctx| {
            let id = &self.resolve_id(ctx, caller, id)?;
            let mut s = self.load_task(ctx, id)?;
            let by_holder = match token {
                Some(tk) => {
                    self.fence_as(ctx, caller, &s, tk, observed)?;
                    true
                }
                None if observed => {
                    self.check(ctx, caller, Some(&s.item.channel), Verb::Sync)?;
                    false
                }
                None => {
                    self.check_owner_or_assign(ctx, &s)?;
                    false
                }
            };
            let state = task_of(&s).state;
            if state.is_terminal() {
                return Err(terminal_err(id, state));
            }
            Self::check_task_revision(&s, if_revision)?;
            self.check_blocks(ctx, &result.data)?;
            if task_of(&s).claim.is_some() {
                self.end_claim(ctx, &mut s, "settled")?;
            }
            {
                let t = task_mut(&mut s);
                t.result = Some(result.clone());
                if to == TaskState::Done {
                    t.verified = Some(if observed { "observed" } else { "declared" }.to_string());
                }
            }
            let reason = match (to, by_holder) {
                _ if observed => "observed",
                (TaskState::Done, true) => "completed",
                (_, true) => "failed",
                (_, false) => "owner",
            };
            let readied = self.set_state(ctx, &mut s, to, reason)?;
            Ok(Outcome::Changed(Settled { task: s.item, readied }))
        })
    }

    /// `CompleteTask` (§5.3): the task is `done` (declared), with its result; dependents whose last prerequisite it
    /// was become ready in the same write.
    pub fn complete_task(&self, caller: &Caller, id: &str, token: Option<u64>, result: &TaskResult, if_revision: Option<u64>) -> Result<(Settled, Header)> {
        self.settle(caller, id, TaskState::Done, token, result, if_revision)
    }

    /// `FailTask` (§5.3): the task is `failed`; each dependent's owner gets a notice (§5.4).
    pub fn fail_task(&self, caller: &Caller, id: &str, token: Option<u64>, result: &TaskResult, if_revision: Option<u64>) -> Result<(Settled, Header)> {
        self.settle(caller, id, TaskState::Failed, token, result, if_revision)
    }

    /// `CancelTask` (§5.3): the owner or `assign`. Ends any claim (`claim-lost` reason `canceled` for the holder).
    pub fn cancel_task(&self, caller: &Caller, id: &str, reason: Option<&str>, if_revision: Option<u64>) -> Result<(Settled, Header)> {
        if reason.is_some_and(|r| r.len() > MAX_RESULT_TEXT) {
            return Err(BoardError::too_large(format!("reason: at most {MAX_RESULT_TEXT} bytes")));
        }
        self.write(caller, None, |ctx| {
            let id = &self.resolve_id(ctx, caller, id)?;
            let mut s = self.load_task(ctx, id)?;
            self.check_owner_or_assign(ctx, &s)?;
            let state = task_of(&s).state;
            if state.is_terminal() {
                return Err(terminal_err(id, state));
            }
            Self::check_task_revision(&s, if_revision)?;
            if task_of(&s).claim.is_some() {
                self.end_claim(ctx, &mut s, "canceled")?;
            }
            if let Some(r) = reason {
                task_mut(&mut s).result = Some(TaskResult { text: r.to_string(), ..Default::default() });
            }
            let readied = self.set_state(ctx, &mut s, TaskState::Canceled, "canceled")?;
            Ok(Outcome::Changed(Settled { task: s.item, readied }))
        })
    }

    /// `AssignTask` (§5.3, §6.5): change the owner, the pin, or `max_attempts`. The owner or `assign`. The state is
    /// unchanged, except that pinning a claimed task to an actor other than its holder reassigns it: the claim ends
    /// (the holder's next write fails with `claim-lost` reason `reassigned`, and it is woken) and the task is `open`
    /// again in the same write, for the pinned actor to claim. The ended claim counts as an attempt, but the
    /// reassignment never fails the task for its attempts cap.
    pub fn assign_task(&self, caller: &Caller, id: &str, a: &AssignTask, if_revision: Option<u64>) -> Result<(Item, Header)> {
        if a.unpin && a.pinned.is_some() {
            return Err(BoardError::field("pinned and unpin: give one"));
        }
        self.write(caller, None, |ctx| {
            let id = &self.resolve_id(ctx, caller, id)?;
            let mut s = self.load_task(ctx, id)?;
            self.check_owner_or_assign(ctx, &s)?;
            let state = task_of(&s).state;
            if state.is_terminal() {
                return Err(terminal_err(id, state));
            }
            Self::check_task_revision(&s, if_revision)?;
            let before = task_of(&s).clone();
            {
                let t = task_mut(&mut s);
                if let Some(o) = &a.owner {
                    t.owner = Some(o.clone());
                }
                if let Some(p) = &a.pinned {
                    t.pinned = Some(p.clone());
                }
                if a.unpin {
                    t.pinned = None;
                }
                if let Some(n) = a.max_attempts.filter(|n| *n > 0) {
                    t.max_attempts = n;
                }
            }
            if *task_of(&s) == before {
                return Ok(Outcome::Unchanged(s.item));
            }
            let t = task_of(&s);
            let reassigned = t.pinned != before.pinned
                && match (&t.claim, &t.pinned) {
                    (Some(c), Some(p)) => *p != c.holder,
                    _ => false,
                };
            self.save_task(ctx, &mut s)?;
            self.emit_task(ctx, types::TASK_ASSIGNED, &s.item, serde_json::json!({}))?;
            if reassigned {
                self.end_claim(ctx, &mut s, "reassigned")?;
                self.set_state(ctx, &mut s, TaskState::Open, "reassigned")?;
            }
            Ok(Outcome::Changed(s.item))
        })
    }

    // ---- reads ----

    /// One task, with its claim as of now (needs `read` on its channel). Expired claims are reaped first, so a
    /// reader never sees a claim as live after its expiry (§6.4).
    pub fn task(&self, caller: &Caller, id: &str) -> Result<(Item, Header)> {
        self.reap_due()?;
        let (item, snap) = self
            .snapshot(|rd| {
                let id = &self.resolve_id(rd, caller, id)?;
                let s = self.load_task(rd, id)?;
                self.check(rd, caller, Some(&s.item.channel), Verb::Read)?;
                Ok(s.item)
            })
            .map_err(|e| self.fail(e))?;
        self.count_read();
        Ok((item, header_of(self, &snap)))
    }

    fn all_tasks(&self, rd: &mut dyn Rd) -> Result<Vec<(String, TaskRec)>> {
        let p = self.prefix(&[]);
        Ok(scan_json::<TaskRec>(rd, TASK, &p)?.into_iter().map(|(k, r)| (k[p.len()..].to_string(), r)).collect())
    }

    /// `ListTasks`: the tasks the caller may read that match `q`, newest first, and whether there are more.
    pub fn list_tasks(&self, caller: &Caller, q: &TaskQuery) -> Result<(Vec<Item>, bool, Header)> {
        let limit = match q.limit {
            0 => crate::part::DEFAULT_READ_LIMIT,
            n => n.min(crate::part::MAX_READ_LIMIT),
        };
        self.reap_due()?;
        let ((tasks, more), snap) = self
            .snapshot(|rd| {
                let grants = self.grants(rd)?;
                // Newest first by the position of the event that created each task (ids made in one millisecond are
                // not ordered).
                let mut all = vec![];
                for (id, rec) in self.all_tasks(rd)? {
                    let pos = self.load(rd, &id)?.posted_seq;
                    all.push((pos, id, rec));
                }
                all.sort_by(|a, b| b.0.cmp(&a.0));
                let before = match &q.before {
                    Some(b) => {
                        let b = self.resolve_id(rd, caller, b)?;
                        Some(self.load_task(rd, &b)?.posted_seq)
                    }
                    None => None,
                };
                let mut out = vec![];
                let mut more = false;
                let mut can: HashMap<String, bool> = HashMap::new();
                for (pos, id, rec) in all {
                    if before.is_some_and(|b| pos >= b) {
                        continue;
                    }
                    if !q.channel.is_empty() && !channel::matches_filter(&q.channel, &rec.channel) {
                        continue;
                    }
                    let ok = *can.entry(rec.channel.clone()).or_insert_with(|| self.check_with(&grants, caller, Some(&rec.channel), Verb::Read).is_ok());
                    if !ok {
                        continue;
                    }
                    let item = self.load(rd, &id)?.item;
                    let t = item.task.as_ref().expect("a task");
                    if (!q.states.is_empty() && !q.states.contains(&t.state))
                        || q.owner.as_ref().is_some_and(|o| t.owner.as_ref() != Some(o))
                        || q.holder.as_ref().is_some_and(|h| t.holder.as_ref() != Some(h))
                        || !labels_match(&q.labels, &item.labels)
                    {
                        continue;
                    }
                    if out.len() == limit {
                        more = true;
                        break;
                    }
                    out.push(item);
                }
                Ok((out, more))
            })
            .map_err(|e| self.fail(e))?;
        self.count_read();
        Ok((tasks, more, header_of(self, &snap)))
    }

    /// The ready tasks in `rd` the caller may claim, oldest ready first: channel `prefix` (empty: all), labels.
    pub(crate) fn ready_in(&self, rd: &mut dyn Rd, caller: &Caller, prefix: &str, labels: &[String]) -> Result<Vec<Item>> {
        let grants = self.grants(rd)?;
        let me = caller.actor();
        let mut cands: Vec<(u64, String)> = vec![];
        let mut can: HashMap<String, bool> = HashMap::new();
        for (id, rec) in self.all_tasks(rd)? {
            let Some(since) = rec.ready_since else { continue };
            if !prefix.is_empty() && !channel::matches_filter(prefix, &rec.channel) {
                continue;
            }
            let ok = *can.entry(rec.channel.clone()).or_insert_with(|| self.check_with(&grants, caller, Some(&rec.channel), Verb::Claim).is_ok() && self.check_with(&grants, caller, Some(&rec.channel), Verb::Read).is_ok());
            if ok {
                cands.push((since, id));
            }
        }
        let mut loaded = vec![];
        for (since, id) in cands {
            let s = self.load(rd, &id)?;
            loaded.push((since, s.posted_seq, s.item));
        }
        // Oldest ready first; of tasks readied in one write, the older first.
        loaded.sort_by_key(|(since, pos, _)| (*since, *pos));
        let mut out = vec![];
        for (_, _, item) in loaded {
            let t = item.task.as_ref().expect("a task");
            if t.state != TaskState::Open || !t.ready || t.pinned.as_ref().is_some_and(|p| *p != me) || !labels_match(labels, &item.labels) {
                continue;
            }
            out.push(item);
        }
        Ok(out)
    }

    /// `ReadyTasks` (§5.4): the ready tasks the caller may claim (its grants, `for`), oldest ready first, in a
    /// channel or under a prefix ending in `/` (empty: all), with label filters.
    pub fn ready_tasks(&self, caller: &Caller, channel: &str, labels: &[String], limit: usize) -> Result<(Vec<Item>, Header)> {
        let limit = match limit {
            0 => crate::part::DEFAULT_READ_LIMIT,
            n => n.min(crate::part::MAX_READ_LIMIT),
        };
        self.reap_due()?;
        let (mut items, snap) = self.snapshot(|rd| self.ready_in(rd, caller, channel, labels)).map_err(|e| self.fail(e))?;
        items.truncate(limit);
        self.count_read();
        Ok((items, header_of(self, &snap)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leases_are_clamped_to_the_bounds() {
        let s = TaskSettings::default();
        assert_eq!(s.grant_lease(None), 300_000);
        assert_eq!(s.grant_lease(Some(0)), 300_000);
        assert_eq!(s.grant_lease(Some(1)), 30_000);
        assert_eq!(s.grant_lease(Some(-5)), 30_000);
        assert_eq!(s.grant_lease(Some(86_400_000)), 3_600_000);
        assert_eq!(s.grant_lease(Some(60_000)), 60_000);
    }

    #[test]
    fn state_words_and_label_filters() {
        let mut t = Task::open();
        assert_eq!(state_word(&t), "waiting");
        t.ready = true;
        assert_eq!(state_word(&t), "ready");
        t.state = TaskState::InputRequired;
        assert_eq!(state_word(&t), "input_required");
        let l: BTreeMap<String, String> = [("a".to_string(), "1".to_string())].into();
        assert!(labels_match(&["a".into(), "a=1".into()], &l));
        assert!(!labels_match(&["a=2".into()], &l));
        assert!(labels_match(&[], &l));
        assert!(EdgeType::is_blocking("blocks") && EdgeType::is_blocking("parent") && !EdgeType::is_blocking("related") && !EdgeType::is_blocking("whatever"));
    }
}
