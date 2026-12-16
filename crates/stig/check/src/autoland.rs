//! The background runner's work (`mascc daemon --txn N`), started by the hook at a
//! boundary, or when a session in the workspace ends (`--done`, automation.landing on-done).
//!
//! A readiness probe (landing manual; on-done before the session ends): a dry run of the gate that leaves no trace in
//! its history; it tells the agent whether its committed work would land, and why not. With automation.ready_check
//! validate (default) it skips landing.setup and the checks.
//! A real landing (landing auto at every boundary; on-done when the session ends): waits out deferrals as
//! `mascc land --wait` does, and never resolves a merge conflict.
//!
//! The result goes to the agent as a notification, and into a `ready` or `auto` txn event.

use std::time::Duration;

use mascc_stig_core::clock::now_ms;
use mascc_stig_core::types::NewNotification;
use mascc_stig_core::Policy;
use mascc_stig_git::git::{commits_between, rev_parse};
use mascc_stig_git::target::{integration_target, TargetHints};
use mascc_stig_store::Store;
use serde_json::{json, Map, Value};

use crate::workspaces;
use crate::check::{landing_policy, policy_for};
use crate::land::{in_tx, land, LandOptions, LandResult};
use crate::lifecycle::sync_lifecycle;
use crate::notify::txn_recipients;
use crate::{Db, RepoContext, Result};

/// What one run did.
#[derive(Debug, Clone)]
pub struct AutoOutcome {
    /// 'skipped': nothing to do (see reason); 'probed': a readiness probe ran; 'landed': a landing ran (see result).
    pub action: &'static str,
    pub reason: Option<String>,
    pub result: Option<LandResult>,
}

impl AutoOutcome {
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("action".into(), json!(self.action));
        o.insert("reason".into(), json!(self.reason));
        if let Some(r) = &self.result {
            o.insert("result".into(), r.to_json());
        }
        Value::Object(o)
    }
}

fn short(s: Option<&str>) -> String {
    s.map(|s| s.chars().take(7).collect()).unwrap_or_else(|| "?".into())
}

/// Does this run land (rather than probe)? auto: always; on-done: when a session in the workspace ended; on-turn: when
/// an agent's turn in the workspace ended.
pub fn lands_now(policy: &Policy, done: bool) -> bool {
    policy.automation.landing == "auto" || (matches!(policy.automation.landing, "on-done" | "on-turn") && done)
}

/// The integration branch for a workspace's transaction, resolved as `mascc land` does (src/auto.ts targetOf).
pub fn target_of(db: &Db, ctx: &RepoContext, policy: &Policy, workspace_id: &str, branch: Option<&str>) -> mascc_stig_store::StoreResult<Option<String>> {
    let recorded = db.get_workspace(workspace_id)?.and_then(|w| w.target);
    let setup = db.get_meta("target")?;
    Ok(integration_target(&ctx.repo, &TargetHints { recorded: recorded.as_deref(), configured: policy.target.as_deref(), setup: setup.as_deref(), branch, ..Default::default() }))
}

/// The last probe or background landing of a transaction: (detail, kind). Unreadable details are skipped.
fn last_auto(db: &Db, txn_id: i64) -> Result<Option<(Map<String, Value>, String)>> {
    let mut st = db.conn().prepare("SELECT kind, detail_json FROM txn_event WHERE txn_id = ? AND kind IN ('ready', 'auto') ORDER BY id DESC")?;
    let rows = st.query_map([txn_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?.collect::<std::result::Result<Vec<_>, _>>()?;
    for (kind, d) in rows {
        match serde_json::from_str::<Value>(d.as_deref().unwrap_or("")) {
            Ok(Value::Object(o)) => return Ok(Some((o, kind))),
            Ok(_) => return Ok(Some((Map::new(), kind))),
            Err(_) => continue,
        }
    }
    Ok(None)
}

fn sync(db: &Db, ctx: &RepoContext, target: &str) -> Result<()> {
    in_tx(db, |db| sync_lifecycle(db, ctx, target, now_ms()).map(|_| ()))
}

/// Is `root` the repository's main checkout (not a clone, which has a git directory of its own)? Its own work is never
/// landed automatically: the main checkout is the operator's, and when it is not on the integration branch it may sit
/// on any branch (an old preservation branch, a feature branch it opens a pull request from). Only `mascc land`, run
/// there, lands it (spec/policy.md `automation.landing`). A clone is told by its own config, whichever machine asks:
/// the coordinator's background runner lands the clones of other machines, which are not clones of its own machine.
pub fn is_main_checkout(root: &str) -> bool {
    mascc_stig_git::find_repo(root).is_some_and(|r| mascc_stig_git::git_worktree::link::is_main_checkout(&r) && mascc_stig_git::clone::config_of(&r).is_none())
}

/// One run of the background runner for `txn_id`. `sleep` waits (hold_ms, and between deferred attempts).
pub fn run_auto(db: &Db, ctx: &RepoContext, txn_id: i64, done: bool, poll_ms: u64, sleep: &dyn Fn(u64)) -> Result<AutoOutcome> {
    let skip = |reason: &str| Ok(AutoOutcome { action: "skipped", reason: Some(reason.into()), result: None });
    let Some(txn) = db.get_txn(txn_id)?.filter(|t| t.status == "open") else { return skip("this work is not open") };
    if !workspaces::exists(&txn.workspace) {
        return skip("workspace no longer exists");
    }
    let local = policy_for(ctx, None)?;
    let routing = policy_for(ctx, Some(txn.locator())).unwrap_or(local);
    let target = match target_of(db, ctx, &routing, &txn.workspace.id, txn.branch.as_deref())? {
        Some(t) if txn.branch.as_deref() != Some(t.as_str()) => t,
        _ => return skip("no integration branch, or on it"),
    };
    if is_main_checkout(txn.locator()) {
        return skip("the main checkout's own work is not landed automatically");
    }
    // automation.owners: the settings of this work's owner.
    let owned = |p: Policy| mascc_stig_store::shared::for_work_owner(db, p, Some(&txn.workspace.id), None);
    let mut policy = owned(landing_policy(ctx, txn.locator(), &target)?);
    let cwd = ctx.cwd();
    sync(db, ctx, &target)?;
    let txn = db.get_txn(txn_id)?.expect("the transaction exists");
    if txn.status != "open" {
        let s = match txn.status.as_str() {
            "committed" => "done",
            "aborted" => "dropped",
            s => s,
        };
        return skip(&format!("this work is {s}"));
    }
    if workspaces::status(&txn.workspace).as_deref() != Some("") {
        return skip("uncommitted changes");
    }
    let tip_now = || match &txn.branch {
        Some(b) => rev_parse(&cwd, &format!("refs/heads/{b}")),
        None => workspaces::head(&txn.workspace),
    };
    let tip = tip_now();
    let target_tip = workspaces::target(ctx, Some(&txn.workspace), &target).tip();
    let (Some(tip), Some(target_tip)) = (tip, target_tip) else { return skip("nothing to land") };
    if commits_between(&cwd, &target_tip, &tip).is_empty() {
        return skip("nothing to land");
    }
    let auto = lands_now(&policy, done);
    if let Some((last, kind)) = last_auto(db, txn_id)? {
        let s = |k: &str| last.get(k).and_then(Value::as_str).map(str::to_string);
        if kind == (if auto { "auto" } else { "ready" }) && s("tip").as_deref() == Some(tip.as_str()) && s("targetTip").as_deref() == Some(target_tip.as_str()) && s("result").as_deref() != Some("deferred") {
            return skip("already checked");
        }
    }
    if auto && policy.automation.hold_ms > 0 {
        sleep(policy.automation.hold_ms as u64);
        if tip_now().as_deref() != Some(tip.as_str()) {
            return skip("newer commits: the next boundary lands them");
        }
    }
    let attempt = |policy: &mut Policy| -> Result<LandResult> {
        *policy = owned(landing_policy(ctx, txn.locator(), &target)?);
        let current = db.get_txn(txn_id)?.expect("the transaction exists");
        land(
            db,
            ctx,
            &current,
            policy,
            &LandOptions {
                target: target.clone(),
                force: false,
                dry_run: !auto,
                probe: !auto,
                skip_checks: policy.automation.ready_check == "validate",
                accept: vec![],
                max_attempts: 3,
                no_conflicts: auto,
                no_defer: false,
                expect_tip: None,
                by: Some(format!("mascc's automatic landing (automation.landing: {})", policy.automation.landing)),
            },
        )
    };
    let mut r = attempt(&mut policy)?;
    // auto: a deferred landing waits for what it waits for, as `mascc land --wait` does (bounded by max_wait).
    while auto && r.result == "deferred" {
        sleep(poll_ms);
        sync(db, ctx, &target)?;
        if db.get_txn(txn_id)?.is_none_or(|t| t.status != "open") {
            break;
        }
        r = attempt(&mut policy)?;
    }
    let findings: Vec<String> = if r.result == "rejected" || r.result == "partial" {
        r.blocking.iter().take(5).map(|f| format!("{} {}", f.severity.as_str().to_uppercase(), f.message)).collect()
    } else {
        vec![]
    };
    let mut ev = Map::new();
    ev.insert("tip".into(), json!(tip));
    ev.insert("targetTip".into(), json!(target_tip));
    ev.insert("target".into(), json!(target));
    ev.insert("result".into(), json!(r.result));
    ev.insert("reason".into(), json!(r.reason));
    ev.insert("held".into(), json!(r.held.len()));
    ev.insert("landed".into(), json!(r.landed_checkpoints.len()));
    if let (true, Some(c), true) = (auto, &r.candidate, r.result == "landed" || r.result == "partial") {
        ev.insert("candidate".into(), json!(c));
    }
    if r.checks_skipped {
        ev.insert("checksSkipped".into(), json!(true));
    }
    if auto && done {
        ev.insert("done".into(), json!(true));
    }
    if !findings.is_empty() {
        ev.insert("findings".into(), json!(findings));
        ev.insert("blocking".into(), Value::Array(r.blocking.iter().take(5).map(|f| f.to_json()).collect()));
    }
    let (mode, lander) = (policy.automation.landing, policy.automation.lander);
    in_tx(db, |db| {
        // Ready already, as the last probe found: "ready to land" is said once per state, not after every commit.
        let was_ready = !auto && last_auto(db, txn_id)?.is_some_and(|(d, kind)| kind == "ready" && is_ready(&d));
        db.insert_txn_event(txn_id, if auto { "auto" } else { "ready" }, now_ms(), Some(&Value::Object(ev.clone())))?;
        let o = Outcome { txn_id, branch: txn.branch.as_deref(), target: &target, r: &r, auto, tip: &tip, target_tip: &target_tip, mode, lander, was_ready };
        notify_outcome(db, &o)
    })?;
    Ok(AutoOutcome { action: if auto { "landed" } else { "probed" }, reason: r.reason.clone(), result: Some(r) })
}

/// The default `sleep` of run_auto.
pub fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn held_list(r: &LandResult) -> String {
    let shown = r.held.iter().take(2).map(|h| format!("{} ({})", short(Some(&h.commit)), h.why)).collect::<Vec<_>>().join("; ");
    if r.held.len() > 2 {
        format!("{shown}; and {} more", r.held.len() - 2)
    } else {
        shown
    }
}

/// Was a probe's result (its `ready` event) "ready to land": it would land whole?
fn is_ready(d: &Map<String, Value>) -> bool {
    d.get("result").and_then(Value::as_str) == Some("would-land") && d.get("held").and_then(Value::as_i64).unwrap_or(0) == 0
}

/// What a probe or landing found, for [`notify_outcome`].
struct Outcome<'a> {
    txn_id: i64,
    branch: Option<&'a str>,
    target: &'a str,
    r: &'a LandResult,
    auto: bool,
    tip: &'a str,
    target_tip: &'a str,
    /// automation.landing, automation.lander.
    mode: &'a str,
    lander: &'a str,
    /// The last probe found it ready already.
    was_ready: bool,
}

/// The event a harness that lands (`automation.lander: harness`) watches for: the work became ready to land.
pub const READY_EVENT: &str = "ready_to_land";

/// Tell the transaction's agents what the probe or landing found. Findings were already sent by the gate. "Ready to
/// land" is said once per state (not again while the work stays ready, whatever it commits); when the harness lands
/// (`automation.lander: harness`), it is not said to the agent at all but recorded as the event `ready_to_land`, which
/// `Watch` streams.
fn notify_outcome(db: &Db, o: &Outcome) -> Result<()> {
    let (txn_id, branch, target, r, auto, tip, target_tip, mode) = (o.txn_id, o.branch, o.target, o.r, o.auto, o.tip, o.target_tip, o.mode);
    if !auto && r.result == "would-land" && r.held.is_empty() {
        if o.was_ready {
            return Ok(());
        }
        if o.lander == "harness" {
            let d = json!({ "target": target, "tip": tip, "targetTip": target_tip, "branch": branch, "checksSkipped": r.checks_skipped });
            db.insert_txn_event(txn_id, READY_EVENT, now_ms(), Some(&d))?;
            return Ok(());
        }
    }
    let on = match branch {
        Some(b) => format!("your commits on {b}"),
        None => "your commits".into(),
    };
    let mut msg: Option<String> = None;
    let mut severity = "low";
    let partial = !r.held.is_empty();
    if !auto {
        let not_run = match (r.checks_skipped, o.lander) {
            (false, _) => "",
            (true, "harness") => " (checks not run)",
            (true, _) => " (checks not run; `mascc land` runs them)",
        };
        if r.result == "would-land" && !partial {
            let mut m = if r.checks_skipped {
                format!("Ready to land into {target}{not_run}: {on} up to {} pass validation and merge cleanly onto {target}.", short(Some(tip)))
            } else {
                format!("Ready to land: {on} up to {} pass validation and the checks against {target}.", short(Some(tip)))
            };
            if mode == "on-done" {
                m.push_str(" mascc lands them when your session ends (automation.landing is on-done), or run `mascc land` to land them now.");
            } else if mode == "on-turn" {
                m.push_str(" mascc lands them at the end of your turn (automation.landing is on-turn), or run `mascc land` to land them now.");
            } else {
                m.push_str(&format!(" automation.landing is manual, so mascc doesn't land them itself: run `mascc land` when you want them in {target}."));
            }
            msg = Some(m);
        } else if r.result == "would-land" {
            let n = r.landed_checkpoints.len();
            msg = Some(format!("Partly ready to land{not_run}: {n} of {} of {on} could land into {target} now; held: {}.", n + r.held.len(), held_list(r)));
        } else if r.result == "deferred" {
            msg = Some(format!("Not ready to land yet: {}.", r.reason.as_deref().unwrap_or("null")));
        } else if r.result == "rejected" && r.notified == 0 {
            msg = Some(format!("Not ready to land into {target}: {}.", r.reason.as_deref().unwrap_or("null")));
            severity = "medium";
        }
    } else if r.result == "landed" {
        msg = Some(format!("mascc landed {on} into {target} ({}). Keep working on this branch: new commits are new work.", short(r.candidate.as_deref())));
    } else if r.result == "partial" {
        msg = Some(format!(
            "mascc landed {} of {on} into {target}; held {}: {}. Rebase onto {target} (the landed commits drop out), then fix the held ones.",
            r.landed_checkpoints.len(),
            r.held.len(),
            held_list(r)
        ));
        severity = "medium";
    } else if r.result == "rejected" && r.notified == 0 {
        msg = Some(format!("mascc could not land {on} into {target}: {}.", r.reason.as_deref().unwrap_or("null")));
        severity = "medium";
    }
    let Some(msg) = msg else { return Ok(()) };
    for rec in txn_recipients(db, txn_id)? {
        db.enqueue_notification(&NewNotification {
            recipient_session: rec.clone(),
            recipient_txn: Some(txn_id),
            source_session: None,
            source_txn: None,
            source_call: None,
            kind: "landing".into(),
            severity: severity.into(),
            path: None,
            message: msg.clone(),
            detail_json: Some(mascc_stig_core::json::stringify(&json!({ "result": r.result, "tip": tip, "targetTip": target_tip }))),
            dedupe_key: format!("auto:{txn_id}:{tip}:{target_tip}:{}:{rec}", r.result),
            coalesce_key: None,
            created_at: now_ms(),
        })?;
    }
    Ok(())
}
