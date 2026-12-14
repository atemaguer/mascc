//! The work layer (spec/board.md §1.5, §5, §6): tasks, readiness, plans, claims and `mascc task run`, beside the
//! messaging core. It uses only the crate's public API and the part API (`crate::part`): its records are its own
//! tables, it runs in the core's write through the hooks of [`WorkPart`], and it never reads the core's tables
//! (`layers.rs` checks both ways). It could move to its own crate; there its `impl Board` blocks would become an
//! extension trait.
//!
//! | File | What |
//! |---|---|
//! | `model.rs` | the task fields of an item (`Task`, `TaskState`, `TaskResult`, `Acceptance`, `Claim`), kind `task` |
//! | `tasks.rs` | tasks, readiness, plans, settle, assign, the reads |
//! | `claims.rs` | claims on the kernel's leases, renew, release, block, the reaper |
//! | `run.rs` | `mascc task run` as a library function |
//! | this file | the work part: its hooks into the core, its event types, wake reasons and digest section |

pub(crate) mod claims;
#[cfg(test)]
mod inbox_tests;
pub(crate) mod model;
pub(crate) mod run;
pub(crate) mod tasks;

use crate::model::{Actor, Item, ThreadInfo};
use crate::part::{BoardError, Code, Ctx, Edge, Event, Filter, Origin, Part, Result};
use model::TaskState;

/// The work layer's event types (§8.2).
pub mod types {
    pub const TASK_STATE: &str = "mascc.board.task.state.v1";
    pub const TASK_READY: &str = "mascc.board.task.ready.v1";
    pub const TASK_ASSIGNED: &str = "mascc.board.task.assigned.v1";
    pub const CLAIM_TAKEN: &str = "mascc.board.claim.taken.v1";
    pub const CLAIM_PROGRESS: &str = "mascc.board.claim.progress.v1";
    pub const CLAIM_RELEASED: &str = "mascc.board.claim.released.v1";
    pub const CLAIM_EXPIRED: &str = "mascc.board.claim.expired.v1";
    /// The prefix of the task events, whose body carries the task under `task`.
    pub(crate) const TASK_PREFIX: &str = "mascc.board.task.";
}

/// The work layer's wake reasons (§7.5).
pub mod reasons {
    /// At a claim: the task's root, at once (the name is kept from when a `brief` kind delegated a task).
    pub const BRIEF: &str = "brief";
    /// A task event: its prerequisite failed, its claim was lost, a task it owns failed or needs it.
    pub const TASK: &str = "task";
}

/// The work layer's digest section (§7.6): the items of tasks the actor owns, holds or is pinned to.
pub const SECTION_TASKS: &str = "tasks";

/// Claims taken (a metering counter, §9.5).
pub const CLAIMS_TAKEN: &str = "claims_taken";

/// The terminal-task error (§5.3): terminal tasks are immutable.
pub(crate) fn terminal_err(id: &str, state: TaskState) -> BoardError {
    BoardError::new(Code::Terminal, Some(state.as_str()), format!("task {id} is {}: terminal tasks are immutable", state.as_str())).with(|d| d.state = Some(state.as_str().to_string()))
}

/// The work part: its hooks into the core's writes, reads and inbox.
pub(crate) struct WorkPart;

impl Part for WorkPart {
    fn name(&self) -> &'static str {
        "tasks"
    }

    fn tables(&self) -> &'static [&'static str] {
        &[tasks::TASK, claims::CLAIM, claims::LIVE]
    }

    /// A reply carrying a claimant's token is fenced (§6.2).
    fn before_reply(&self, ctx: &mut Ctx, root: &str, token: Option<u64>) -> Result<()> {
        match token {
            Some(t) => ctx.board.fence_in_thread(ctx, root, t),
            None => Ok(()),
        }
    }

    /// Terminal tasks are immutable (§5.3): no edit, no label change.
    fn before_change(&self, item: &Item) -> Result<()> {
        match &item.task {
            Some(t) if t.state.is_terminal() => Err(terminal_err(&item.id, t.state)),
            _ => Ok(()),
        }
    }

    /// A task is canceled, not deleted.
    fn before_delete(&self, item: &Item) -> Result<()> {
        match &item.task {
            Some(t) => Err(BoardError::new(Code::WrongState, Some(t.state.as_str()), format!("{} is a task: cancel it instead of deleting it", item.id)).with(|d| d.state = Some(t.state.as_str().to_string()))),
            None => Ok(()),
        }
    }

    /// No blocking edge into a terminal task.
    fn before_link(&self, target: &Item, _edge_type: &str, blocking: bool) -> Result<()> {
        match &target.task {
            Some(t) if blocking && t.state.is_terminal() => Err(terminal_err(&target.id, t.state)),
            _ => Ok(()),
        }
    }

    /// No cycle among blocking edges (§2.5).
    fn check_new_edge(&self, ctx: &mut Ctx, from: &str, to: &str, edge_type: &str, blocking: bool) -> Result<()> {
        if blocking {
            ctx.board.refuse_cycle(ctx, from, to, edge_type)?;
        }
        Ok(())
    }

    /// A blocking edge into a terminal task stays.
    fn before_unlink(&self, target: &Item, e: &Edge) -> Result<()> {
        match &target.task {
            Some(t) if e.blocking && t.state.is_terminal() => Err(terminal_err(&e.to_item, t.state)),
            _ => Ok(()),
        }
    }

    /// An answer to the ask that blocked a task returns it (§5.3).
    fn after_post(&self, ctx: &mut Ctx, item: &Item, parent: Option<&Item>) -> Result<()> {
        tasks::on_item_posted(ctx, item, parent)
    }

    /// Readiness follows blocking edges (§5.4).
    fn edge_changed(&self, ctx: &mut Ctx, e: &Edge) -> Result<Vec<String>> {
        if !e.blocking {
            return Ok(vec![]);
        }
        ctx.board.refresh(ctx, vec![e.to_item.clone()])
    }

    fn board_deleting(&self, ctx: &mut Ctx) -> Result<()> {
        ctx.board.drop_claim_leases(ctx)
    }

    fn edge_blocking(&self, edge_type: &str) -> bool {
        crate::EdgeType::is_blocking(edge_type)
    }

    fn thread_info(&self, info: &mut ThreadInfo) {
        info.task_state = info.root.task.as_ref().map(|t| t.state);
    }

    fn event_item_key(&self, event_type: &str) -> Option<&'static str> {
        event_type.starts_with(types::TASK_PREFIX).then_some("task")
    }

    fn threads_filter(&self, req: &crate::ThreadsRequest) -> bool {
        !req.task_states.is_empty()
    }

    /// `ThreadsRequest.task_states`: the threads whose root is a task in one of them.
    fn thread_admits(&self, req: &crate::ThreadsRequest, root: &Item) -> bool {
        req.task_states.is_empty() || root.task.as_ref().is_some_and(|t| req.task_states.contains(&t.state))
    }

    /// `task_states`: `task.state` events of tasks entering one of them.
    fn filter_admits(&self, f: &Filter, e: &Event) -> bool {
        if f.task_states.is_empty() {
            return true;
        }
        let state = || e.data.get("task")?.get("task")?.get("state")?.as_str().and_then(TaskState::parse);
        e.event_type == types::TASK_STATE && state().is_some_and(|s| f.task_states.contains(&s))
    }

    /// A task originates the chains in its thread; its owner is told of brakes (§7.7).
    fn origin(&self, root: &Item) -> Option<Origin> {
        root.is_task().then(|| Origin { owner: root.task.as_ref().and_then(|t| t.owner.clone()) })
    }

    fn digest_sections(&self) -> &'static [&'static str] {
        &[SECTION_TASKS]
    }

    fn digest_section(&self, me: &Actor, i: &Item) -> Option<&'static str> {
        let t = i.task.as_ref()?;
        [&t.owner, &t.holder, &t.pinned].iter().any(|a| a.as_ref() == Some(me)).then_some(SECTION_TASKS)
    }
}
