//! Claims (spec/board.md §6) on the kernel's leases: one winner, idempotent retries, fencing tokens (the revision at
//! acquisition), server-timed leases with renewals that carry progress up and cancellation down, the cap on a
//! claim's length (`max_claim_ms`), expiry by a reaper that writes ordinary events, release, and the attempts cap.
//!
//! # How a claim lies in the kernel
//!
//! A claim is the kernel lease `board/<project>|<board>/<task>`, held by the claimant's actor name; its token is the
//! lease's (the revision of the transaction that took it). The kernel decides whether the lease is live, by the
//! store's clock alone. The board adds:
//!
//! | Table | Key after the scope | Value |
//! |---|---|---|
//! | `board.claim` | `<task>|<token>` | every claim ever taken, with how it ended: the reason of `claim-lost` (§6.2) |
//! | `board.claim.live` | `<task>` | the task's live claim: its token and its cap (`max_claim_ms` after it was taken) |
//!
//! A claim ends at the earlier of its lease's expiry and its cap. A bare heartbeat (no progress, no phase) extends
//! the lease with [`mascc_kernel::Store::touch_lease`], which takes no revision and appends nothing (§6.3); the
//! `expires_at` stored in the task is then older than the lease's, so every read through the task calls shows the
//! lease's ([`Board::task`], [`Board::list_tasks`]).

use super::model::{Claim, TaskState};
use super::tasks::{board_caller, header_of, idem, task_mut, task_of, wrong_state, AskDraft, Blocked};
use super::{reasons, types, CLAIMS_TAKEN};
use crate::events::{Filter, WaitOptions};
use crate::model::{kinds, message_kinds, Actor, Item, Tier};
use crate::part::{
    check_client_labels, check_refs, check_text, check_to, get_json, num, request_of, scan_json, set_origin, wake_for, Board, BoardError, Caller, Code, Ctx, Header, Outcome, Rd, Result, StoredItem,
    WriteOptions,
};
use mascc_identity::Verb;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(crate) const CLAIM: &str = "board.claim";
pub(crate) const LIVE: &str = "board.claim.live";
/// The most bytes of a renewal's progress (§6.3).
pub const MAX_PROGRESS: usize = 1_024;

/// Which task `ClaimTask` claims (§6.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ClaimTarget {
    /// This task.
    Task(String),
    /// The oldest ready task the caller may claim in this channel, or under this prefix ending in `/` (empty: any).
    ReadyIn(String),
}

/// `ClaimTask` (§6.1). Build with [`ClaimRequest::task`] or [`ClaimRequest::ready_in`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClaimRequest {
    pub target: ClaimTarget,
    /// With `ReadyIn`: only tasks with these labels (`key=value`, or `key`).
    pub labels: Vec<String>,
    /// The lease asked for; None: the board's default. Clamped to the bounds (§4.3).
    pub lease_ms: Option<i64>,
    /// With `ReadyIn`: wait up to this long for a ready task (clamped to 5 minutes).
    pub wait_ms: Option<i64>,
}

impl ClaimRequest {
    pub fn task(id: impl Into<String>) -> ClaimRequest {
        ClaimRequest { target: ClaimTarget::Task(id.into()), labels: vec![], lease_ms: None, wait_ms: None }
    }

    pub fn ready_in(channel: impl Into<String>) -> ClaimRequest {
        ClaimRequest { target: ClaimTarget::ReadyIn(channel.into()), labels: vec![], lease_ms: None, wait_ms: None }
    }

    pub fn lease_ms(mut self, ms: i64) -> ClaimRequest {
        self.lease_ms = Some(ms);
        self
    }

    pub fn wait_ms(mut self, ms: i64) -> ClaimRequest {
        self.wait_ms = Some(ms);
        self
    }
}

/// The answer of `ClaimTask`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Claimed {
    pub task: Item,
    pub claim: Claim,
}

/// `RenewClaim` (§6.3): the heartbeat. With neither `progress` nor a new `phase` it is not an event and takes no
/// revision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Renew {
    /// None: the board's default; clamped to the bounds.
    pub lease_ms: Option<i64>,
    /// Progress up: at most 1,024 bytes, kept on the task for the next holder.
    pub progress: Option<String>,
    /// `Active` or `InReview` (§5.3).
    pub phase: Option<TaskState>,
}

/// The answer of `RenewClaim`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Renewed {
    pub claim: Claim,
    pub state: TaskState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClaimRec {
    claim: Claim,
    cap_at: i64,
    #[serde(default)]
    ended: Option<String>,
    #[serde(default)]
    ended_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LiveRec {
    token: u64,
    cap_at: i64,
}

fn claim_lost(reason: &str, holder: Option<&Actor>, message: String) -> BoardError {
    BoardError::new(Code::ClaimLost, Some(reason), message).with(|d| d.holder = holder.map(|h| h.to_string()))
}

/// Whether `caller` writes as the claim's `holder` (§6.2): it is the holder, or a profile of the holder's principal when
/// the holder writes without one (a profile acts for its principal, §9.1: the command `mascc task run` starts may write
/// under its own profile). Another profile of the principal, or the principal on a profile's claim, is not the holder.
fn acts_for(caller: &Actor, holder: &Actor) -> bool {
    caller == holder || (holder.profile.is_none() && caller.principal == holder.principal)
}

fn not_claimable(reason: &str, message: String) -> BoardError {
    BoardError::new(Code::NotClaimable, Some(reason), message)
}

impl Board {
    pub(crate) fn lease_name(&self, task: &str) -> String {
        format!("board/{}/{}", self.scope(), task)
    }

    fn read_lease(&self, rd: &mut dyn Rd, task: &str) -> Result<Option<mascc_kernel::Lease>> {
        match rd.get_raw(mascc_kernel::lease::LEASE_TABLE, &self.lease_name(task))? {
            Some(v) => Ok(Some(serde_json::from_slice(&v).map_err(|e| BoardError::internal(format!("lease of {task}: {e}")))?)),
            None => Ok(None),
        }
    }

    fn claim_rec(&self, rd: &mut dyn Rd, task: &str, token: u64) -> Result<Option<ClaimRec>> {
        get_json(rd, CLAIM, &self.key(&[task, &num(token)]))
    }

    fn live_rec(&self, rd: &mut dyn Rd, task: &str) -> Result<Option<LiveRec>> {
        get_json(rd, LIVE, &self.key(&[task]))
    }

    /// When the claim ends: the earlier of its lease's expiry and its cap; `i64::MIN` if its lease is gone.
    fn claim_end(&self, rd: &mut dyn Rd, claim: &Claim, cap_at: i64) -> Result<i64> {
        Ok(match self.read_lease(rd, &claim.task)? {
            Some(l) if l.token == claim.token => l.expires_at_ms.min(cap_at),
            _ => i64::MIN,
        })
    }

    /// The item's claim as of now, from its lease: a bare heartbeat (§6.3) moves the lease's expiry without a revision,
    /// so the claim stored on the item (from when it was taken, or last written) is not it. Every load of an item goes
    /// through here, so reads, writes and the bodies of the events they append all carry the current expiry.
    pub(crate) fn refresh_claim(&self, rd: &mut dyn Rd, item: &mut Item) -> Result<()> {
        let Some(c) = item.task.as_mut().and_then(|t| t.claim.as_mut()) else { return Ok(()) };
        let Some(live) = self.live_rec(rd, &item.id)?.filter(|l| l.token == c.token) else { return Ok(()) };
        if let Some(l) = self.read_lease(rd, &item.id)?.filter(|l| l.token == c.token) {
            c.expires_at = l.expires_at_ms.min(live.cap_at);
            c.lease_ms = l.ttl_ms.min(live.cap_at - (l.expires_at_ms - l.ttl_ms));
            c.renew_after_ms = c.lease_ms * 8 / 10;
            c.capped = l.expires_at_ms >= live.cap_at;
        }
        Ok(())
    }

    /// Check a claimant's write (§6.2): `token` is the task's current, unexpired claim's, and the caller is its holder
    /// with `claim` on the channel. Otherwise `claim-lost` with the reason; the write writes nothing.
    pub(crate) fn fence(&self, rd: &mut dyn Rd, caller: &Caller, s: &StoredItem, token: u64) -> Result<Claim> {
        self.fence_as(rd, caller, s, token, false)
    }

    /// [`Board::fence`]; with `observer_ok`, an observer (§3.2) with `sync` on the channel passes in the
    /// holder's place: it renews and settles on the holder's behalf from observed work (§6.6).
    pub(crate) fn fence_as(&self, rd: &mut dyn Rd, caller: &Caller, s: &StoredItem, token: u64, observer_ok: bool) -> Result<Claim> {
        let id = &s.item.id;
        let t = task_of(s);
        let holder = t.holder.as_ref();
        let Some(rec) = self.claim_rec(rd, id, token)? else {
            return Err(claim_lost("stale", holder, format!("token {token} was never a claim of task {id}")));
        };
        if let Some(how) = &rec.ended {
            return Err(claim_lost(how, holder, format!("the claim {token} of task {id} ended ({how})")));
        }
        let Some(claim) = t.claim.clone().filter(|c| c.token == token) else {
            return Err(claim_lost("stale", holder, format!("token {token} is not the current claim of task {id}")));
        };
        let now = self.now_ms();
        if now >= self.claim_end(rd, &claim, rec.cap_at)? {
            return Err(claim_lost("expired", holder, format!("the claim {token} of task {id} expired")));
        }
        if observer_ok && self.tier_of(caller) == Tier::Observed {
            self.check(rd, caller, Some(&s.item.channel), Verb::Sync)?;
            return Ok(claim);
        }
        if !acts_for(&caller.actor(), &claim.holder) {
            return Err(claim_lost("taken", Some(&claim.holder), format!("the claim {token} of task {id} is {}'s, not {}'s", claim.holder, caller.actor())));
        }
        self.check(rd, caller, Some(&s.item.channel), Verb::Claim)?;
        Ok(claim)
    }

    /// A reply into a task's thread that carries a token (§6.2).
    pub(crate) fn fence_in_thread(&self, ctx: &mut Ctx, thread: &str, token: u64) -> Result<()> {
        let caller = ctx.caller;
        let root = self.load(ctx, thread)?;
        if !root.item.is_task() {
            return Err(claim_lost("stale", None, format!("{thread} is not a task: token {token} claims nothing there")));
        }
        self.fence(ctx, caller, &root, token).map(|_| ())
    }

    /// End the task's claim in this write: release or expire its lease, record how it ended, append `claim.released`
    /// (or `claim.expired`). The task is changed but not saved: the caller moves it on with `set_state`.
    pub(crate) fn end_claim(&self, ctx: &mut Ctx, s: &mut StoredItem, how: &str) -> Result<Claim> {
        let id = s.item.id.clone();
        let claim = {
            let t = task_mut(s);
            t.holder = None;
            t.claim.take().ok_or_else(|| BoardError::internal(format!("task {id} has no claim to end")))?
        };
        let name = self.lease_name(&id);
        if let Some(l) = ctx.lease(&name)? {
            if l.token == claim.token {
                if l.expired_at(ctx.now_ms()) {
                    ctx.expire_lease(&name)?;
                } else {
                    ctx.release_lease(&name, claim.token)?;
                }
            }
        }
        let rk = self.key(&[&id, &num(claim.token)]);
        if let Some(mut rec) = get_json::<ClaimRec>(ctx, CLAIM, &rk)? {
            rec.claim = claim.clone();
            rec.ended = Some(how.to_string());
            rec.ended_at = Some(ctx.now_ms());
            ctx.put(CLAIM, &rk, &rec)?;
        }
        ctx.delete(LIVE, &self.key(&[&id]))?;
        set_origin(ctx, &claim.holder, None)?;
        if how != "released" && !acts_for(&ctx.caller.actor(), &claim.holder) {
            // Its claim was lost (§7.5 reason `task`): the holder is told at once, not at its next write. Not when the
            // holder ended it itself (settled or canceled it, or a profile acting for it did, §6.2): it knows.
            wake_for(ctx, &claim.holder, &s.item, reasons::TASK, false, false)?;
        }
        let ty = if how == "expired" { types::CLAIM_EXPIRED } else { types::CLAIM_RELEASED };
        ctx.emit(ty, Some(&id), Some(&s.item.channel), Some(&s.item.thread), Some(&claim.holder), serde_json::json!({ "claim": claim, "reason": how }))?;
        Ok(claim)
    }

    /// After a claim ended by expiry or release: open again (ready if its prerequisites hold), with its thread and
    /// progress; or `failed` (reason `attempts`) with a notice to its owner once `attempts` reached `max_attempts`.
    fn reopen(&self, ctx: &mut Ctx, s: &mut StoredItem, how: &str) -> Result<Vec<String>> {
        let t = task_of(s);
        if t.attempts >= t.max_attempts {
            let (attempts, owner) = (t.attempts, t.owner.clone());
            let readied = self.set_state(ctx, s, TaskState::Failed, "attempts")?;
            let text = format!(
                "Task {} ({:?}) failed: its claims ended without it settled {attempts} times (max_attempts {attempts}); the last one {how}. Create a follow-up task, or raise max_attempts before the next time.",
                s.item.id, s.item.title
            );
            self.post_board_item(ctx, s, owner.into_iter().collect(), text, vec![])?;
            return Ok(readied);
        }
        self.set_state(ctx, s, TaskState::Open, how)
    }

    /// Expire the task's claim in this write if it is due; whether it was.
    fn expire_if_due(&self, ctx: &mut Ctx, id: &str) -> Result<bool> {
        let Some(live) = self.live_rec(ctx, id)? else { return Ok(false) };
        let mut s = self.load(ctx, id)?;
        let Some(claim) = s.item.task.as_ref().and_then(|t| t.claim.clone()) else { return Ok(false) };
        if claim.token != live.token || ctx.now_ms() < self.claim_end(ctx, &claim, live.cap_at)? {
            return Ok(false);
        }
        self.end_claim(ctx, &mut s, "expired")?;
        self.reopen(ctx, &mut s, "expired")?;
        Ok(true)
    }

    /// Expire every due claim of the board in this write; the tasks.
    fn expire_all_due(&self, ctx: &mut Ctx) -> Result<Vec<String>> {
        let p = self.prefix(&[]);
        let live: Vec<String> = scan_json::<LiveRec>(ctx, LIVE, &p)?.into_iter().map(|(k, _)| k[p.len()..].to_string()).collect();
        let mut out = vec![];
        for id in live {
            if self.expire_if_due(ctx, &id)? {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// Whether any live claim is due, read without writing.
    fn any_due(&self) -> Result<bool> {
        let (due, _) = self.snapshot(|rd| {
            let p = self.prefix(&[]);
            let now = self.now_ms();
            for (k, live) in scan_json::<LiveRec>(rd, LIVE, &p)? {
                let id = &k[p.len()..];
                let end = match self.read_lease(rd, id)? {
                    Some(l) if l.token == live.token => l.expires_at_ms.min(live.cap_at),
                    _ => i64::MIN,
                };
                if now >= end {
                    return Ok(true);
                }
            }
            Ok(false)
        })?;
        Ok(due)
    }

    /// The reaper (§6.4): end every claim of the board whose lease expired or reached its cap, as ordinary events
    /// (`claim.expired`, `task.state`, `task.ready`) in one write by the board itself (`service:mascc`). The task is
    /// open again with its thread and progress, or failed past its attempts cap. Takes no revision when nothing is
    /// due. The tasks whose claims it ended.
    pub fn reap_expired_claims(&self) -> Result<Vec<String>> {
        if !self.any_due()? {
            return Ok(vec![]);
        }
        let caller = board_caller();
        let (ids, _) = self.write(&caller, None, |ctx| {
            let ids = self.expire_all_due(ctx)?;
            Ok(if ids.is_empty() { Outcome::Unchanged(ids) } else { Outcome::Changed(ids) })
        })?;
        Ok(ids)
    }

    pub(crate) fn reap_due(&self) -> Result<()> {
        self.reap_expired_claims().map(|_| ()).map_err(|e| self.fail(e))
    }

    /// Run the reaper every `every` on a thread until the handle is dropped. Each tick also writes the counts reads
    /// kept in memory ([`Board::flush_meter`]), and so does the last, when the handle is dropped.
    pub fn spawn_reaper(&self, every: Duration) -> Reaper {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let (board, s) = (self.clone(), stop.clone());
        let handle = std::thread::spawn(move || loop {
            let (lock, cv) = &*s;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (guard, _) = cv.wait_timeout_while(guard, every, |stopped| !*stopped).unwrap_or_else(|e| e.into_inner());
            if *guard {
                let _ = board.flush_meter();
                return;
            }
            drop(guard);
            let _ = board.reap_expired_claims();
            let _ = board.flush_meter();
        });
        Reaper { stop, handle: Some(handle) }
    }

    /// At a claim (§6.1, §7.5 reason `brief`): wake the claimant at once with the task's root, its brief. Not when the
    /// claimant wrote the task itself: like every wake, it leaves the author out (`not-waking`). Nor when the claimant
    /// is a person without a profile: the person asked, and a launcher it runs (`mascc task run`) hands the work to an
    /// agent, which is woken when the claim is taken under its profile (`<profile> via <person>`).
    pub(crate) fn wake_claimant(&self, ctx: &mut Ctx, claimant: &Actor, root: &StoredItem) -> Result<crate::Delivery> {
        if self.tier_of(ctx.caller) == Tier::Person {
            return Ok(crate::Delivery { actor: claimant.clone(), outcome: crate::DeliveryOutcome::NotWaking, wake: None, brake: None, not_before: None });
        }
        wake_for(ctx, claimant, &root.item, reasons::BRIEF, true, true)
    }

    /// Remove the leases of every task ever claimed, and their streams (a board's delete, §2.12): they are the
    /// kernel's, named by the task, not in the board's tables.
    pub(crate) fn drop_claim_leases(&self, ctx: &mut Ctx) -> Result<()> {
        let prefix = self.prefix(&[]);
        let mut claimed = std::collections::BTreeSet::new();
        for (key, _) in scan_json::<serde_json::Value>(ctx, CLAIM, &prefix)? {
            if let Some(task) = key[prefix.len()..].split('|').next() {
                claimed.insert(task.to_string());
            }
        }
        for task in claimed {
            ctx.drop_lease(&self.lease_name(&task))?;
        }
        Ok(())
    }

    /// The lease to ask the kernel for, and whether the claim's cap cuts it: at most up to `cap_at`.
    fn lease_for(&self, now: i64, cap_at: i64, lease_ms: Option<i64>) -> (i64, bool) {
        let granted = self.settings().grant_lease(lease_ms);
        let left = cap_at - now;
        if granted >= left {
            (left.max(1), true)
        } else {
            (granted, false)
        }
    }

    fn take_claim(&self, ctx: &mut Ctx, s: &mut StoredItem, lease_ms: Option<i64>) -> Result<Claimed> {
        let id = s.item.id.clone();
        let actor = ctx.caller.actor();
        let now = ctx.now_ms();
        let cap_at = now + self.settings().max_claim.as_millis() as i64;
        let (ask, _) = self.lease_for(now, cap_at, lease_ms);
        let lease = ctx.acquire_lease(&self.lease_name(&id), &actor.to_string(), Some(Duration::from_millis(ask as u64))).map_err(|e| match e {
            mascc_kernel::Error::LeaseHeld { holder, .. } => not_claimable("claimed", format!("task {id} is held by {holder}")),
            other => other.into(),
        })?;
        let expires_at = lease.expires_at_ms.min(cap_at);
        let granted = expires_at - now;
        let attempt = task_of(s).attempts + 1;
        let claim = Claim {
            id: crate::part::new_id(now),
            task: id.clone(),
            holder: actor.clone(),
            token: lease.token,
            attempt,
            taken_at: now,
            expires_at,
            lease_ms: granted,
            renew_after_ms: granted * 8 / 10,
            capped: lease.expires_at_ms >= cap_at,
            progress: task_of(s).progress.clone(),
        };
        {
            let t = task_mut(s);
            t.attempts = attempt;
            t.holder = Some(actor.clone());
            t.claim = Some(claim.clone());
        }
        ctx.put(CLAIM, &self.key(&[&id, &num(claim.token)]), &ClaimRec { claim: claim.clone(), cap_at, ended: None, ended_at: None })?;
        ctx.put(LIVE, &self.key(&[&id]), &LiveRec { token: claim.token, cap_at })?;
        ctx.emit(types::CLAIM_TAKEN, Some(&id), Some(&s.item.channel), Some(&s.item.thread), Some(&actor), serde_json::json!({ "claim": claim }))?;
        self.set_state(ctx, s, TaskState::Claimed, "claimed")?;
        ctx.meter(CLAIMS_TAKEN, 1);
        set_origin(ctx, &actor, Some(&id))?;
        self.wake_claimant(ctx, &actor, s)?;
        Ok(Claimed { task: s.item.clone(), claim })
    }

    /// Whether `s` (fresh in this write) may be claimed by the caller now. A task handed in (`in_review` with no
    /// claim, §6.4) may be claimed when it is named (`named`), to review or rework it; it is never ready.
    fn check_claimable(s: &StoredItem, me: &Actor, named: bool) -> Result<()> {
        let id = &s.item.id;
        let t = task_of(s);
        if t.state.is_terminal() {
            return Err(not_claimable("terminal", format!("task {id} is {}", t.state.as_str())).with(|d| d.state = Some(t.state.as_str().to_string())));
        }
        let handed_in = named && t.state == TaskState::InReview && t.claim.is_none();
        if t.state != TaskState::Open && !handed_in {
            return Err(not_claimable("claimed", format!("task {id} is {}", t.state.as_str())).with(|d| d.holder = t.holder.as_ref().map(|h| h.to_string())));
        }
        if !t.ready && !handed_in {
            return Err(not_claimable("waiting", format!("task {id} waits on its prerequisites")));
        }
        if let Some(p) = &t.pinned {
            if p != me {
                return Err(not_claimable("pinned", format!("task {id} is for {p}")));
            }
        }
        Ok(())
    }

    fn claim_once(&self, caller: &Caller, req: &ClaimRequest, opts: &WriteOptions) -> Result<(Claimed, Header)> {
        self.write(caller, idem("claim_task", opts, &(&req.target, &req.labels, req.lease_ms)), |ctx| {
            let me = caller.actor();
            let id = match &req.target {
                ClaimTarget::Task(id) => {
                    let id = &self.resolve_id(ctx, caller, id)?;
                    let s = self.load_task(ctx, id)?;
                    self.check(ctx, caller, Some(&s.item.channel), Verb::Claim)?;
                    self.expire_if_due(ctx, id)?;
                    id.clone()
                }
                ClaimTarget::ReadyIn(prefix) => {
                    self.expire_all_due(ctx)?;
                    let ready = self.ready_in(ctx, caller, prefix, &req.labels)?;
                    match ready.into_iter().next() {
                        Some(i) => i.id,
                        None => return Err(not_claimable("none-ready", format!("no ready task you may claim in {prefix:?}"))),
                    }
                }
            };
            let mut s = self.load_task(ctx, &id)?;
            Self::check_claimable(&s, &me, matches!(req.target, ClaimTarget::Task(_)))?;
            Ok(Outcome::Changed(self.take_claim(ctx, &mut s, req.lease_ms)?))
        })
    }

    /// Claim a task (§6.1, `ClaimTask`): a named task, or the oldest ready one the caller may claim. Of concurrent
    /// claims exactly one wins; the others fail with `not-claimable` (`claimed`, `waiting`, `pinned`, `terminal`,
    /// `none-ready`). A retry with the same idempotency key returns the same claim, also after it was renewed. The
    /// claim's fencing token is the revision it was taken at; its lease is clamped to the bounds.
    pub fn claim_task(&self, caller: &Caller, req: &ClaimRequest, opts: &WriteOptions) -> Result<(Claimed, Header)> {
        let wait = match (&req.target, req.wait_ms) {
            (ClaimTarget::ReadyIn(p), Some(ms)) if ms > 0 => {
                if !p.is_empty() {
                    crate::channel::parse(p.trim_end_matches('/'))?;
                }
                Duration::from_millis(ms as u64).min(self.settings().max_claim_wait)
            }
            _ => Duration::ZERO,
        };
        let deadline = Instant::now() + wait;
        loop {
            // The log's end now (not `whoami`, which may make a board, §2.1: a claim never makes one).
            let cursor = self.snapshot(|_| Ok(())).map(|((), snap)| self.cursor_of(&snap).to_string())?;
            match self.claim_once(caller, req, opts) {
                Err(e) if e.is(Code::NotClaimable, "none-ready") && Instant::now() < deadline => {
                    let prefix = match &req.target {
                        ClaimTarget::ReadyIn(p) => p.clone(),
                        ClaimTarget::Task(_) => String::new(),
                    };
                    let filter = Filter { types: vec![types::TASK_READY.to_string()], channels: if prefix.is_empty() { vec![] } else { vec![prefix] }, ..Default::default() };
                    // At most a second at a time: a claim that expires without the reaper having run yet is no event.
                    let left = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(1));
                    self.wait(caller, Some(&cursor), &filter, &WaitOptions { limit: 1, timeout: left })?;
                }
                Ok((mut c, h)) if h.replayed => {
                    // The same claim, as it is now, while it is still the task's.
                    let ((), _) = self.snapshot(|rd| {
                        let s = self.load(rd, &c.task.id)?;
                        if s.item.task.as_ref().and_then(|t| t.claim.as_ref()).is_some_and(|x| x.token == c.claim.token) {
                            c.task = s.item;
                            c.claim = c.task.task.as_ref().and_then(|t| t.claim.clone()).expect("checked");
                        }
                        Ok(())
                    })?;
                    return Ok((c, h));
                }
                other => return other,
            }
        }
    }

    /// `RenewClaim` (§6.3): the holder's heartbeat. It starts the lease again from the server's now (clamped, and
    /// never past the claim's cap: then `capped`); it carries progress and a phase up, and cancellation down: a
    /// renewal of a claim that ended fails with `claim-lost` and how it ended. A bare heartbeat takes no revision.
    pub fn renew_claim(&self, caller: &Caller, task: &str, token: u64, r: &Renew) -> Result<(Renewed, Header)> {
        if r.progress.as_ref().is_some_and(|p| p.len() > MAX_PROGRESS) {
            return Err(BoardError::too_large(format!("progress: at most {MAX_PROGRESS} bytes")));
        }
        if r.phase.is_some_and(|p| !matches!(p, TaskState::Active | TaskState::InReview)) {
            return Err(BoardError::field("phase: active or in_review"));
        }
        let task = &*self.resolve_now(caller, task)?;
        let fenced = |rd: &mut dyn Rd| -> Result<(StoredItem, Claim, i64)> {
            let s = self.load_task(rd, task)?;
            let c = self.fence_as(rd, caller, &s, token, true)?;
            let live = self.live_rec(rd, task)?.ok_or_else(|| claim_lost("expired", None, format!("task {task} has no live claim")))?;
            Ok((s, c, live.cap_at))
        };
        let ((s, claim, cap_at), snap) = self.snapshot(fenced).map_err(|e| self.fail(e))?;
        let state = task_of(&s).state;
        let bare = r.progress.is_none() && r.phase.is_none_or(|p| p == state);
        if bare {
            let now = self.now_ms();
            let (ask, capped) = self.lease_for(now, cap_at, r.lease_ms);
            let l = match self.touch_lease(&self.lease_name(task), token, Some(Duration::from_millis(ask as u64))) {
                Ok(l) => l,
                Err(mascc_kernel::Error::StaleToken { .. }) => {
                    // It ended since the check: say how, if the board knows yet.
                    self.snapshot(fenced).map_err(|e| self.fail(e))?;
                    return Err(self.fail(claim_lost("expired", None, format!("the claim {token} of task {task} expired"))));
                }
                Err(e) => return Err(self.fail(self.kernel_err(e))),
            };
            self.count_read();
            let end = l.expires_at_ms.min(cap_at);
            let mut c = claim;
            c.expires_at = end;
            c.lease_ms = end - now;
            c.renew_after_ms = c.lease_ms * 8 / 10;
            c.capped = capped || l.expires_at_ms >= cap_at;
            let head = self.head()?;
            let h = if head == snap.head { header_of(self, &snap) } else { header_of(self, &self.snapshot(|_| Ok(()))?.1) };
            return Ok((Renewed { claim: c, state }, h));
        }
        let (out, h) = self.write(caller, None, |ctx| {
            let mut s = self.load_task(ctx, task)?;
            let mut c = self.fence_as(ctx, caller, &s, token, true)?;
            let state = task_of(&s).state;
            let to = match r.phase {
                None => state,
                Some(p) if p == state => state,
                Some(TaskState::Active) if matches!(state, TaskState::Claimed | TaskState::InReview) => TaskState::Active,
                Some(TaskState::InReview) if matches!(state, TaskState::Claimed | TaskState::Active) => TaskState::InReview,
                Some(p) => return Err(wrong_state(task, state, &format!("it cannot move to {}", p.as_str()))),
            };
            let live = self.live_rec(ctx, task)?.ok_or_else(|| claim_lost("expired", None, format!("task {task} has no live claim")))?;
            let now = ctx.now_ms();
            let (ask, capped) = self.lease_for(now, live.cap_at, r.lease_ms);
            let l = ctx.renew_lease(&self.lease_name(task), token, Some(Duration::from_millis(ask as u64)))?;
            c.expires_at = l.expires_at_ms.min(live.cap_at);
            c.lease_ms = c.expires_at - now;
            c.renew_after_ms = c.lease_ms * 8 / 10;
            c.capped = capped || l.expires_at_ms >= live.cap_at;
            if let Some(p) = &r.progress {
                c.progress = Some(p.clone());
                task_mut(&mut s).progress = Some(p.clone());
            }
            task_mut(&mut s).claim = Some(c.clone());
            if r.progress.is_some() {
                ctx.emit(types::CLAIM_PROGRESS, Some(task), Some(&s.item.channel), Some(&s.item.thread), Some(&c.holder), serde_json::json!({ "claim": c, "progress": r.progress }))?;
            }
            if to != state {
                let reason = if self.tier_of(caller) == Tier::Observed { "observed" } else { to.as_str() };
                self.set_state(ctx, &mut s, to, reason)?;
            } else {
                self.save_task(ctx, &mut s)?;
            }
            Ok(Outcome::Changed((c, to)))
        })?;
        Ok((Renewed { claim: out.0, state: out.1 }, h))
    }

    /// `ReleaseClaim` (§6.4): the holder gives the task back. It is open again (ready if its prerequisites hold) with
    /// its thread and progress (`reason`, if given, becomes the progress for the next holder), or failed past its
    /// attempts cap, with a notice to its owner.
    pub fn release_claim(&self, caller: &Caller, task: &str, token: u64, reason: Option<&str>) -> Result<(Item, Header)> {
        if reason.is_some_and(|p| p.len() > MAX_PROGRESS) {
            return Err(BoardError::too_large(format!("reason: at most {MAX_PROGRESS} bytes")));
        }
        self.write(caller, None, |ctx| {
            let task = &self.resolve_id(ctx, caller, task)?;
            let mut s = self.load_task(ctx, task)?;
            self.fence(ctx, caller, &s, token)?;
            if let Some(r) = reason {
                task_mut(&mut s).progress = Some(r.to_string());
            }
            self.end_claim(ctx, &mut s, "released")?;
            self.reopen(ctx, &mut s, "released")?;
            Ok(Outcome::Changed(s.item))
        })
    }

    /// `ReleaseClaim` with phase `in_review` (§6.4): the holder hands its work in. The claim ends as released, and the
    /// task waits in `in_review` with no claim (no lease, so it never expires back to `open`) for whoever checks the
    /// work to settle it, or to claim it by name. Not counted against the attempts cap: the work was delivered. From
    /// `claimed`, `active` or `in_review`; `input_required` is `wrong-state` (the holder waits on an answer).
    pub fn hand_in(&self, caller: &Caller, task: &str, token: u64, reason: Option<&str>) -> Result<(Item, Header)> {
        if reason.is_some_and(|p| p.len() > MAX_PROGRESS) {
            return Err(BoardError::too_large(format!("reason: at most {MAX_PROGRESS} bytes")));
        }
        self.write(caller, None, |ctx| {
            let task = &self.resolve_id(ctx, caller, task)?;
            let mut s = self.load_task(ctx, task)?;
            self.fence(ctx, caller, &s, token)?;
            let state = task_of(&s).state;
            if !matches!(state, TaskState::Claimed | TaskState::Active | TaskState::InReview) {
                return Err(wrong_state(task, state, "only a claimed, active or in_review task is handed in"));
            }
            if let Some(r) = reason {
                task_mut(&mut s).progress = Some(r.to_string());
            }
            self.end_claim(ctx, &mut s, "released")?;
            self.set_state(ctx, &mut s, TaskState::InReview, "handed-in")?;
            Ok(Outcome::Changed(s.item))
        })
    }

    /// `BlockTask` (§5.3): the holder waits on an answer: `input_required`. With `ask`, posts it in the task's thread
    /// (addressed to the owner unless it names others); an `answer` to it returns the task to its earlier state.
    pub fn block_task(&self, caller: &Caller, task: &str, token: u64, ask: Option<&AskDraft>, lease_ms: Option<i64>, opts: &WriteOptions) -> Result<(Blocked, Header)> {
        if let Some(a) = ask {
            check_text(&a.title, &a.text)?;
            check_refs(&a.refs)?;
            check_to(&a.to)?;
            check_client_labels(&a.labels, &[])?;
            let k = ask_kind(a);
            if request_of(&self.config().inbox.requests, Some(k)).is_none() {
                return Err(BoardError::invalid("kind", format!("the ask of BlockTask is a request (an ask); {k} is not one")));
            }
        }
        self.write(caller, idem("block_task", opts, &(task, token, ask, lease_ms)), |ctx| {
            let task = &self.resolve_id(ctx, caller, task)?;
            let mut s = self.load_task(ctx, task)?;
            let mut c = self.fence(ctx, caller, &s, token)?;
            let state = task_of(&s).state;
            if !matches!(state, TaskState::Claimed | TaskState::Active | TaskState::InReview) {
                return Err(wrong_state(task, state, "only a claimed, active or in_review task can be blocked"));
            }
            if lease_ms.is_some() {
                let live = self.live_rec(ctx, task)?.ok_or_else(|| claim_lost("expired", None, format!("task {task} has no live claim")))?;
                let now = ctx.now_ms();
                let (want, capped) = self.lease_for(now, live.cap_at, lease_ms);
                let l = ctx.renew_lease(&self.lease_name(task), token, Some(Duration::from_millis(want as u64)))?;
                c.expires_at = l.expires_at_ms.min(live.cap_at);
                c.lease_ms = c.expires_at - now;
                c.renew_after_ms = c.lease_ms * 8 / 10;
                c.capped = capped;
                task_mut(&mut s).claim = Some(c);
            }
            let posted = match ask {
                Some(a) => {
                    self.check_blocks(ctx, &a.data)?;
                    let to = if a.to.is_empty() { task_of(&s).owner.iter().cloned().collect() } else { a.to.clone() };
                    let item = Item {
                        id: crate::part::new_id(ctx.now_ms()),
                        kind: kinds::MESSAGE.to_string(),
                        message_kind: Some(ask_kind(a).to_string()),
                        channel: s.item.channel.clone(),
                        seq: 0,
                        short_key: String::new(),
                        thread: s.item.id.clone(),
                        reply_to: Some(s.item.id.clone()),
                        author: caller.actor(),
                        tier: self.tier_of(caller),
                        to,
                        title: a.title.clone(),
                        text: a.text.clone(),
                        labels: a.labels.clone(),
                        data: a.data.clone(),
                        refs: self.resolve_refs(ctx, caller, &a.refs)?,
                        reactions: vec![],
                        task: None,
                        revision: ctx.revision(),
                        created_at: ctx.now_ms(),
                        edited_at: None,
                        deleted: false,
                        hops: 0,
                        proposal_status: None,
                    };
                    let root = s.clone();
                    Some(self.insert(ctx, item, Some(&root))?.item)
                }
                None => None,
            };
            task_mut(&mut s).state_before_block = Some(state);
            self.set_state(ctx, &mut s, TaskState::InputRequired, "blocked")?;
            let mut rec = self.task_rec(ctx, task)?;
            rec.blocked_by = posted.as_ref().map(|p| p.id.clone());
            self.put_task_rec(ctx, task, &rec)?;
            Ok(Outcome::Changed(Blocked { task: s.item, ask: posted }))
        })
    }

    /// `UnblockTask` (§5.3): the holder returns an `input_required` task to the state it had before the block.
    pub fn unblock_task(&self, caller: &Caller, task: &str, token: u64) -> Result<(Item, Header)> {
        self.write(caller, None, |ctx| {
            let task = &self.resolve_id(ctx, caller, task)?;
            let mut s = self.load_task(ctx, task)?;
            self.fence(ctx, caller, &s, token)?;
            let state = task_of(&s).state;
            if state != TaskState::InputRequired {
                return Err(wrong_state(task, state, "only an input_required task can be unblocked"));
            }
            let back = task_of(&s).state_before_block.unwrap_or(TaskState::Claimed);
            self.set_state(ctx, &mut s, back, "unblocked")?;
            Ok(Outcome::Changed(s.item))
        })
    }
}

/// The reaper's thread ([`Board::spawn_reaper`]); dropping it stops the thread.
pub struct Reaper {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for Reaper {
    fn drop(&mut self) {
        let (lock, cv) = &*self.stop;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// The kind of the request `BlockTask` posts (§5.3): `ask` unless the draft names one.
fn ask_kind(a: &AskDraft) -> &str {
    match a.message_kind.as_deref() {
        None | Some("") => message_kinds::ASK,
        Some(k) => k,
    }
}
