//! The in-process backend: the store of this process, on mascc-stig-live's `Work` (the observe path: observe, invalidations,
//! read, sync) and mascc-stig-check's validation and landing (validate, commit, prepare, abort).
//!
//! The policy given to `open` is layered on every policy this backend loads: the work's policy (`policy_for`) and the
//! landing policy (`landing_policy`). So the landing adapters are assembled here from
//! mascc-stig-check's parts (`check::sync`, `gate::validate_for_check`, `land::land`, `prepared::record_*`) rather than
//! taken whole (`land_txn`, `prepare_txn`), which load the policy files only.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use mascc_stig_check::check::TxnReport;
use mascc_stig_check::RepoContext;
use mascc_stig_core::clock::now_ms;
use mascc_stig_core::policy::{default_policy, layer_policy};
use mascc_stig_core::{Policy, PolicyError, TxnRow};
use mascc_stig_git::gitinfo::real_path_loose;
use mascc_stig_git::kinds;
use mascc_stig_git::target::{branch_at, integration_target, TargetHints};
use mascc_stig_live::txn::{Observation as LiveObservation, Work};
use mascc_stig_store::{SqliteStore, Store, StoreOptions};
use serde_json::{json, Value};

use crate::backend::{Backend, ObserveOutcome, TxnHandle};
use crate::error::{Error, ErrorCode, Result};
use crate::types::*;

/// Where an error in a policy given as an object is said to be.
pub const POLICY_SOURCE: &str = "<sdk policy>";

/// The stack of the thread validations and landings run on: tree-sitter trees of deeply nested code are walked
/// recursively (the CLI runs its landing commands on such a thread too). Only the pages used are committed.
const HEAVY_STACK: usize = 1 << 30;

struct State {
    db: SqliteStore,
    ctx: RepoContext,
    /// Per transaction (`TxnHandle::key`): the call its last observation was recorded as; the warnings delivered next
    /// are delivered "with" it. A handle this backend has not seen (made by another process or connection, or before
    /// a restart) finds it in the store: [`last_sdk_call`].
    last_call: HashMap<u64, Option<i64>>,
}

/// The target was not at the expected tip of [`Local::commit_from`]: `tip` is its tip now (None: the branch is gone).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub target: String,
    pub tip: Option<String>,
}

/// The store of one repository, opened in this process.
pub struct Local {
    state: Mutex<Option<State>>,
    policy: Option<Value>,
    policy_files: bool,
}

fn internal(e: impl std::fmt::Display) -> Error {
    Error::Internal(e.to_string())
}

fn no_target() -> Error {
    Error::new(ErrorCode::NoTarget, "no target branch found (pass --target <branch>)")
}

fn not_a_workspace(m: impl Into<String>) -> Error {
    Error::new(ErrorCode::NotAWorkspace, m)
}

/// The workspace of a handle, as the store knows it. This backend works on the workspaces of this machine, of a kind
/// this build has, and on clones of other machines (their content is their published state, read from the shared
/// remote: spec/grpc.md "Workspaces on other machines"): any other is refused (`not-a-workspace`).
fn workspace_of(st: &State, t: &TxnHandle) -> Result<mascc_stig_core::Workspace> {
    let Some(row) = st.db.find_workspace(&t.workspace_id)? else {
        return Err(not_a_workspace(format!("no workspace {} in this repository's store", t.workspace_id)));
    };
    let ws = row.workspace;
    if !ws.is_here() && !mascc_stig_core::workspace::is_clone_kind(&ws.kind) {
        return Err(not_a_workspace(format!("the transaction's workspace {} is on machine {}, not on this one ({})", ws.id, ws.machine, mascc_stig_core::this_machine())));
    }
    if kinds::of(&ws).is_none() {
        return Err(not_a_workspace(format!("the workspace {} is of kind {}, which this version of mascc doesn't have", ws.id, ws.kind)));
    }
    Ok(ws)
}

/// Before a landing or a validation: a clone of this machine publishes its state now, so the landing judges what is on
/// its disk (nothing for a git worktree, which the coordinator reads directly); the state of a clone of another
/// machine (which its own processes published) is taken in from the shared remote.
fn publish_now(st: &State, ws: &mascc_stig_core::Workspace) {
    if ws.is_here() {
        mascc_stig_hooks::workspace::publish(&st.ctx, ws, None, true);
    } else if mascc_stig_core::workspace::is_clone_kind(&ws.kind) {
        mascc_stig_git::clone::wip::take_in_latest(ws);
    }
}

/// A git worktree no longer linked to the repository fails the call with `workspace-broken` and its sentence:
/// before a git step fails on it, and never as the main checkout. With `target`, also when its HEAD
/// shares no history with it.
fn not_broken(st: &State, ws: &mascc_stig_core::Workspace, target: Option<&str>) -> Result<()> {
    match mascc_stig_check::workspaces::broken(&st.ctx, ws, target) {
        Some(b) => Err(Error::new(ErrorCode::WorkspaceBroken, b.sentence)),
        None => Ok(()),
    }
}

fn no_transaction() -> Error {
    Error::new(ErrorCode::NoTransaction, "no open transaction in this workspace")
}

impl Local {
    /// Open the repository containing `repo_dir` (spec/sdk.md `open`): enable it unless `create` is false, and
    /// validate the given policy.
    pub fn open(repo_dir: &Path, o: &OpenOptions) -> Result<Local> {
        let Some(mut ctx) = RepoContext::resolve(repo_dir) else {
            return Err(Error::new(ErrorCode::NotARepository, format!("not inside a git repository: {}", repo_dir.display())));
        };
        let db = if ctx.is_enabled() {
            SqliteStore::open(&ctx.db_path, StoreOptions::default())?
        } else if o.create {
            mascc_stig_hooks::context::init_store(&mut ctx)?
        } else {
            return Err(Error::new(ErrorCode::NotEnabled, format!("mascc is not enabled for {} (run `mascc setup`)", ctx.repo.workspace_root.display())));
        };
        // Validate a given policy now, not at the first observation.
        if let Some(p) = &o.policy {
            layer_policy(&mut default_policy(), p, POLICY_SOURCE)?;
        }
        Ok(Local {
            state: Mutex::new(Some(State { db, ctx, last_call: HashMap::new() })),
            policy: o.policy.clone(),
            policy_files: o.policy_files,
        })
    }

    fn with<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let st = g.as_mut().ok_or_else(Error::closed)?;
        f(st)
    }

    /// `with`, on a thread with a large stack (validations and landings).
    fn heavy<T: Send>(&self, f: impl FnOnce(&mut State) -> Result<T> + Send) -> Result<T> {
        std::thread::scope(|s| {
            let h = std::thread::Builder::new().name("mascc-sdk-land".into()).stack_size(HEAVY_STACK).spawn_scoped(s, || self.with(f)).map_err(internal)?;
            h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))
        })
    }

    fn layered(&self, base: Policy) -> std::result::Result<Policy, PolicyError> {
        let mut p = base;
        if let Some(v) = &self.policy {
            layer_policy(&mut p, v, POLICY_SOURCE)?;
        }
        Ok(p)
    }

    /// The policy for work in `workspace_root` (None: the repository's local policy only), with the given one on top.
    fn policy_for(&self, ctx: &RepoContext, workspace_root: Option<&str>) -> std::result::Result<Policy, PolicyError> {
        let base = if self.policy_files { mascc_stig_check::check::policy_for(ctx, workspace_root)? } else { default_policy() };
        self.layered(base)
    }

    /// The landing policy: from the target's committed tree (with the local one), the given one on top.
    fn landing_policy(&self, ctx: &RepoContext, cwd: &str, target: &str) -> std::result::Result<Policy, PolicyError> {
        let base = if self.policy_files { mascc_stig_check::check::landing_policy(ctx, cwd, target)? } else { default_policy() };
        self.layered(base)
    }

    /// The integration branch for `mascc land` (and validate, commit, prepare): the routing hint of a branch's policy
    /// counts, its landing settings don't (src/sdk.ts landTarget).
    fn land_target(&self, st: &State, explicit: Option<&str>, ws: &mascc_stig_core::Workspace, branch: Option<&str>) -> Result<Option<String>> {
        let here = ws.locator.as_str();
        let recorded = st.db.get_workspace(&ws.id)?.and_then(|w| w.target);
        let mut configured = self.policy_for(&st.ctx, None)?.target;
        if explicit.is_none() && recorded.is_none() && configured.is_none() {
            if let Ok(p) = self.policy_for(&st.ctx, Some(here)) {
                configured = p.target;
            }
        }
        let meta = st.db.get_meta("target")?;
        Ok(integration_target(
            &st.ctx.repo,
            &TargetHints { explicit, recorded: recorded.as_deref(), configured: configured.as_deref(), setup: meta.as_deref(), branch },
        ))
    }

    /// The open transactions of the handle's workspace (newest last).
    fn open_txns(st: &State, t: &TxnHandle) -> Result<Vec<TxnRow>> {
        Ok(st.db.list_txns(Some("open"), Some(&t.workspace_id))?)
    }

    /// The full reports `mascc check` renders for the workspace's open transactions, as `mascc land` judges them.
    fn reports(&self, st: &State, t: &TxnHandle, explicit: Option<&str>, live: bool) -> Result<(String, Vec<TxnReport>)> {
        let ws = workspace_of(st, t)?;
        not_broken(st, &ws, None)?;
        publish_now(st, &ws);
        // The target `mascc land` would land into (the policy's routing hint counts), so that both judge the same thing.
        let target = self.land_target(st, explicit, &ws, kinds::branch_of(&ws).as_deref())?.ok_or_else(no_target)?;
        not_broken(st, &ws, Some(&target))?;
        let landing = self.landing_policy(&st.ctx, &st.ctx.cwd(), &target)?; // an invalid policy fails before anything else
        mascc_stig_check::check::sync(&st.db, &st.ctx, &target, now_ms())?;
        // No hook and no observation opened work here: the workspace's commits are its work.
        mascc_stig_check::workspaces::open_from_diff(&st.db, &st.ctx, &ws, &target, now_ms())?;
        let mut out = vec![];
        for txn in Local::open_txns(st, t)? {
            out.push(mascc_stig_check::gate::validate_for_check(&st.db, &st.ctx, &txn, &landing, &target, live)?);
        }
        Ok((target, out))
    }

    /// `commit`, as a compare-and-swap from `expect_tip` when given (`mascc serve`'s `commit` with `expect`): the
    /// landing validates against that tip and moves the target from it only. `Ok(Err(moved))` when the target was at
    /// another tip when the landing started or moved before its ref update: nothing landed and nothing was recorded.
    /// The landing of the handle's work into `target`, when that work landed already and nothing new came since
    /// (spec/sdk.md "Landing work twice"): what landing it again answers. None: there is work to land, or none.
    pub fn landed(&self, t: &TxnHandle, target: &str) -> Result<Option<LandResult>> {
        self.with(|st| {
            let ws = workspace_of(st, t)?;
            if !Local::open_txns(st, t)?.is_empty() {
                return Ok(None);
            }
            match landed_already(&st.db, &st.ctx, &ws, target)? {
                Some(r) => Ok(Some(serde_json::from_value(r.public_json())?)),
                None => Ok(None),
            }
        })
    }

    pub fn commit_from(&self, t: &TxnHandle, o: &LandOptions, expect_tip: Option<&str>) -> Result<std::result::Result<LandResult, Moved>> {
        self.heavy(|st| {
            let ws = workspace_of(st, t)?;
            not_broken(st, &ws, None)?;
            publish_now(st, &ws);
            let (db, ctx) = (&st.db, &st.ctx);
            let open = Local::open_txns(st, t)?.pop();
            let branch = match open.as_ref().and_then(|t| t.branch.clone()) {
                Some(b) => Some(b),
                None => kinds::branch_of(&ws),
            };
            let target = self.land_target(st, o.target.as_deref(), &ws, branch.as_deref())?.ok_or_else(no_target)?;
            not_broken(st, &ws, Some(&target))?;
            self.landing_policy(ctx, &ws.locator, &target)?; // an invalid landing policy fails before anything else
            mascc_stig_check::check::sync(db, ctx, &target, now_ms())?;
            // No hook and no observation opened work here: the workspace's commits are its work.
            mascc_stig_check::workspaces::open_from_diff(db, ctx, &ws, &target, now_ms())?;
            let Some(current) = Local::open_txns(st, t)?.pop() else {
                // Nothing open: work that landed already (another caller's landing, mascc's own, or this one sent
                // again after a lost connection) is answered with that landing; otherwise there is nothing to land.
                return match landed_already(db, ctx, &ws, &target)? {
                    Some(r) => Ok(Ok(serde_json::from_value(r.public_json())?)),
                    None => Err(no_transaction()),
                };
            };
            // mascc's own automatic landing of this work is running (automation.landing on-turn or on-done: its runner,
            // started at the agent's Stop): wait for it, then answer with what it did (spec/sdk.md "Landing work
            // twice"), instead of a second landing racing it.
            wait_for_runner(&ctx.data_dir, current.id, self.landing_policy(ctx, &ws.locator, &target).map(|p| p.landing.timeout_ms).unwrap_or(300_000));
            // One landing attempt, with the policy reloaded and the lifecycle synced again (a sender may have landed
            // or been abandoned); the transaction re-read.
            let policy = self.landing_policy(ctx, &ws.locator, &target)?;
            mascc_stig_check::check::sync(db, ctx, &target, now_ms())?;
            let current = db.get_txn(current.id)?.ok_or_else(|| internal(format!("no work with id {}", current.id)))?;
            let opts = mascc_stig_check::land::LandOptions {
                target: target.clone(),
                force: o.force,
                dry_run: o.dry_run,
                accept: o.accept.clone(),
                max_attempts: i64::from(o.max_attempts.unwrap_or(3)),
                no_defer: o.no_defer,
                expect_tip: expect_tip.map(str::to_string),
                by: Some(LANDED_BY_SDK.into()),
                ..Default::default()
            };
            match mascc_stig_check::land::land(db, ctx, &current, &policy, &opts) {
                Ok(r) => Ok(Ok(serde_json::from_value(r.public_json())?)),
                Err(mascc_stig_check::Error::Conflict { target, tip }) => Ok(Err(Moved { target, tip })),
                Err(e) => Err(e.into()),
            }
        })
    }
}

/// Who lands through the SDK (`commit()`, here or through `mascc serve`), as a later landing of the same work says.
pub const LANDED_BY_SDK: &str = "commit()";

/// The landing of `ws`'s newest work, when it landed and the workspace has nothing new for `target` since: the answer
/// to landing it again ([`mascc_stig_check::land::already_landed`]).
fn landed_already(db: &SqliteStore, ctx: &RepoContext, ws: &mascc_stig_core::Workspace, target: &str) -> Result<Option<mascc_stig_check::land::LandResult>> {
    let Some(newest) = db.list_txns(None, Some(&ws.id))?.into_iter().max_by_key(|t| t.id) else { return Ok(None) };
    if newest.status != "committed" {
        return Ok(None);
    }
    let head = mascc_stig_check::workspaces::head(ws);
    let target_tip = mascc_stig_check::workspaces::target(ctx, Some(ws), target).tip();
    let (Some(head), Some(target_tip)) = (head, target_tip) else { return Ok(None) };
    if !mascc_stig_git::git::commits_between(ctx.cwd(), &target_tip, &head).is_empty() {
        return Ok(None); // new commits since: new work, not the landed one
    }
    Ok(mascc_stig_check::land::already_landed(db, &newest, target)?)
}

/// Wait while mascc's automatic landing runner of `txn_id` runs, at most the landing's timeout and a minute more.
fn wait_for_runner(data_dir: &std::path::Path, txn_id: i64, timeout_ms: i64) {
    let until = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms.max(0) as u64 + 60_000);
    while mascc_stig_hooks::automation::runner_running(data_dir, txn_id) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The newest call an SDK observation of `session` recorded in `workspace` (what `Work::observe` records: call keys
/// `sdk:<session>:…`).
fn last_sdk_call(db: &SqliteStore, workspace: &str, session: &str) -> Option<i64> {
    let prefix = format!("sdk:{session}:");
    db.one::<i64>(
        "SELECT id FROM call WHERE session_id = ?1 AND workspace_id = ?2 AND substr(call_key, 1, length(?3)) = ?3 ORDER BY id DESC LIMIT 1",
        [session, workspace, prefix.as_str()],
    )
    .ok()
    .flatten()
}

/// The work of a transaction, with the call its last observation was recorded as.
fn work<'a>(st: &'a State, t: &TxnHandle, ws: &mascc_stig_core::Workspace) -> Work<'a> {
    let w = Work::begin(&st.db, &st.ctx, ws, Some(&t.session), t.agent.as_deref(), t.task.as_deref());
    let last = match st.last_call.get(&t.key) {
        Some(c) => *c,
        None => last_sdk_call(&st.db, &ws.id, &t.session),
    };
    w.last_call.set(last);
    w
}

fn live_observation(o: &Observation) -> LiveObservation {
    match o.clone() {
        Observation::Read(r) => LiveObservation::Read { path: r.path, lines: r.lines, content: r.content, version_before: r.version_before },
        Observation::Write(w) => LiveObservation::Write {
            path: w.path,
            before: if w.created { Some(None) } else { w.before.map(Some) },
            after: if w.deleted { Some(None) } else { w.after.map(Some) },
            lines: w.lines,
            old_lines: w.old_lines,
            version_before: w.version_before,
            version_after: w.version_after,
            tool: w.tool,
        },
        Observation::Search(s) => LiveObservation::Search { pattern: s.pattern, matches: s.matches, path: s.path, glob: s.glob },
    }
}

fn warnings_of(ws: mascc_stig_live::txn::Warnings) -> Result<Warnings> {
    let mut warnings = Vec::with_capacity(ws.list.len());
    for w in &ws.list {
        warnings.push(serde_json::from_value(w.to_json())?);
    }
    Ok(Warnings { warnings, more: ws.more, as_of: ws.as_of, held: ws.held, no_commands: false })
}

fn lease_of(v: mascc_stig_store::lease::LeaseView) -> Lease {
    let state = match v.state {
        "active" => LeaseState::Active,
        "expired" => LeaseState::Expired,
        _ => LeaseState::None,
    };
    Lease { state, expires_at: v.expires_at, renewed_at: v.renewed_at }
}

impl Backend for Local {
    fn begin(&self, o: &BeginOptions) -> Result<TxnHandle> {
        self.with(|st| {
            let ws = match &o.workspace {
                WorkspaceRef::Path(dir) => {
                    // A path: resolved by the local kind (git-worktree), among this repository's workspaces.
                    let abs = if dir.is_absolute() { dir.clone() } else { mascc_stig_git::context::cwd().join(dir) };
                    let abs = real_path_loose(abs);
                    let mut found = st.ctx.workspace_of(&abs);
                    if found.is_none() {
                        st.ctx = RepoContext::resolve(&st.ctx.repo.workspace_root).unwrap_or_else(|| st.ctx.clone()); // created after open()
                        found = st.ctx.workspace_of(&abs);
                    }
                    found.ok_or_else(|| not_a_workspace(format!("not inside a workspace of {}: {}", st.ctx.repo.workspace_root.display(), dir.display())))?
                }
                WorkspaceRef::Id(id) => st.db.find_workspace(id)?.map(|r| r.workspace).ok_or_else(|| not_a_workspace(format!("no workspace {id} in this repository's store")))?,
                WorkspaceRef::Workspace(w) => {
                    let w: mascc_stig_core::Workspace = w.clone().into();
                    match st.db.find_workspace(&w.id)? {
                        Some(r) => r.workspace,
                        None => return Err(not_a_workspace(format!("no workspace {} in this repository's store (register it first)", w.id))),
                    }
                }
            };
            if kinds::of(&ws).is_none() {
                return Err(not_a_workspace(format!("the workspace {} is of kind {}, which this version of mascc doesn't have", ws.id, ws.kind)));
            }
            // The workspace's row, so that the handle (its id) finds it again in any process (no revision: spec/store.md §7).
            st.db.see_workspace(&ws)?;
            let session = o.session.clone().unwrap_or_else(|| mascc_stig_core::home::sha1_hex(format!("sdk:{}", ws.locator).as_bytes())[..16].to_string());
            if let Some(owner) = o.owner.as_deref().filter(|s| !s.trim().is_empty()) {
                st.db.with_tx(|db| mascc_stig_store::shared::set_session_owner(db, &session, owner, Some(&ws), now_ms()))?;
            }
            // With no agent label, the owner names the session in other agents' warnings.
            let agent = o.agent.clone().or_else(|| o.owner.clone().filter(|s| !s.trim().is_empty()));
            Ok(TxnHandle::new(ws.id, session, agent, o.task.clone()))
        })
    }

    fn observe(&self, t: &TxnHandle, o: &Observation) -> Result<ObserveOutcome> {
        self.with(|st| {
            let ws = workspace_of(st, t)?;
            let policy = self.policy_for(&st.ctx, Some(&ws.locator))?;
            // A clone's writes reach the others only through what it publishes: before the analyses read them. A clone
            // of another machine published before it called (the SDK's client does): its state is taken in.
            if ws.is_here() {
                mascc_stig_hooks::workspace::publish(&st.ctx, &ws, Some(&policy), false);
            } else {
                publish_now(st, &ws);
            }
            let w = work(st, t, &ws);
            let before = w.last_call.get();
            let now = now_ms();
            let r = w.observe_with(&live_observation(o), &policy, now, |at, call, tool, accesses| {
                mascc_stig_hooks::log::record_observation(&w, at, call, tool, accesses, now)
            });
            let after = w.last_call.get();
            drop(w);
            st.last_call.insert(t.key, after);
            match r {
                Ok(sync) => Ok(ObserveOutcome { sync: sync.map(|s| serde_json::from_value(s.to_json())).transpose()?, sync_error: None }),
                // Recorded (the call is new), then the automatic sync failed: a background error.
                Err(e) if after != before => Ok(ObserveOutcome { sync: None, sync_error: Some(e.into()) }),
                Err(e) => Err(e.into()),
            }
        })
    }

    fn invalidations(&self, t: &TxnHandle, o: &InvalidationsOptions) -> Result<Warnings> {
        let take = mascc_stig_live::signals::TakeOptions {
            boundary: o.digest,
            silent: o.silent,
            filter: o.filter.as_ref().map(|f| mascc_stig_live::signals::WarningFilter { paths: f.paths.clone(), names: f.names.clone(), kinds: f.kinds.clone() }),
            interrupt_only: false,
            held_after: None,
            call: None,
        };
        self.with(|st| {
            let ws = workspace_of(st, t)?;
            let policy = mascc_stig_store::shared::for_work_owner(&st.db, self.policy_for(&st.ctx, Some(&ws.locator))?, Some(&ws.id), None);
            let mut w = warnings_of(work(st, t, &ws).invalidations(&policy, now_ms(), &take)?)?;
            // No text tells the agent to run a mascc command where its harness or host lands (automation.lander
            // harness, an attached workspace), or where warn.commands is off. The harness's PATH is not its agent's, so
            // warn.commands auto names them otherwise (spec/sdk.md).
            let attached = ws.kind == mascc_stig_core::workspace::ATTACHED;
            let reader = mascc_stig_live::harness::Reader::decide_with(&policy, attached, || true);
            if !reader.reads {
                let without_commands = |t: &str| mascc_stig_live::harness::for_reader(t, reader);
                for x in &mut w.warnings {
                    x.text = without_commands(&x.text);
                    if let Some(e) = x.envelope.as_mut() {
                        e.todo = e.todo.as_deref().map(without_commands);
                    }
                }
                w.held = w.held.as_deref().map(without_commands);
                w.no_commands = true;
            }
            Ok(w)
        })
    }

    fn read(&self, t: &TxnHandle, target: &str, o: &ReadOptions) -> Result<UncommittedRead> {
        if o.isolation != READ_UNCOMMITTED {
            return Err(Error::new(
                ErrorCode::Unsupported,
                format!("read() supports only {{ isolation: 'read-uncommitted' }} for now, got {}", serde_json::to_string(&o.isolation).unwrap_or_default()),
            ));
        }
        self.with(|st| {
            let ws = workspace_of(st, t)?;
            let policy = self.policy_for(&st.ctx, Some(&ws.locator))?;
            if !policy.warn.uncommitted {
                return Err(Error::new(ErrorCode::UncommittedOff, "reading uncommitted changes is turned off (warn.uncommitted: false in the policy)"));
            }
            let (r, text) = work(st, t, &ws).read(target, &policy, now_ms())?;
            let peers: Vec<Value> = r.peers.iter().map(|p| Value::Object(p.to_json())).collect();
            Ok(serde_json::from_value(json!({ "target": r.target, "kind": r.kind, "path": r.path, "peers": peers, "text": text }))?)
        })
    }

    fn sync(&self, t: &TxnHandle) -> Result<SyncResult> {
        self.with(|st| {
            let ws = workspace_of(st, t)?;
            not_broken(st, &ws, None)?;
            let w = work(st, t, &ws);
            if let Some(target) = w.target(kinds::branch_of(&ws).as_deref())? {
                not_broken(st, &ws, Some(&target))?;
            }
            let policy = self.policy_for(&st.ctx, Some(&ws.locator))?;
            let r = w.sync(&policy, now_ms())?;
            Ok(serde_json::from_value(r.to_json())?)
        })
    }

    fn validate(&self, t: &TxnHandle, o: &ValidateOptions) -> Result<Vec<Finding>> {
        self.heavy(|st| {
            let (_, reports) = self.reports(st, t, o.target.as_deref(), o.live)?;
            Ok(reports.iter().flat_map(|r| r.findings.iter().map(public_finding)).collect())
        })
    }

    fn commit(&self, t: &TxnHandle, o: &LandOptions) -> Result<LandResult> {
        self.commit_from(t, o, None)?.map_err(|m| internal(format!("{} moved: its tip is {} now", m.target, m.tip.as_deref().unwrap_or("(none)"))))
    }

    fn prepare(&self, t: &TxnHandle, o: &PrepareOptions) -> Result<PrepareResult> {
        self.heavy(|st| {
            let (target, reports) = self.reports(st, t, o.target.as_deref(), false)?;
            let report = reports.last().ok_or_else(no_transaction)?;
            let (db, ctx) = (&st.db, &st.ctx);
            let txn = &report.txn;
            let landing = self.landing_policy(ctx, &ctx.cwd(), &target)?;
            let is_blocking = mascc_stig_core::diagnostic::blocking_in(Some(&landing));
            let blocking: Vec<&mascc_stig_core::Finding> = report.findings.iter().filter(|f| is_blocking(f)).collect();
            let base = report.snapshot.target_tip.clone();
            let now = now_ms();
            let ttl = self.policy_for(ctx, Some(txn.locator())).map(|p| p.lease_ttl_ms).unwrap_or_else(|_| default_policy().lease_ttl_ms);
            let head = if blocking.is_empty() { mascc_stig_check::workspaces::head(&txn.workspace) } else { None }; // git before the store transaction
            mascc_stig_check::land::in_tx(db, |db| {
                if blocking.is_empty() {
                    mascc_stig_check::prepared::record_prepared(db, txn.id, &target, base.as_deref(), head.as_deref(), now)?;
                } else {
                    mascc_stig_check::prepared::record_unprepared(db, txn.id, now, "prepare failed validation", None)?;
                }
                // Preparing is activity of the work: it renews its lease, and makes an expired work active again.
                db.renew_lease(txn.id, now, ttl)?;
                Ok(())
            })?;
            Ok(PrepareResult {
                id: txn.id,
                prepared: blocking.is_empty(),
                target: target.clone(),
                summary: mascc_stig_check::land::prepare_summary(blocking.is_empty(), &target, &blocking),
                base,
                blocking: blocking.into_iter().map(public_finding).collect(),
                findings: report.findings.iter().map(public_finding).collect(),
                reads_recorded: mascc_stig_check::workspaces::uncaptured(db, txn.id).then_some(false),
            })
        })
    }

    fn abort(&self, t: &TxnHandle, o: &AbortOptions) -> Result<AbortResult> {
        self.with(|st| {
            workspace_of(st, t)?;
            let txn = Local::open_txns(st, t)?.pop().ok_or_else(no_transaction)?;
            let r = mascc_stig_check::land::abort_txn(&st.db, &st.ctx, &txn, o.reason.as_deref(), o.redo)?;
            Ok(AbortResult { id: r.id, released: r.released, readers_warned: r.readers })
        })
    }

    fn lease(&self, t: &TxnHandle) -> Result<Option<Lease>> {
        self.with(|st| match Local::open_txns(st, workspace_of(st, t).map(|_| t)?)?.pop() {
            Some(txn) => Ok(Some(lease_of(mascc_stig_store::lease::lease_of(&st.db, &txn)?))),
            None => Ok(None),
        })
    }

    fn revision(&self) -> Result<i64> {
        self.with(|st| Ok(st.db.current_revision()?))
    }

    fn reload_policy(&self) -> Result<PolicyReload> {
        self.with(|st| reload_policy(&st.db, &st.ctx, "reload"))
    }

    fn state(&self, o: &crate::types::StateOptions) -> Result<Vec<serde_json::Value>> {
        // On a connection of its own: the work's git runs without holding this Mascc's store.
        let ctx = self.with(|st| Ok(st.ctx.clone()))?;
        let db = mascc_stig_store::SqliteStore::open(&ctx.db_path, mascc_stig_store::StoreOptions::default())?;
        state(Some(&db), &ctx, o, None)
    }

    fn events(&self, o: &crate::events::EventsOptions) -> Result<crate::events::EventStream> {
        let ctx = self.with(|st| Ok(st.ctx.clone()))?;
        crate::events::local(&ctx, o)
    }

    fn register_workspace(&self, kind: &str, locator: &str, owner: Option<&str>) -> Result<Workspace> {
        self.with(|st| register_in(st, kind, locator, owner))
    }

    fn list_workspaces(&self, kind: Option<&str>) -> Result<Vec<Workspace>> {
        self.with(|st| list_in(st, kind))
    }

    fn close(&self) -> Result<()> {
        // The work states this process's landings queued (mascc-stig-check `state::queue`): recorded before closing.
        mascc_stig_check::state::settle(std::time::Duration::from_secs(120));
        // Dropping the store closes it.
        self.state.lock().unwrap_or_else(|p| p.into_inner()).take();
        Ok(())
    }
}

impl Local {
    /// Register a clone on another machine (spec/grpc.md "Workspaces on other machines") of `kind` (`clone`, or
    /// `sandbox` for one a gateway registers): its id is derived from its kind, its machine and its clone id, its row is recorded (origin `registered`) unless it has one, and it is added to the
    /// repository's index of clones with its machine, so that its work-in-progress ref is read from the shared remote.
    /// The coordinator never reads its directory (`locator`, kept for display). The repository's shared remote is
    /// made now if it has none. Answers the workspace and the branch its work lands on.
    pub fn register_remote_clone(&self, kind: &str, machine: &str, clone_id: &str, locator: &str, owner: Option<&str>) -> Result<(Workspace, String)> {
        self.with(|st| {
            let machine = mascc_stig_core::workspace::machine_or_default(Some(machine));
            let policy = mascc_stig_core::policy::load_policy(Some(&st.ctx.repo.workspace_root), &st.ctx.repo.common_dir).unwrap_or_else(|_| default_policy());
            let setup = st.db.get_meta("target")?;
            let target = integration_target(&st.ctx.repo, &TargetHints { configured: policy.target.as_deref(), setup: setup.as_deref(), ..Default::default() }).ok_or_else(no_target)?;
            mascc_stig_git::clone::create::shared_remote(&st.ctx.repo, &st.ctx.data_dir, None, &target).map_err(|e| not_a_workspace(e.to_string()))?;
            let ws = mascc_stig_core::Workspace {
                id: mascc_stig_core::workspace::derive_id(kind, &machine, clone_id),
                repository: mascc_stig_core::home::repo_key(&st.ctx.repo.common_dir),
                kind: kind.into(),
                machine: machine.clone(),
                locator: locator.to_string(),
            };
            let now = now_ms();
            st.db.with_tx(|db| {
                if db.get_workspace(&ws.id)?.is_none() {
                    db.record_workspace(&mascc_stig_core::types::WorkspaceRow {
                        workspace: ws.clone(),
                        owner: owner.map(str::to_string),
                        branch: None,
                        base_commit: None,
                        target: Some(target.clone()),
                        origin: "registered".into(),
                        name: Path::new(locator).file_name().map(|n| n.to_string_lossy().into_owned()),
                        task_key: None,
                        created_at: Some(now),
                        removed_at: None,
                    })?;
                }
                Ok(())
            })?;
            mascc_stig_git::clone::update_index(&st.ctx.data_dir, |ix| {
                if ix.entry(&ws.id).is_none() {
                    ix.clones.push(mascc_stig_git::clone::IndexEntry { id: ws.id.clone(), path: locator.to_string(), machine: machine.clone(), branch: None, target: Some(target.clone()), kind: (kind != mascc_stig_core::workspace::CLONE).then(|| kind.to_string()) });
                }
            })
            .map_err(internal)?;
            Ok((ws.into(), target))
        })
    }

    /// The store of this backend, for the server's own queries (the forwarded events, the news).
    pub fn with_store<T>(&self, f: impl FnOnce(&SqliteStore, &RepoContext) -> Result<T>) -> Result<T> {
        self.with(|st| f(&st.db, &st.ctx))
    }

    /// `register_workspace`, in this process.
    pub fn register(&self, kind: &str, locator: &str, owner: Option<&str>) -> Result<Workspace> {
        self.with(|st| register_in(st, kind, locator, owner))
    }
}

/// Register a workspace a harness made: a git worktree (its locator: a directory inside the worktree) or a clone (its
/// locator: its directory, on this machine; its `origin` is the repository's shared remote); its row says who it is
/// for (origin `registered`, unless mascc made or adopted it).
fn register_in(st: &mut State, kind: &str, locator: &str, owner: Option<&str>) -> Result<Workspace> {
    if kind.trim().is_empty() {
        return Err(Error::new(ErrorCode::Unsupported, "a workspace's kind is required"));
    }
    if kind == mascc_stig_core::workspace::CLONE {
        let path = Path::new(locator);
        let abs = if path.is_absolute() { path.to_path_buf() } else { mascc_stig_git::context::cwd().join(path) };
        let abs = real_path_loose(abs);
        let policy = mascc_stig_core::policy::load_policy(Some(&st.ctx.repo.workspace_root), &st.ctx.repo.common_dir).unwrap_or_else(|_| default_policy());
        let ws = mascc_stig_hooks::workspace::register_clone(&st.ctx, &st.db, &policy, &abs, owner, now_ms()).map_err(not_a_workspace)?;
        // The context knows its clones from the index: the new one too, from now on.
        st.ctx = RepoContext::resolve(&st.ctx.repo.workspace_root).unwrap_or_else(|| st.ctx.clone());
        return Ok(ws.into());
    }
    if kind != mascc_stig_core::workspace::GIT_WORKTREE {
        return Err(Error::new(
            ErrorCode::Unsupported,
            if kind == mascc_stig_core::workspace::SANDBOX {
                format!("a workspace of kind {kind} is registered only through its gateway, by the coordinator (mascc workspace new --kind sandbox --gateway <socket>, in the sandbox)")
            } else {
                format!("this version of mascc can't register workspaces of kind {kind} (only {} and {})", mascc_stig_core::workspace::GIT_WORKTREE, mascc_stig_core::workspace::CLONE)
            },
        ));
    }
    let k = kinds::local();
    let path = Path::new(locator);
    let abs = if path.is_absolute() { path.to_path_buf() } else { mascc_stig_git::context::cwd().join(path) };
    let Some(ws) = k.resolve(&real_path_loose(abs).to_string_lossy()) else { return Err(not_a_workspace(format!("not a workspace of kind {kind}: {locator}"))) };
    if ws.repository != mascc_stig_core::home::repo_key(&st.ctx.repo.common_dir) {
        return Err(not_a_workspace(format!("{locator} is a workspace of another repository")));
    }
    let now = now_ms();
    st.db.with_tx(|db| {
        if db.get_workspace(&ws.id)?.is_none() {
            let row = mascc_stig_core::types::WorkspaceRow {
                workspace: ws.clone(),
                owner: owner.map(str::to_string),
                branch: branch_at(&ws.locator),
                base_commit: None,
                target: None,
                origin: "registered".into(),
                name: Path::new(&ws.locator).file_name().map(|n| n.to_string_lossy().into_owned()),
                task_key: None,
                created_at: Some(now),
                removed_at: None,
            };
            db.record_workspace(&row)?;
        }
        Ok(())
    })?;
    Ok(ws.into())
}

/// The workspaces the store knows, of one kind when given (by id).
fn list_in(st: &State, kind: Option<&str>) -> Result<Vec<Workspace>> {
    Ok(st.db.all_workspaces()?.into_iter().filter(|r| r.removed_at.is_none()).map(|r| r.workspace).filter(|w| kind.is_none_or(|k| w.kind == k)).map(Workspace::from).collect())
}

/// Read the repository's policy files now and record a change (mascc-stig-check `policy_watch`; `by`: reload, watch):
/// `reload_policy()`, `mascc policy reload` and `mascc serve`'s `ReloadPolicy`. Errors: `policy` (a file doesn't load;
/// the error is recorded once, as a `policy` event).
pub fn reload_policy(db: &SqliteStore, ctx: &RepoContext, by: &str) -> Result<PolicyReload> {
    let r = mascc_stig_check::policy_watch::check(db, ctx, by)?;
    let policy = r.policy.map_err(|e| Error::Policy(PolicyError(e)))?;
    let c = r.change.unwrap_or(Value::Null);
    let strings = |k: &str| c.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let summary = match c.get("summary").and_then(Value::as_str) {
        Some(s) => s.to_string(),
        None => format!("The policy is as mascc last saw it (the {} profile): nothing to apply.", policy.profile),
    };
    Ok(PolicyReload {
        changed: !c.is_null(),
        keys: strings("changed"),
        at_once: strings("atOnce"),
        new_work: strings("newWork"),
        summary,
        profile: policy.profile.to_string(),
        policy: policy.to_json(),
        before: c.get("before").cloned().unwrap_or_else(|| json!({})),
        after: c.get("after").cloned().unwrap_or_else(|| json!({})),
        revision: db.current_revision()?,
    })
}

/// The work states `o` asks for (mascc-stig-check `state::query`), for `reader` (None: `o.as_user`, else this user).
/// `state()`, `mascc serve`'s `State`. A caller's mistake (a bad level, no such work) is `invalid` (as an internal
/// error, as the event stream's).
pub fn state(db: Option<&SqliteStore>, ctx: &RepoContext, o: &crate::types::StateOptions, reader: Option<&str>) -> Result<Vec<serde_json::Value>> {
    let reader = reader.map(str::to_string).or_else(|| o.as_user.clone().filter(|u| !u.trim().is_empty())).unwrap_or_else(mascc_stig_core::workspace::this_user);
    let q = mascc_stig_check::state::Query { work: o.work.clone(), all: o.work.as_deref().is_none_or(|w| w.trim().is_empty()), level: o.level.clone(), reader, dir: None };
    mascc_stig_check::state::query(db, ctx, &q).map_err(|e| match e {
        mascc_stig_check::Error::Msg(m) => crate::Error::Internal(format!("invalid: {m}")),
        e => crate::Error::Internal(e.to_string()),
    })
}
