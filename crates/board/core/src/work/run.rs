//! `mascc task run` as a library function (spec/board.md §6.7): claim a task, renew the claim while the work runs
//! (carrying its progress and phase up, and cancellation down), and settle by the work's outcome.
//!
//! The command line wraps a process around [`run`]: its work closure starts the command with `MASCC_BOARD_TASK` and
//! `MASCC_BOARD_TASK_TOKEN` in its environment, waits for it, and maps its exit code to `Ok` (0) or `Err` (the last lines of
//! its output); [`RunOptions::on_lost`] is where it stops the command (SIGTERM, then SIGKILL).

use super::claims::{ClaimRequest, Renew, MAX_PROGRESS};
use super::model::{Claim, TaskResult, TaskState};
use super::tasks::Settled;
use crate::model::Item;
use crate::part::{Board, BoardError, Caller, Code, Result, WriteOptions};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// A callback for a lost claim.
pub type OnLost = Arc<dyn Fn(&BoardError) + Send + Sync>;

/// How [`run`] claims and renews.
#[derive(Clone)]
pub struct RunOptions {
    pub claim: ClaimRequest,
    /// The claim's idempotency key, so that a retried run takes the same claim.
    pub idempotency_key: Option<String>,
    /// How often to renew. None: a third of the granted lease (the answer's `renew_after_ms` is 0.8 of it; a third
    /// leaves two more tries before the lease runs out).
    pub renew_every: Option<Duration>,
    /// Called once, from the renewing thread, when the claim is lost (`claim-lost`): stop the work here.
    pub on_lost: Option<OnLost>,
    /// On success, hand the work in (`in_review`, no claim, §6.4) instead of completing the task: for work that is
    /// not done until a check (a landing, a review) observes it.
    pub hand_in: bool,
}

impl RunOptions {
    pub fn new(claim: ClaimRequest) -> RunOptions {
        RunOptions { claim, idempotency_key: None, renew_every: None, on_lost: None, hand_in: false }
    }
}

impl std::fmt::Debug for RunOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunOptions").field("claim", &self.claim).field("renew_every", &self.renew_every).field("hand_in", &self.hand_in).finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Shared {
    /// Set when the work returned: the renewer stops.
    done: bool,
    lost: Option<BoardError>,
    progress: Option<String>,
    phase: Option<TaskState>,
    renewals: u64,
}

/// What the work sees: its task and claim, a way to report progress up, and whether the claim was lost.
pub struct RunContext {
    task: Item,
    claim: Claim,
    shared: Arc<(Mutex<Shared>, Condvar)>,
}

impl RunContext {
    pub fn task(&self) -> &Item {
        &self.task
    }

    pub fn claim(&self) -> &Claim {
        &self.claim
    }

    /// The fencing token, for the work's own writes as the claimant (`MASCC_BOARD_TASK_TOKEN`).
    pub fn token(&self) -> u64 {
        self.claim.token
    }

    fn with<T>(&self, f: impl FnOnce(&mut Shared) -> T) -> T {
        let (m, cv) = &*self.shared;
        let out = f(&mut m.lock().unwrap_or_else(|e| e.into_inner()));
        cv.notify_all();
        out
    }

    /// Progress for the next renewal to carry up (the last one given wins).
    pub fn progress(&self, text: impl Into<String>) {
        let t = text.into();
        self.with(|s| s.progress = Some(t));
    }

    /// A phase (`Active`, `InReview`) for the next renewal to carry up.
    pub fn phase(&self, phase: TaskState) {
        self.with(|s| s.phase = Some(phase));
    }

    /// The `claim-lost` error, once a renewal got one: stop working.
    pub fn lost(&self) -> Option<BoardError> {
        self.with(|s| s.lost.clone())
    }

    /// Wait up to `timeout` for the claim to be lost; whether it was.
    pub fn wait_lost(&self, timeout: Duration) -> bool {
        let (m, cv) = &*self.shared;
        let g = m.lock().unwrap_or_else(|e| e.into_inner());
        let (g, _) = cv.wait_timeout_while(g, timeout, |s| s.lost.is_none()).unwrap_or_else(|e| e.into_inner());
        g.lost.is_some()
    }

    /// How many renewals succeeded so far.
    pub fn renewals(&self) -> u64 {
        self.with(|s| s.renewals)
    }
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum RunOutcome {
    /// The work succeeded: the task is done (declared).
    Completed(Settled),
    /// The work succeeded and was handed in ([`RunOptions::hand_in`]): the task is `in_review` with no claim.
    HandedIn(Item),
    /// The work failed: the task is failed with its result.
    Failed(Settled),
    /// The claim was lost (`claim-lost`) while the work ran or when it settled: nothing was settled.
    Lost { task: String, error: BoardError },
}

/// Claim a task with `opts.claim`, run `work` while a thread renews the claim, and settle by its outcome: `Ok`
/// completes the task with the result (or hands it in, [`RunOptions::hand_in`], its text the task's progress), `Err`
/// fails it with the result (§6.7). A renewal that gets `claim-lost` calls
/// `on_lost` and is visible to the work ([`RunContext::lost`]); the run then settles nothing and answers
/// [`RunOutcome::Lost`]. An error claiming (`not-claimable`, ...) is returned as is.
pub fn run<F>(board: &Board, caller: &Caller, opts: &RunOptions, work: F) -> Result<RunOutcome>
where
    F: FnOnce(&RunContext) -> std::result::Result<TaskResult, TaskResult>,
{
    let wopts = WriteOptions { idempotency_key: opts.idempotency_key.clone(), ..Default::default() };
    let (claimed, _) = board.claim_task(caller, &opts.claim, &wopts)?;
    let (task_id, token) = (claimed.task.id.clone(), claimed.claim.token);
    let every = opts.renew_every.unwrap_or_else(|| Duration::from_millis((claimed.claim.lease_ms / 3).max(10) as u64));
    let shared: Arc<(Mutex<Shared>, Condvar)> = Arc::default();
    let ctx = RunContext { task: claimed.task, claim: claimed.claim, shared: shared.clone() };
    let outcome = std::thread::scope(|scope| {
        let renewer = scope.spawn(|| loop {
            let (m, cv) = &*shared;
            let g = m.lock().unwrap_or_else(|e| e.into_inner());
            let (mut g, _) = cv.wait_timeout_while(g, every, |s| !s.done).unwrap_or_else(|e| e.into_inner());
            if g.done {
                return;
            }
            let r = Renew { lease_ms: opts.claim.lease_ms, progress: g.progress.take(), phase: g.phase.take() };
            drop(g);
            match board.renew_claim(caller, &task_id, token, &r) {
                Ok(_) => m.lock().unwrap_or_else(|e| e.into_inner()).renewals += 1,
                Err(e) if e.code == Code::ClaimLost => {
                    m.lock().unwrap_or_else(|e| e.into_inner()).lost = Some(e.clone());
                    cv.notify_all();
                    if let Some(f) = &opts.on_lost {
                        f(&e);
                    }
                    return;
                }
                // A phase the task cannot take, a store that is busy: keep the claim alive and try again next time.
                Err(_) => {
                    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                    if g.progress.is_none() {
                        g.progress = r.progress;
                    }
                }
            }
        });
        let out = work(&ctx);
        ctx.with(|s| s.done = true);
        let _ = renewer.join();
        out
    });
    if let Some(error) = ctx.lost() {
        return Ok(RunOutcome::Lost { task: task_id, error });
    }
    if let (true, Ok(r)) = (opts.hand_in, &outcome) {
        let text = (!r.text.is_empty()).then(|| last_bytes(&r.text, MAX_PROGRESS));
        return match board.hand_in(caller, &task_id, token, text) {
            Ok((item, _)) => Ok(RunOutcome::HandedIn(item)),
            Err(e) if e.code == Code::ClaimLost => Ok(RunOutcome::Lost { task: task_id, error: e }),
            Err(e) => Err(e),
        };
    }
    let settled = match &outcome {
        Ok(r) => board.complete_task(caller, &task_id, Some(token), r, None),
        Err(r) => board.fail_task(caller, &task_id, Some(token), r, None),
    };
    match settled {
        Ok((s, _)) if outcome.is_ok() => Ok(RunOutcome::Completed(s)),
        Ok((s, _)) => Ok(RunOutcome::Failed(s)),
        Err(e) if e.code == Code::ClaimLost => Ok(RunOutcome::Lost { task: task_id, error: e }),
        Err(e) => Err(e),
    }
}

/// The last `max` bytes of `s`, cut at a character boundary.
fn last_bytes(s: &str, max: usize) -> &str {
    let mut at = s.len().saturating_sub(max);
    while !s.is_char_boundary(at) {
        at += 1;
    }
    &s[at..]
}
