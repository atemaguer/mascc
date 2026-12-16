//! The hook's automation: boundary signals (`detect_signal`) and what a boundary does (`on_boundary`), on-done
//! landings (`on_done`), and the background runner. The sync is mascc-stig-live's.

use mascc_stig_git::kinds::id_at;
use crate::context::RepoContext;
use crate::green::{judge_green_line, shell_command, shell_succeeded};
use crate::shared::{working_sessions, WorkingOpts};
use mascc_stig_core::policy::Policy;
use mascc_stig_store::rusqlite::params;
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::{json, Map, Value};
use std::path::Path;

/// The signals each automation.boundaries setting acts on.
pub fn signals(boundaries: &str) -> &'static [&'static str] {
    match boundaries {
        "manual" => &["commit"],
        "assisted" => &["commit", "green", "subagent", "task"],
        _ => &["commit", "green", "subagent", "task", "turn"],
    }
}

/// What detectSignal looks at.
pub struct SignalInput<'a> {
    pub event: &'a str,
    pub agent_kind: &'a str,
    pub tool_name: Option<&'a str>,
    pub tool_input: Option<&'a Value>,
    pub tool_response: &'a Value,
    pub head_before: Option<&'a str>,
    pub workspace_root: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub head: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub is_subagent: bool,
    /// The call's transaction, if the event is a tool call (None: the workspace's open one).
    pub txn_id: Option<i64>,
}

fn last_boundary(db: &SqliteStore, txn_id: i64) -> StoreResult<Option<(i64, Option<String>)>> {
    let row: Option<(Option<i64>, Option<String>)> = db
        .conn()
        .query_row("SELECT rev, detail_json FROM txn_event WHERE txn_id = ? AND kind = 'boundary' ORDER BY id DESC LIMIT 1", [txn_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok();
    Ok(row.map(|(rev, d)| {
        let head = d.and_then(|d| serde_json::from_str::<Value>(&d).ok()).and_then(|v| v.get("head").and_then(Value::as_str).map(str::to_string));
        (rev.unwrap_or(0), head)
    }))
}


/// The integration branch of a workspace's work, for automation (src/auto.ts targetOf): mascc-stig-check's.
pub use mascc_stig_check::autoland::target_of;

/// What happened, per signal, when the trigger is unknown.
pub fn why(reason: &str) -> &'static str {
    match reason {
        "commit" => "you committed",
        "green" => "the tests passed",
        "subagent" => "a subagent finished",
        "task" => "a task was completed",
        _ => "your turn ended",
    }
}

/// What set off a boundary, when known: recorded on the `boundary` txn event and named in the checkpoint note.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trigger {
    /// green: the test command, shortened.
    pub command: Option<String>,
    /// subagent: its agent_type, else its agent id.
    pub agent: Option<String>,
    /// task: its subject, else its id.
    pub task: Option<String>,
    /// commit: the new HEAD's short id and subject.
    pub commit: Option<(String, String)>,
}

impl Trigger {
    fn insert_into(&self, o: &mut Map<String, Value>) {
        if let Some(c) = &self.command {
            o.insert("command".into(), json!(c));
        }
        if let Some(a) = &self.agent {
            o.insert("agent".into(), json!(a));
        }
        if let Some(t) = &self.task {
            o.insert("task".into(), json!(t));
        }
        if let Some((id, subject)) = &self.commit {
            o.insert("commit".into(), json!({ "id": id, "subject": subject }));
        }
    }
}

/// What happened, in words: "`npm test` passed", "subagent `Explore` finished", … (why() when the trigger is unknown).
pub fn trigger_text(reason: &str, t: &Trigger) -> String {
    match (reason, t) {
        ("green", Trigger { command: Some(c), .. }) => format!("`{c}` passed"),
        ("subagent", Trigger { agent: Some(a), .. }) => format!("subagent `{a}` finished"),
        ("task", Trigger { task: Some(k), .. }) => format!("task \"{k}\" was completed"),
        ("commit", Trigger { commit: Some((id, subject)), .. }) => {
            format!("you committed {id}{}", if subject.is_empty() { String::new() } else { format!(" \"{subject}\"") })
        }
        _ => why(reason).to_string(),
    }
}

/// A boundary signal (src/auto.ts Signal).
#[derive(Debug, Clone)]
pub struct Signal {
    pub reason: &'static str,
    pub txn_id: i64,
    pub workspace_root: String,
    pub branch: Option<String>,
    /// The session the signal came from (its root receives the notes).
    pub session_id: String,
    pub trigger: Trigger,
    /// Last write of the transaction when the signal fired: keys the "commit now" note, so it's given once per batch.
    pub last_write: i64,
    /// subagent: the files it wrote in this workspace since the last boundary. Its finish is a checkpoint only while
    /// one of them is uncommitted here, never for work it committed, or did in a workspace of its own.
    pub paths: Vec<String>,
}

/// Is this hook event a natural break for the digest of warnings (spec/hooks.md "Warning delivery"): a shell call that
/// committed (HEAD moved) or a test run that passed (a green line that succeeded), whatever `automation.boundaries`
/// says and whether or not the work wrote since its last boundary.
pub fn natural_break(policy: &Policy, s: &SignalInput<'_>) -> bool {
    let post = s.event == "PostToolUse" || s.event == "PostToolUseFailure";
    let Some(shell) = (if post && s.tool_name == Some("Bash") { shell_command(s.tool_input) } else { None }) else { return false };
    (s.head_before.is_some() && s.head.is_some() && s.head_before != s.head)
        || (judge_green_line(policy, &shell, s.agent_kind).green && shell_succeeded(s.event, s.tool_response, s.tool_input, s.agent_kind))
}

/// The boundary signal this hook event is, if any, under the policy; logged as a `boundary` txn event. Runs inside the
/// hook's store transaction. `agent`, `task`: SubagentStop's agent_type or id, TaskCompleted's subject or id.
pub fn detect_signal(db: &SqliteStore, policy: &Policy, s: &SignalInput<'_>, agent: Option<&str>, task: Option<&str>, now: i64) -> StoreResult<Option<Signal>> {
    let (Some(workspace_root), Some(session_id)) = (s.workspace_root, s.session_id) else { return Ok(None) };
    let mut trigger = Trigger::default();
    let shell = if s.tool_name == Some("Bash") { shell_command(s.tool_input) } else { None };
    let post = s.event == "PostToolUse" || s.event == "PostToolUseFailure";
    let reason: Option<&'static str> = if let (true, Some(shell)) = (post, &shell) {
        // A call that moved HEAD on the same branch committed (or reset, or rebased: the runner sorts that out).
        if s.head_before.is_some() && s.head.is_some() && s.head_before != s.head {
            Some("commit")
        } else if judge_green_line(policy, shell, s.agent_kind).green && shell_succeeded(s.event, s.tool_response, s.tool_input, s.agent_kind) {
            trigger.command = Some(crate::green::short_text(shell, 80));
            Some("green")
        } else {
            None
        }
    } else if s.event == "SubagentStop" && s.is_subagent {
        trigger.agent = agent.map(|a| crate::green::short_text(a, 40));
        Some("subagent")
    } else if s.event == "TaskCompleted" {
        trigger.task = task.map(|t| crate::green::short_text(t, 80));
        Some("task")
    } else if s.event == "Stop" {
        Some("turn")
    } else {
        None
    };
    let Some(reason) = reason else { return Ok(None) };
    if !signals(policy.automation.boundaries).contains(&reason) {
        return Ok(None);
    }
    let txn = match s.txn_id {
        Some(t) => Some(t),
        None => mascc_stig_store::land::open_txn_id(db, &id_at(workspace_root), s.branch)?,
    };
    let Some(txn_id) = txn else { return Ok(None) };
    let prev = last_boundary(db, txn_id)?;
    let since = prev.as_ref().map_or(0, |p| p.0);
    let (writes, last): (i64, i64) = db.conn().query_row(
        "SELECT COUNT(*), COALESCE(MAX(a.id), 0) FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ? AND a.mode = 'write' AND COALESCE(c.rev_post, c.rev_pre) > ?",
        params![txn_id, since],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // A finished subagent is a boundary of its own writes in this workspace, not of the parent's: the parent's
    // workspace (where Claude Code sends SubagentStop from) is not where a subagent in a worktree of its own worked.
    let mut paths = vec![];
    if reason == "subagent" {
        let mut q = db.conn().prepare(
            "SELECT DISTINCT r.path FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id \
             WHERE c.txn_id = ? AND c.session_id = ? AND a.mode = 'write' AND r.path != '' AND COALESCE(c.rev_post, c.rev_pre) > ? ORDER BY r.path",
        )?;
        paths = q.query_map(params![txn_id, session_id, since], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>()?;
        if paths.is_empty() {
            return Ok(None);
        }
    }
    // Only a boundary when something happened since the last one: writes, or (for the lifecycle signals) a new HEAD.
    if reason == "green" && writes == 0 {
        return Ok(None);
    }
    if matches!(reason, "subagent" | "task" | "turn") && writes == 0 && prev.as_ref().is_some_and(|p| p.1.as_deref() == s.head) {
        return Ok(None);
    }
    if let ("commit", Some(head)) = (reason, s.head) {
        let subject = mascc_stig_git::git::git_maybe(workspace_root, &["log", "-1", "--format=%s", head]).unwrap_or_default();
        trigger.commit = Some((head.chars().take(7).collect(), crate::green::short_text(&subject, 80)));
    }
    let mut d = Map::new();
    d.insert("reason".into(), json!(reason));
    d.insert("head".into(), json!(s.head));
    d.insert("session".into(), json!(session_id));
    trigger.insert_into(&mut d);
    d.insert("writes".into(), json!(writes));
    db.insert_txn_event(txn_id, "boundary", now, Some(&Value::Object(d)))?;
    Ok(Some(Signal {
        reason,
        txn_id,
        workspace_root: workspace_root.to_string(),
        branch: s.branch.map(str::to_string),
        session_id: session_id.to_string(),
        trigger,
        last_write: last,
        paths,
    }))
}

/// The top-level session of a session (src/live.ts rootOf).
pub fn root_of(db: &SqliteStore, session_id: &str) -> StoreResult<String> {
    let parent: Option<Option<String>> = db.one("SELECT parent_id FROM session WHERE id = ?", [session_id])?;
    Ok(match parent.flatten() {
        Some(p) => p,
        None => session_id.split('/').next().unwrap_or(session_id).to_string(),
    })
}

/// What onBoundary did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryAct {
    /// Asked the agent to commit.
    Note,
    /// automation.boundaries autonomous: committed the work.
    Committed,
    /// There is committed work to probe or land: start the runner (start_runner, outside any store transaction).
    Runner,
}

/// Act on a boundary, outside the hook's store transaction: git runs here (a commit runs the repository's post-commit
/// hook, which may be mascc's own and write the store), and each store write takes a short transaction of its own.
pub fn on_boundary(db: &SqliteStore, ctx: &RepoContext, policy: &Policy, sig: &Signal, now: i64) -> StoreResult<Vec<BoundaryAct>> {
    let mut done = vec![];
    let Some(target) = target_of(db, ctx, policy, &id_at(&sig.workspace_root), sig.branch.as_deref())? else { return Ok(done) };
    // Work directly on the integration branch isn't a transaction mascc lands: nothing to checkpoint or land. Nor is the
    // main checkout's own work on another branch: only `mascc land` run there lands it.
    if sig.branch.as_deref() == Some(target.as_str()) || mascc_stig_check::autoland::is_main_checkout(&sig.workspace_root) {
        return Ok(done);
    }
    let auto = policy.automation.landing == "auto";
    let Some(dirty) = mascc_stig_git::kinds::local_status(&sig.workspace_root) else { return Ok(done) };
    let root = root_of(db, &sig.session_id)?;
    let what = trigger_text(sig.reason, &sig.trigger);
    let note = |message: String, key: String| -> StoreResult<bool> {
        db.with_tx(|db| {
            db.enqueue_notification(&mascc_stig_core::types::NewNotification {
                recipient_session: root.clone(),
                recipient_txn: Some(sig.txn_id),
                source_session: None,
                source_txn: None,
                source_call: None,
                kind: "checkpoint".into(),
                severity: "low".into(),
                path: None,
                message,
                detail_json: Some(mascc_stig_core::json::stringify(&json!({ "reason": sig.reason }))),
                dedupe_key: format!("boundary:{}:{key}:{root}", sig.txn_id),
                coalesce_key: None,
                created_at: now,
            })
        })
    };
    if !dirty.is_empty() && sig.reason != "commit" {
        // A subagent none of whose changes are uncommitted here (it committed them, or undid them): no checkpoint.
        if sig.reason == "subagent" && !sig.paths.iter().any(|p| mascc_stig_check::state::status_paths(&dirty).contains(p)) {
            return Ok(done);
        }
        // The harness commits and lands (automation.lander: harness): the agent is not asked to commit.
        if policy.automation.lander == "harness" && policy.automation.boundaries != "autonomous" {
            return Ok(done);
        }
        if policy.automation.boundaries != "autonomous" {
            // assisted: never touch the branch; ask.
            let then = if auto {
                format!("mascc lands committed work into {target} once it is valid and the checks pass")
            } else if policy.automation.landing == "on-done" {
                format!("mascc lands committed work into {target} when your session ends, if it passes the landing check")
            } else if policy.automation.landing == "on-turn" {
                format!("mascc lands committed work into {target} at the end of your turn, if it passes the landing check")
            } else {
                format!("mascc then checks whether it can land into {target} and tells you")
            };
            if note(format!("Checkpoint: {what}. This is a good point to commit your changes; {then}."), format!("note:{}:{}", sig.reason, sig.last_write))? {
                done.push(BoundaryAct::Note);
            }
            return Ok(done);
        }
        let w = why(sig.reason);
        let subject = format!("mascc checkpoint: {}", w.strip_prefix("your ").or_else(|| w.strip_prefix("you ")).unwrap_or(w));
        let Some(oid) = commit_checkpoint(&sig.workspace_root, &subject, sig.reason) else { return Ok(done) };
        // A clone's new commit reaches the coordinator through what it publishes: before the landing reads it.
        if let Some(ws) = mascc_stig_git::kinds::here_at(&sig.workspace_root) {
            crate::workspace::publish(ctx, &ws, Some(policy), true);
        }
        done.push(BoundaryAct::Committed);
        db.with_tx(|db| {
            db.insert_txn_event(
                sig.txn_id,
                "boundary",
                now,
                Some(&json!({ "reason": sig.reason, "head": oid, "committed": oid, "session": sig.session_id, "writes": 0 })),
            )
        })?;
        let then = if auto {
            format!("it lands into {target} once it is valid and the checks pass")
        } else if policy.automation.landing == "on-done" {
            format!("it lands into {target} when your session ends, if it passes the landing check")
        } else if policy.automation.landing == "on-turn" {
            format!("it lands into {target} at the end of your turn, if it passes the landing check")
        } else {
            format!("mascc is checking whether it can land into {target}")
        };
        let short: String = oid.chars().take(7).collect();
        note(format!("Checkpoint: {what}, so mascc committed your changes as {short} (automation.boundaries is autonomous); {then}."), format!("commit:{oid}"))?;
    } else if !dirty.is_empty() {
        return Ok(done); // the agent committed part of its work: the gate integrates only a clean workspace, so wait for the rest
    }
    let tip = mascc_stig_git::git::rev_parse(&sig.workspace_root, "HEAD");
    let target_tip = mascc_stig_git::git::rev_parse(&ctx.repo.workspace_root, &format!("refs/heads/{target}"));
    let (Some(tip), Some(target_tip)) = (tip, target_tip) else { return Ok(done) };
    if mascc_stig_git::git::commits_between(&ctx.repo.workspace_root, &target_tip, &tip).is_empty() {
        return Ok(done);
    }
    done.push(BoundaryAct::Runner);
    Ok(done)
}

/// A session or subagent in `workspace_root` ended (Stop, SubagentStop, SessionEnd): with automation.landing on-done, is
/// there committed work to land now (src/auto.ts onDone)? Ok(txn id), or Err(why not).
pub fn on_done(db: &SqliteStore, ctx: &RepoContext, policy: &Policy, workspace_root: Option<&str>, session_id: &str, now: i64) -> StoreResult<Result<i64, String>> {
    use mascc_stig_git::git::{commits_between, git_maybe, rev_parse};
    if !matches!(policy.automation.landing, "on-done" | "on-turn") {
        return Ok(Err(format!("automation.landing is {}", policy.automation.landing)));
    }
    let Some(root) = workspace_root.filter(|r| Path::new(r).exists()) else { return Ok(Err("no workspace".into())) };
    let branch = git_maybe(root, &["symbolic-ref", "-q", "--short", "HEAD"]).filter(|b| !b.is_empty());
    // A clone (this event's, or a subagent's): its commits reach the coordinator through what it publishes.
    if let Some(ws) = mascc_stig_git::kinds::here_at(root) {
        crate::workspace::publish(ctx, &ws, Some(policy), true);
    }
    match target_of(db, ctx, policy, &id_at(root), branch.as_deref())? {
        Some(t) if branch.as_deref() != Some(t.as_str()) && mascc_stig_check::autoland::is_main_checkout(root) => {
            return Ok(Err(format!("the main checkout is on {}, not {t}: its own work is not landed automatically", branch.as_deref().unwrap_or("a detached HEAD"))));
        }
        Some(t) if branch.as_deref() != Some(t.as_str()) => {
            match mascc_stig_git::kinds::local_status(root) {
                None => return Ok(Err("git status failed".into())),
                Some(d) if !d.is_empty() => return Ok(Err("uncommitted changes".into())),
                _ => {}
            }
            let tip = rev_parse(root, "HEAD");
            let target_tip = rev_parse(&ctx.repo.workspace_root, &format!("refs/heads/{t}"));
            let nothing = match (tip, target_tip) {
                (Some(tip), Some(tt)) => commits_between(&ctx.repo.workspace_root, &tt, &tip).is_empty(),
                _ => true,
            };
            if nothing {
                return Ok(Err("nothing to land".into()));
            }
        }
        _ => return Ok(Err("on the integration branch: nothing to land".into())),
    }
    let here = id_at(root);
    // Sessions of this one's owner are one party with it: once quiet, they don't hold the landing back.
    let others = mascc_stig_store::shared::holding_back(db, session_id, working_sessions(db, &here, session_id, now, WorkingOpts { with_subagents: true, ..Default::default() })?, now)?;
    if !others.is_empty() {
        let n = others.len();
        return Ok(Err(format!("{} in this workspace", if n == 1 { "another session works".to_string() } else { format!("{n} other sessions work") })));
    }
    match mascc_stig_store::land::open_txn_id(db, &here, branch.as_deref())? {
        Some(id) => Ok(Ok(id)),
        None => Ok(Err("no open work recorded in this workspace".into())),
    }
}

/// [`on_done`] for a clone of another machine (spec/grpc.md "The forwarding process"): its directory is not here, so
/// its branch is the event's and its state the one it published (its forwarding process publishes before it sends
/// the event that ended the session).
pub fn on_done_elsewhere(db: &SqliteStore, ctx: &RepoContext, policy: &Policy, ws: &mascc_stig_core::Workspace, branch: Option<&str>, session_id: &str, now: i64) -> StoreResult<Result<i64, String>> {
    use mascc_stig_git::git::{commits_between, rev_parse};
    if !matches!(policy.automation.landing, "on-done" | "on-turn") {
        return Ok(Err(format!("automation.landing is {}", policy.automation.landing)));
    }
    let Some(state) = mascc_stig_git::clone::wip::current(ws) else { return Ok(Err("it published no state".into())) };
    let branch = branch.or(state.meta.branch.as_deref());
    match target_of(db, ctx, policy, &ws.id, branch)? {
        Some(t) if branch != Some(t.as_str()) => {
            if !state.meta.status.trim().is_empty() {
                return Ok(Err("uncommitted changes".into()));
            }
            let target_tip = rev_parse(&ctx.repo.workspace_root, &format!("refs/heads/{t}"));
            let nothing = match (&state.meta.head, target_tip) {
                (Some(tip), Some(tt)) => commits_between(&ctx.repo.workspace_root, &tt, tip).is_empty(),
                _ => true,
            };
            if nothing {
                return Ok(Err("nothing to land".into()));
            }
        }
        _ => return Ok(Err("on the integration branch: nothing to land".into())),
    }
    let others = mascc_stig_store::shared::holding_back(db, session_id, working_sessions(db, &ws.id, session_id, now, WorkingOpts { with_subagents: true, ..Default::default() })?, now)?;
    if !others.is_empty() {
        let n = others.len();
        return Ok(Err(format!("{} in this workspace", if n == 1 { "another session works".to_string() } else { format!("{n} other sessions work") })));
    }
    match mascc_stig_store::land::open_txn_id(db, &ws.id, branch)? {
        Some(id) => Ok(Ok(id)),
        None => Ok(Err("no open work recorded in this workspace".into())),
    }
}

/// [`on_done_step`] for a clone of another machine: the runner lands on the coordinator, from the main checkout.
pub fn on_done_elsewhere_step(db: &SqliteStore, ctx: &RepoContext, policy: &Policy, ws: &mascc_stig_core::Workspace, branch: Option<&str>, session_id: &str, now: i64) {
    let r = (|| -> StoreResult<()> {
        if let Ok(txn) = on_done_elsewhere(db, ctx, policy, ws, branch, session_id, now)? {
            db.with_tx(|db| db.insert_lifecycle(Some(session_id), "LandOnDone", now, Some(&json!({ "workspace": ws.id, "txn": txn }))))?;
            start_runner(&ctx.data_dir, txn, &ctx.cwd(), true);
        }
        Ok(())
    })();
    if let Err(e) = r {
        crate::context::log_error(Some(&ctx.data_dir), &e.to_string());
    }
}

/// Commit everything in the workspace (respecting .gitignore) as a checkpoint; the commit id, or None.
pub fn commit_checkpoint(workspace_root: &str, subject: &str, reason: &str) -> Option<String> {
    use mascc_stig_git::git::{git, git_maybe, rev_parse};
    git(workspace_root, &["add", "-A"]).ok()?;
    if git_maybe(workspace_root, &["diff", "--cached", "--quiet"]).is_some() {
        return None; // nothing staged
    }
    let mut args: Vec<String> = mascc_stig_git::git::commit_identity(workspace_root).iter().map(|s| s.to_string()).collect();
    // --no-verify: a checkpoint is a savepoint; the gate's checks decide whether it lands.
    let trailer = format!("Mascc-Checkpoint: {reason}");
    args.extend(["commit", "-q", "--no-verify", "-m", subject, "-m", &trailer].map(String::from));
    git(workspace_root, &args).ok()?;
    rev_parse(workspace_root, "HEAD")
}

// ---------------------------------------------------------------- the background runner: one per transaction
//
// Shared with the TypeScript build during the migration (spec/gaps.md U22): `<data dir>/auto/txn-<id>.lock` holds the
// runner's pid, `.again` asks the running one to go once more (`done`: a session ended meanwhile), `.log` its output.

pub fn auto_dir(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("auto")
}

fn lock_file(data_dir: &Path, txn_id: i64) -> std::path::PathBuf {
    auto_dir(data_dir).join(format!("txn-{txn_id}.lock"))
}

fn again_file(data_dir: &Path, txn_id: i64) -> std::path::PathBuf {
    auto_dir(data_dir).join(format!("txn-{txn_id}.again"))
}

fn alive(pid: i32) -> bool {
    // SAFETY: kill(2) with signal 0 only checks that the process exists.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The pid in a runner lock, if a live process holds it (a lock left by a dead runner doesn't count).
pub fn runner_pid(data_dir: &Path, txn_id: i64) -> Option<i32> {
    let text = std::fs::read_to_string(lock_file(data_dir, txn_id)).ok()?;
    let pid: i32 = text.trim().parse().ok()?;
    (pid > 0 && alive(pid)).then_some(pid)
}

/// Is a runner for this transaction running?
pub fn runner_running(data_dir: &Path, txn_id: i64) -> bool {
    runner_pid(data_dir, txn_id).is_some()
}

/// Take the runner lock for a transaction; false if a live runner holds it.
pub fn acquire_runner(data_dir: &Path, txn_id: i64) -> std::io::Result<bool> {
    std::fs::create_dir_all(auto_dir(data_dir))?;
    let lock = lock_file(data_dir, txn_id);
    for _ in 0..2 {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
            Ok(mut f) => {
                use std::io::Write;
                f.write_all(std::process::id().to_string().as_bytes())?;
                return Ok(true);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if runner_running(data_dir, txn_id) {
                    return Ok(false);
                }
                let _ = std::fs::remove_file(&lock); // stale
            }
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

pub fn release_runner(data_dir: &Path, txn_id: i64) {
    let _ = std::fs::remove_file(lock_file(data_dir, txn_id));
}

/// A signal arrived while a runner was busy: it runs once more when done. Returns (and clears) the flag: None, or
/// Some(false) to go again, Some(true) when a session in the workspace ended meanwhile (on-done: that run lands).
pub fn take_again(data_dir: &Path, txn_id: i64) -> Option<bool> {
    let f = again_file(data_dir, txn_id);
    let text = std::fs::read_to_string(&f).ok()?;
    let _ = std::fs::remove_file(&f);
    Some(text.trim() == "done")
}

/// Ask the runner that holds the lock to go once more (`done`: a session ended, that run lands). A `done` request is
/// never turned back into a plain one; any number of requests is one more run.
pub fn ask_again(data_dir: &Path, txn_id: i64, done: bool) {
    let _ = std::fs::create_dir_all(auto_dir(data_dir));
    let flag = again_file(data_dir, txn_id);
    if done || !flag.exists() {
        let _ = std::fs::write(flag, if done { "done" } else { "" });
    }
}

/// Start `mascc daemon --txn <id>` (this executable's own) in the background, or ask the running one to go again.
/// MASCC_DAEMON=off records the boundary without starting anything (benchmarks); =sync runs it to completion first
/// (tests). True if a runner was started or asked.
pub fn start_runner(data_dir: &Path, txn_id: i64, cwd: &str, done: bool) -> bool {
    let mode = mascc_stig_core::env::env_var("MASCC_DAEMON").unwrap_or_else(|| "background".into());
    if mode == "off" {
        return false;
    }
    if runner_running(data_dir, txn_id) {
        ask_again(data_dir, txn_id, done);
        return true;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let mut args = vec!["daemon".to_string(), "--txn".into(), txn_id.to_string()];
    if done {
        args.push("--done".into());
    }
    let mut cmd = std::process::Command::new(exe);
    cmd.args(&args).current_dir(cwd).stdin(std::process::Stdio::null());
    if mode == "sync" {
        let _ = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
        return true;
    }
    use std::os::unix::process::CommandExt;
    let _ = std::fs::create_dir_all(auto_dir(data_dir));
    let log = std::fs::OpenOptions::new().create(true).append(true).open(auto_dir(data_dir).join(format!("txn-{txn_id}.log")));
    match log {
        Ok(f) => {
            let f2 = f.try_clone();
            cmd.stdout(f);
            match f2 {
                Ok(f2) => cmd.stderr(f2),
                Err(_) => cmd.stderr(std::process::Stdio::null()),
            };
        }
        Err(_) => {
            cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        }
    }
    cmd.process_group(0); // detached: it outlives the hook
    // Nothing but its stdio: it must not hold the hook's pipes (the harness reads the hook to EOF) or another thread's.
    mascc_stig_git::child::stdio_only(&mut cmd).spawn().is_ok()
}

/// The outer level's background fetch (spec/daemon.md): in a repository that coordinates with other
/// branches (its state directory has `branches/`, made by `mascc branch publish`, `private` or `fetch`), when the
/// last fetch started longer ago than `branches.fetch_interval`, start `mascc daemon --branches` in the background.
/// The hook never fetches itself: this costs it two `stat`s. Returns whether it started one.
pub fn start_branch_fetch(data_dir: &Path, policy: &mascc_stig_core::Policy, cwd: &str) -> bool {
    let interval = policy.branches.fetch_interval_ms;
    if interval <= 0 {
        return false;
    }
    let dir = data_dir.join("branches");
    if !dir.is_dir() {
        return false;
    }
    let mode = mascc_stig_core::env::env_var("MASCC_DAEMON").unwrap_or_else(|| "background".into());
    if mode == "off" {
        return false;
    }
    let stamp = dir.join("fetch.started");
    let age = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|e| e.as_millis() as i64);
    let newest = [age(&stamp), age(&dir.join("news.json"))].into_iter().flatten().min();
    if newest.is_some_and(|a| a < interval) {
        return false;
    }
    if std::fs::write(&stamp, b"").is_err() {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["daemon", "--branches"]).current_dir(cwd).stdin(std::process::Stdio::null());
    if mode == "sync" {
        let _ = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
        return true;
    }
    use std::os::unix::process::CommandExt;
    let _ = std::fs::create_dir_all(auto_dir(data_dir));
    match std::fs::OpenOptions::new().create(true).append(true).open(auto_dir(data_dir).join("branches.log")) {
        Ok(f) => {
            let f2 = f.try_clone();
            cmd.stdout(f);
            match f2 {
                Ok(f2) => cmd.stderr(f2),
                Err(_) => cmd.stderr(std::process::Stdio::null()),
            };
        }
        Err(_) => {
            cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        }
    }
    cmd.process_group(0);
    mascc_stig_git::child::stdio_only(&mut cmd).spawn().is_ok()
}

// ---------------------------------------------------------------- the hook's two automation steps (src/hook.ts)

/// The hook's boundary step, after its store transaction (src/hook.ts boundary): act on the signal (git runs here),
/// start the runner when there is committed work, and at PostToolUse return the delivery to give with this call's
/// answer (taken from the queue). `work_session`: the session of the event's work, if it has one.
pub fn boundary_step(db: &SqliteStore, ctx: &RepoContext, policy: &Policy, sig: &Signal, event: &str, work: Option<&mascc_stig_live::txn::Work>, now: i64) -> StoreResult<Option<mascc_stig_live::txn::Warnings>> {
    let done = on_boundary(db, ctx, policy, sig, now)?;
    if done.contains(&BoundaryAct::Runner) {
        start_runner(&ctx.data_dir, sig.txn_id, &sig.workspace_root, false);
    }
    if !done.contains(&BoundaryAct::Note) && !done.contains(&BoundaryAct::Committed) {
        return Ok(None);
    }
    // Its note reaches the agent with this call if it is a tool call, else with its next one.
    if event != "PostToolUse" {
        return Ok(None);
    }
    let Some(work) = work else { return Ok(None) };
    let taken = db.with_tx(|db| {
        // A session synced at PostToolBatch: advice held for that sync waits for it.
        let hold = db.get_meta(&format!("batches:{}", work.session))?.as_deref() == Some("1");
        work.take(policy, None, now, hold)
    })?;
    Ok((!taken.format().is_empty()).then_some(taken))
}

/// The hook's on-done step (src/hook.ts, after the boundary): a session or subagent in `workspace_root` ended; with
/// automation.landing on-done, record `LandOnDone` and start the runner to land its committed work. Errors are logged.
pub fn on_done_step(db: &SqliteStore, ctx: &RepoContext, policy: &Policy, workspace_root: Option<&str>, session_id: &str, now: i64) {
    let r = (|| -> StoreResult<()> {
        if let Ok(txn) = on_done(db, ctx, policy, workspace_root, session_id, now)? {
            db.with_tx(|db| db.insert_lifecycle(Some(session_id), "LandOnDone", now, Some(&json!({ "workspace": workspace_root, "txn": txn }))))?;
            start_runner(&ctx.data_dir, txn, workspace_root.unwrap_or("."), true);
        }
        Ok(())
    })();
    if let Err(e) = r {
        crate::context::log_error(Some(&ctx.data_dir), &e.to_string());
    }
}

#[cfg(test)]
mod runner_tests {
    use super::*;

    // test/auto.test.ts "one runner per transaction: a live lock holds, a dead one is taken over".
    #[test]
    fn one_runner_per_transaction() {
        let d = tempfile::tempdir().unwrap();
        let data = d.path();
        assert!(!runner_running(data, 7));
        assert!(acquire_runner(data, 7).unwrap());
        assert_eq!(runner_pid(data, 7), Some(std::process::id() as i32));
        assert!(!acquire_runner(data, 7).unwrap(), "a live holder keeps it");
        release_runner(data, 7);
        assert!(!runner_running(data, 7));
        std::fs::write(lock_file(data, 7), "999999999").unwrap(); // no such process
        assert!(!runner_running(data, 7));
        assert!(acquire_runner(data, 7).unwrap(), "a dead holder's lock is taken over");
        release_runner(data, 7);
    }

    #[test]
    fn again_flags() {
        let d = tempfile::tempdir().unwrap();
        let data = d.path();
        assert_eq!(take_again(data, 3), None);
        ask_again(data, 3, false);
        assert_eq!(take_again(data, 3), Some(false));
        assert_eq!(take_again(data, 3), None, "taken once");
        ask_again(data, 3, true);
        ask_again(data, 3, false);
        assert_eq!(std::fs::read_to_string(again_file(data, 3)).unwrap(), "done", "never turned back into a plain one");
        assert_eq!(take_again(data, 3), Some(true));
    }

    #[test]
    fn start_runner_asks_the_running_one() {
        let d = tempfile::tempdir().unwrap();
        let data = d.path();
        assert!(acquire_runner(data, 5).unwrap()); // this process "runs"
        assert!(start_runner(data, 5, ".", false));
        assert_eq!(take_again(data, 5), Some(false));
        assert!(start_runner(data, 5, ".", true));
        assert!(start_runner(data, 5, ".", false), "a done flag is never downgraded");
        assert_eq!(take_again(data, 5), Some(true));
        release_runner(data, 5);
    }

    #[test]
    fn trigger_texts() {
        let t = Trigger { command: Some("npm test".into()), ..Default::default() };
        assert_eq!(trigger_text("green", &t), "`npm test` passed");
        assert_eq!(trigger_text("green", &Trigger::default()), "the tests passed");
        assert_eq!(trigger_text("subagent", &Trigger { agent: Some("Explore".into()), ..Default::default() }), "subagent `Explore` finished");
        assert_eq!(trigger_text("task", &Trigger { task: Some("T-1".into()), ..Default::default() }), "task \"T-1\" was completed");
        assert_eq!(trigger_text("commit", &Trigger { commit: Some(("abc1234".into(), "fix".into())), ..Default::default() }), "you committed abc1234 \"fix\"");
        assert_eq!(trigger_text("commit", &Trigger { commit: Some(("abc1234".into(), String::new())), ..Default::default() }), "you committed abc1234");
        assert_eq!(trigger_text("turn", &Trigger::default()), "your turn ended");
    }
}
