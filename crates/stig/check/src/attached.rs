//! Attached workspaces (mascc-stig-git `attached`), the store's side: attaching a task's host-managed directory
//! (again: the next attempt continues the task's open work), finding a task's open work, closing it when its host says
//! it landed (`land --record`) or ended (`abort --task`), and abandoning it when nothing was heard of it for
//! `lease.abandon_attached_after`.

use std::path::Path;

use mascc_stig_core::policy::MAX_PER_DELIVERY_LIMIT;
use mascc_stig_core::workspace::{this_machine, Workspace, ATTACHED};
use mascc_stig_core::{TxnRow, WorkspaceRow};
use mascc_stig_git::attached::{self as kind, Attachment};
use mascc_stig_git::git::{merge_base, rev_parse};
use mascc_stig_store::lease::{reader_notices, release_reservations};
use mascc_stig_store::shared::WorkLimits;
use mascc_stig_store::{FromRow, Store};
use serde_json::json;

use crate::land::in_tx;
use crate::{Db, Error, RepoContext, Result};

/// The txn event an attach of a task that has open work records on it.
pub const ATTACH_EVENT: &str = "attach";

/// What [`attach`] did.
#[derive(Debug, Clone)]
pub struct AttachOutcome {
    pub attachment: Attachment,
    pub workspace: Workspace,
    /// The task's open work, which the directory continues (None: no work yet; the first tool call opens it).
    pub txn: Option<i64>,
    /// The directory and base it was attached at before (a new attempt of the task).
    pub previous: Option<Attachment>,
    /// Another task's attachment of the same directory, closed by this attach.
    pub replaced: Option<Attachment>,
    /// Where the base came from: [`FROM_START`] (the merge base of `--start` and the target's tip) or [`FROM_BASE`].
    pub base_from: &'static str,
    /// The work's delivery limits after this attach (None: the policy's).
    pub limits: WorkLimits,
}

/// What `mascc workspace attach` is given.
#[derive(Debug, Clone, Copy)]
pub struct AttachArgs<'a> {
    /// The directory; with `no_dir`, where the agent sees its checkout in its sandbox (`--root`; None: a path of
    /// mascc's own, under the attachment's private git dir).
    pub dir: Option<&'a Path>,
    /// No directory on this machine (`--no-dir`): the host reports the work's state with its hook events.
    pub no_dir: bool,
    /// The commit the directory's content starts from (`--start`), when the repository has it.
    pub start: Option<&'a str>,
    /// The fallback base (`--base`).
    pub base: Option<&'a str>,
    pub task: &'a str,
    pub target: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub title: Option<&'a str>,
    pub for_whom: Option<&'a str>,
    /// `--max-per-delivery`: warnings per delivery for this work (over `warn.max_per_delivery`).
    pub max_per_delivery: Option<Limit>,
    /// `--interruptions-per-hour`: this work's ceiling on interruptions, across its sessions (over `signals.budget`).
    pub interruptions_per_hour: Option<Limit>,
    pub lease_ttl_ms: i64,
    pub now: i64,
    /// `--content` (else `MASCC_SYNC_CONTENT` of the attaching process): `metadata` records that no file content of
    /// this work leaves its host (spec/distributed.md §7); never loosened by a later attach.
    pub content: Option<&'static str>,
}

/// A delivery limit an attach gives: a number, or back to the policy's (`policy`). Not given: the earlier attach's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    Set(i64),
    Policy,
}

impl Limit {
    /// `--max-per-delivery <n>`: `policy`, or 1 to [`MAX_PER_DELIVERY_LIMIT`]; Err: why not.
    pub fn per_delivery(given: &str) -> std::result::Result<Self, String> {
        Self::parse(given, 1, MAX_PER_DELIVERY_LIMIT).map_err(|_| format!("--max-per-delivery: expected a whole number from 1 to {MAX_PER_DELIVERY_LIMIT}, or `policy`, got {given:?}"))
    }

    /// `--interruptions-per-hour <n>`: `policy`, or a whole number (0: no ceiling); Err: why not.
    pub fn per_hour(given: &str) -> std::result::Result<Self, String> {
        Self::parse(given, 0, 1_000_000).map_err(|_| format!("--interruptions-per-hour: expected a whole number (0: no ceiling), or `policy`, got {given:?}"))
    }

    fn parse(given: &str, min: i64, max: i64) -> std::result::Result<Self, ()> {
        if given == "policy" {
            return Ok(Self::Policy);
        }
        match given.parse::<i64>() {
            Ok(n) if (min..=max).contains(&n) && given.bytes().all(|b| b.is_ascii_digit()) => Ok(Self::Set(n)),
            _ => Err(()),
        }
    }
}

/// `base_from` of an attach whose base is the merge base of `--start` and the target's tip.
pub const FROM_START: &str = "start";
/// `base_from` of an attach whose base is `--base`.
pub const FROM_BASE: &str = "base";

/// The base an attach starts from, and where it came from: the merge base of `start` and the tip of `target` when all
/// three resolve (a merge of the target into the work: the target commit merged in; a session going on after its work
/// landed: `start` itself; a plain start: `start`), else `base`. Err: neither gives a commit of the repository.
fn effective_base(cwd: &str, start: Option<&str>, target: Option<&str>, base: Option<&str>) -> Result<(String, &'static str)> {
    let commit = |c: &str| rev_parse(cwd, &format!("{c}^{{commit}}"));
    if let (Some(s), Some(t)) = (start.and_then(commit), target.and_then(|t| rev_parse(cwd, &format!("refs/heads/{t}")))) {
        if let Some(mb) = merge_base(cwd, &s, &t) {
            return Ok((mb, FROM_START));
        }
    }
    match base {
        Some(b) => commit(b).map(|c| (c, FROM_BASE)).ok_or_else(|| Error::Msg(format!("{b} is not a commit of the repository (the base must be in its objects)"))),
        None => Err(Error::Msg(match (start, target) {
            (None, _) => "--start or --base is required".to_string(),
            (Some(_), None) => "--start needs a target (--target, or the task's earlier attach's) and there is none; give --base".to_string(),
            (Some(s), Some(t)) => format!("--start {s} gives no base (not a commit of the repository, no branch {t}, or no common history with it); give --base"),
        })),
    }
}

/// The labels and target an earlier attach of the workspace `ws_id` gave (sticky until given again), from the store:
/// they outlive the attachment (a task going on after its work landed or ended).
fn earlier_labels(db: &Db, ws_id: &str) -> Result<serde_json::Value> {
    let v = db.get_meta(&kind::labels_key(ws_id))?.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or(json!({}));
    Ok(v)
}

/// How text for people (status, the landed list) names the work of the attached workspace `ws_id`:
/// [`kind::display_name`] from the labels the store keeps, which outlive its attachment (a landed or ended work).
pub fn display_name(db: &Db, ws_id: &str) -> mascc_stig_store::StoreResult<String> {
    let v = stored_labels(db, ws_id)?;
    Ok(kind::display_name(v["agent"].as_str(), v["title"].as_str(), v["for"].as_str()))
}

/// Where text for people would name a workspace (its agent named apart): the attached workspace `ws_id`'s labels
/// (`for Ada; "Add a glossary"`), or `an attached work`.
pub fn place_name(db: &Db, ws_id: &str) -> mascc_stig_store::StoreResult<String> {
    let v = stored_labels(db, ws_id)?;
    Ok(kind::labels_of(v["title"].as_str(), v["for"].as_str()).unwrap_or_else(|| "an attached work".into()))
}

fn stored_labels(db: &Db, ws_id: &str) -> mascc_stig_store::StoreResult<serde_json::Value> {
    Ok(db.get_meta(&kind::labels_key(ws_id))?.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or(json!({})))
}

/// The target the task's work is judged against: given, else the one recorded at an attach, else the integration branch.
fn target_of(db: &Db, ctx: &RepoContext, ws_id: &str, given: Option<&str>) -> Result<Option<String>> {
    if let Some(t) = given {
        return Ok(Some(t.to_string()));
    }
    if let Some(t) = db.get_workspace(ws_id)?.and_then(|w| w.target) {
        return Ok(Some(t));
    }
    let setup = db.get_meta("target")?;
    let policy = crate::check::policy_for(ctx, None).ok();
    let configured = policy.as_ref().and_then(|p| p.target.as_deref());
    Ok(mascc_stig_git::target::integration_target(&ctx.repo, &mascc_stig_git::target::TargetHints { configured, setup: setup.as_deref(), ..Default::default() }))
}

/// Attach `dir` (a directory its host manages, whose files are the repository at `base` plus edits) to `task`: the
/// task's attached workspace, at this directory from now on. Its open work, if any, continues here: an `attach` event,
/// its lease renewed, and, when the new base brings in commits of the target, a `refresh` (as a merge of the target).
pub fn attach(db: &Db, ctx: &RepoContext, args: &AttachArgs) -> Result<AttachOutcome> {
    let (task, now, lease_ttl_ms) = (args.task, args.now, args.lease_ttl_ms);
    if let Some(why) = kind::task_problem(task) {
        return Err(Error::Msg(why));
    }
    // The task's workspace: its attachment here, else the workspace of its open work that another host began (this
    // attach continues it), else this machine's for the task.
    let ws_id = task_workspace(db, ctx, task)?;
    let own_root;
    let dir = match args.dir {
        Some(d) => d,
        None if args.no_dir => {
            own_root = kind::git_dir(&ctx.data_dir, &ws_id).join(kind::NO_DIR_ROOT);
            own_root.as_path()
        }
        None => return Err(Error::Msg("which directory? (or --no-dir)".into())),
    };
    let earlier = earlier_labels(db, &ws_id)?;
    let sticky = |given: Option<&str>, key: &str| given.map(str::to_string).or_else(|| earlier[key].as_str().map(str::to_string));
    let (target, agent, title, for_whom) = (sticky(args.target, "target"), sticky(args.agent, "agent"), sticky(args.title, "title"), sticky(args.for_whom, "for"));
    let limit = |given: Option<Limit>, key: &str| match given {
        Some(Limit::Set(n)) => Some(n),
        Some(Limit::Policy) => None,
        None => earlier[key].as_i64(),
    };
    let limits = WorkLimits { max_per_delivery: limit(args.max_per_delivery, "max_per_delivery"), interruptions_per_hour: limit(args.interruptions_per_hour, "interruptions_per_hour") };
    let (base, base_from) = effective_base(&ctx.cwd(), args.start, target.as_deref(), args.base)?;
    let req = kind::AttachRequest {
        data_dir: &ctx.data_dir,
        common_dir: &ctx.repo.common_dir,
        coordinator: &ctx.repo.workspace_root,
        workspaces: &ctx.workspaces,
        dir,
        no_dir: args.no_dir,
        base: &base,
        task,
        target: target.as_deref(),
        agent: agent.as_deref(),
        title: title.as_deref(),
        for_whom: for_whom.as_deref(),
        now,
        id: Some(&ws_id),
    };
    let done = kind::attach(&req).map_err(Error::Msg)?;
    let a = done.attachment.clone();
    let ws = a.workspace();
    let target = target_of(db, ctx, &ws.id, a.target.as_deref())?;
    let cwd = ctx.cwd();
    let txn = in_tx(db, |db| {
        let created = db.find_workspace(&ws.id)?.and_then(|w| w.created_at.filter(|_| w.removed_at.is_none()));
        db.record_workspace(&WorkspaceRow {
            workspace: ws.clone(),
            owner: a.agent.clone(),
            branch: None,
            base_commit: Some(a.base.clone()),
            target: a.target.clone(),
            origin: ATTACHED.into(),
            name: Some(a.title.clone().unwrap_or_else(|| a.task.clone())),
            task_key: Some(a.task.clone()),
            created_at: Some(created.unwrap_or(now)),
            removed_at: None,
        })?;
        // A new attempt: the calls its earlier sessions left in flight (killed between Pre and Post) are over, so that
        // they never hold back anything.
        db.conn().execute(
            "UPDATE call SET status = 'abandoned', ts_post = ?1, duration_ms = CASE WHEN ts_pre IS NULL THEN NULL ELSE ?1 - ts_pre END, error = 'no result before the task was attached again'
              WHERE status = 'pending' AND workspace_id = ?2",
            mascc_stig_store::rusqlite::params![now, ws.id],
        )?;
        // Its earlier sessions are over too (the host sends no SessionEnd): their undelivered warnings go to the work's
        // next session at its first event (spec/hooks.md "The feed and the hook"). One that is heard of again is live.
        db.conn().execute(
            "UPDATE session SET ended_at = ?1, end_reason = 'reattached' WHERE workspace_id = ?2 AND ended_at IS NULL",
            mascc_stig_store::rusqlite::params![now, ws.id],
        )?;
        db.set_meta(
            &kind::labels_key(&ws.id),
            Some(&json!({ "agent": a.agent, "title": a.title, "for": a.for_whom, "target": a.target, "max_per_delivery": limits.max_per_delivery, "interruptions_per_hour": limits.interruptions_per_hour }).to_string()),
        )?;
        if let Some(c) = args.content {
            mascc_stig_store::log::tighten_workspace_content(db, &ws.id, c)?;
        }
        let Some(t) = db.list_txns(Some("open"), Some(&ws.id))?.pop() else { return Ok(None) };
        let prev = done.previous.as_ref();
        // The task's work another host continued (or released): this host continues it from now on, under its global
        // id; that host learns it from this host's log (spec/distributed.md "A work's current host").
        let handoff = mascc_stig_store::log::take_over(db, t.id)?;
        let mut detail = json!({ "dir": a.root, "base": a.base, "from": prev.map(|p| &p.root), "fromBase": prev.map(|p| &p.base) });
        if let Some(from) = &handoff {
            detail["handoff"] = json!({ "from": if from.is_empty() { None } else { Some(from) } });
        }
        db.insert_txn_event(t.id, ATTACH_EVENT, now, Some(&detail))?;
        // The new base brought the target's commits in (the host merged the target): the snapshot moved forward.
        if let (Some(p), Some(target)) = (prev.filter(|p| p.base != a.base), &target) {
            if let Some(tip) = rev_parse(&cwd, &format!("refs/heads/{target}")) {
                if let (Some(from), Some(to)) = (merge_base(&cwd, &tip, &p.base), merge_base(&cwd, &tip, &a.base)) {
                    if from != to && mascc_stig_git::git::is_ancestor(&cwd, &from, &to) {
                        db.insert_txn_event(t.id, "refresh", now, Some(&json!({ "from": from, "to": to, "target": target, "origin": "attach" })))?;
                    }
                }
            }
        }
        db.renew_lease(t.id, now, lease_ttl_ms)?;
        Ok(Some(t.id))
    })?;
    Ok(AttachOutcome { attachment: a, workspace: ws, txn, previous: done.previous, replaced: done.replaced, base_from, limits })
}

/// The workspace of the task `task` (spec/distributed.md "A work's current host"): its attachment on this machine;
/// else the attached workspace of its newest open work (another host's: an attach here continues it); else this
/// machine's id for the task ([`kind::id_for`]).
pub fn task_workspace(db: &Db, ctx: &RepoContext, task: &str) -> Result<String> {
    let mine = kind::id_for(this_machine(), task);
    if kind::get(&ctx.data_dir, &mine).is_some() {
        return Ok(mine);
    }
    if let Some(a) = kind::list(&ctx.data_dir).into_iter().find(|a| a.task == task && a.machine == this_machine()) {
        return Ok(a.id);
    }
    let open: Option<String> = db.one(
        "SELECT t.workspace_id FROM txn t JOIN workspace w ON w.id = t.workspace_id WHERE t.status = 'open' AND t.task_key = ? AND w.kind = ? ORDER BY t.id DESC LIMIT 1",
        mascc_stig_store::rusqlite::params![task, ATTACHED],
    )?;
    Ok(open.unwrap_or(mine))
}

/// The task's open work: its attached workspace's, else the newest open work recorded for the task (`MASCC_TASK`).
pub fn open_work_of_task(db: &Db, task: &str) -> Result<Option<TxnRow>> {
    let id = kind::id_for(this_machine(), task);
    if let Some(t) = db.list_txns(Some("open"), Some(&id))?.pop() {
        return Ok(Some(t));
    }
    let mut st = db.conn().prepare_cached("SELECT * FROM txn_workspace WHERE status = 'open' AND task_key = ? ORDER BY id DESC LIMIT 1")?;
    let mut rows = st.query_map([task], TxnRow::from_row)?;
    Ok(rows.next().transpose()?)
}

/// Is the task's open work `txn` this host's to end (land, abort)? Err, naming the host that continues it, when another
/// host does (its attach of the task continued it: spec/distributed.md "A work's current host"), or none does (it was
/// released): that host's log ends it, and this host learns it from there. `does` says what that host does
/// (`records its landing`).
pub fn ensure_continued_here(db: &Db, task: &str, txn: &TxnRow, does: &str) -> Result<()> {
    let me = mascc_stig_store::log::store_host(db)?;
    match txn.current() {
        Some("") => Err(Error::Msg(format!(
            "the task {task}'s work ({}) was released, and no host continues it: attach the task on this host first (`mascc workspace attach --task {task}`), which continues it here",
            txn.global_id()
        ))),
        Some(h) if h != me => Err(Error::Msg(format!("the task {task}'s work ({}) is continued by host {h} now, not this one ({me}): that host {does}", txn.global_id()))),
        _ => Ok(()),
    }
}

/// The task's attachment on this machine (None: not attached, or closed): at this machine's id for the task, or at the
/// id of the task's work that another host began and this one continues.
pub fn attachment_of_task(ctx: &RepoContext, task: &str) -> Option<Attachment> {
    kind::get(&ctx.data_dir, &kind::id_for(this_machine(), task)).or_else(|| kind::list(&ctx.data_dir).into_iter().find(|a| a.task == task && a.machine == this_machine()))
}

/// What [`release`] did.
#[derive(Debug, Clone)]
pub struct Released {
    pub txn: TxnRow,
    /// It was released already (no host continued it since): nothing changed.
    pub already: bool,
    /// The attachment on this machine was closed.
    pub detached: bool,
}

/// `mascc workspace release --task <key>`: this host gives up the task's open work, for another host (or this one,
/// later) to continue it with an attach of the task (spec/distributed.md "A work's current host"). The work stays open
/// under its global id: a `release` event, logged, after which no host continues it; its sessions here end
/// (`released`: their undelivered warnings go to its next session), its calls in flight are abandoned, and its
/// attachment here closes (its workspace row stays: the work is in it). Err: no open work, a work of another kind, a
/// work another host continues.
pub fn release(db: &Db, ctx: &RepoContext, task: &str, now: i64) -> Result<Released> {
    let txn = open_work_of_task(db, task)?.ok_or_else(|| Error::Msg(format!("no open work for task {task}")))?;
    if txn.workspace.kind != ATTACHED {
        return Err(Error::Msg(format!("the task {task}'s work (txn #{}) is not in an attached workspace: only an attached work is continued by another host's attach", txn.id)));
    }
    let me = mascc_stig_store::log::store_host(db)?;
    match txn.current() {
        Some("") => return Ok(Released { txn, already: true, detached: false }),
        Some(h) if h != me => {
            return Err(Error::Msg(format!("the task {task}'s work ({}) is continued by host {h}, not this one ({me}): that host releases it", txn.global_id())));
        }
        _ => {}
    }
    let ws = txn.workspace.id.clone();
    in_tx(db, |db| {
        mascc_stig_store::log::release(db, txn.id, now, Some(&json!({ "host": me })))?;
        db.conn().execute(
            "UPDATE call SET status = 'abandoned', ts_post = ?1, duration_ms = CASE WHEN ts_pre IS NULL THEN NULL ELSE ?1 - ts_pre END, error = 'no result before the task was released'
              WHERE status = 'pending' AND workspace_id = ?2",
            mascc_stig_store::rusqlite::params![now, ws],
        )?;
        db.conn().execute("UPDATE session SET ended_at = ?1, end_reason = 'released' WHERE workspace_id = ?2 AND ended_at IS NULL", mascc_stig_store::rusqlite::params![now, ws])?;
        Ok(())
    })?;
    let detached = kind::get(&ctx.data_dir, &ws).is_some_and(|a| a.machine == this_machine()) && kind::detach(&ctx.data_dir, &ws);
    let txn = db.get_txn(txn.id)?.unwrap_or(txn);
    Ok(Released { txn, already: false, detached })
}

/// Close the attachment of `ws` (its work is closed): its private git dir and published state go, and its row is
/// marked removed. Nothing in its directory changes. Whether it was attached.
pub fn detach(db: &Db, ctx: &RepoContext, ws_id: &str, now: i64) -> Result<bool> {
    let was = kind::detach(&ctx.data_dir, ws_id);
    if db.find_workspace(ws_id)?.is_some_and(|w| w.workspace.kind == ATTACHED) {
        db.mark_workspace_removed(ws_id, now)?;
    }
    Ok(was)
}

/// What [`record_landing`] did.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub txn: Option<i64>,
    pub commit: String,
    pub target: Option<String>,
    /// Open works warned about what the landing changed.
    pub notified: i64,
    pub detached: bool,
    /// The commit is not in the repository (nor the store's object database) yet: the landing is recorded, and what it
    /// means for the other works is worked out once its objects arrive ([`resolve_pending_landings`]).
    pub pending: bool,
}

/// The meta key prefix of a landing recorded before its commit's objects were here: `landing_pending:<txn id>` =
/// `{"commit", "target"}`.
pub const LANDING_PENDING: &str = "landing_pending:";

/// Is `s` a full object id (40 or 64 hex digits)?
fn full_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The store's haves of the remote's branches: `refs/mascc-have/heads/<branch>` in its object database (a sync's
/// `--refs-in` keeps them there: mascc-stig-hooks `sync::HAVES`).
pub const HAVES: &str = "refs/mascc-have/heads/";

/// The store's object database (`objects.git` in its state directory), when there is one.
fn store_odb(ctx: &RepoContext) -> Option<std::path::PathBuf> {
    let o = ctx.data_dir.join("objects.git");
    (o.join("HEAD").is_file() && o.join("objects").is_dir()).then_some(o)
}

/// What a landing is judged with (spec/distributed.md "A landing whose commit is not here"): the repository's objects
/// and the store's (read as alternates, never written), and, for `target`, the newer of the repository's branch and
/// the store's have of it (the have when it descends from the repository's branch, or the repository has none). A host
/// that lands on the remote need not move any ref of the repository: its next `--refs-in` brings the remote's branch.
pub fn landing_view(ctx: &RepoContext, target: Option<&str>) -> mascc_stig_git::git::View {
    use mascc_stig_git::git::{git_maybe, with_view, View};
    let Some(odb) = store_odb(ctx) else { return View::default() };
    let objects = View { objects: vec![odb.join("objects")], heads: vec![] };
    let Some(t) = target else { return objects };
    let cwd = ctx.cwd();
    let have = git_maybe(&odb, &["rev-parse", "--verify", "--quiet", &format!("{HAVES}{t}^{{commit}}")]).filter(|h| full_oid(h));
    let Some(have) = have else { return objects };
    let here = with_view(View::default(), || rev_parse(&cwd, &format!("refs/heads/{t}")));
    let newer = with_view(objects.clone(), || match &here {
        None => true,
        Some(h) => h != &have && git_maybe(&cwd, &["merge-base", "--is-ancestor", h, &have]).is_some(),
    });
    if newer {
        View { heads: vec![(t.to_string(), have)], ..objects }
    } else {
        objects
    }
}

/// The landings recorded with `land --record` of a commit the repository lacked (or learned from another host's log
/// before the commit was here), whose commit is here now: fetched into the repository, or into the store's object
/// database by a sync (`--refs-in`). What they mean is worked out now, as `land --record` does it for a commit it has,
/// through [`landing_view`] (the commit's first parent recorded as the target's tip then; the other open works told
/// what the landing changed, when `landing.warn`). The landings it resolved, by work.
pub fn resolve_pending_landings(db: &Db, ctx: &RepoContext) -> Result<Vec<i64>> {
    let rows: Vec<(String, String)> = {
        let mut st = db.conn().prepare("SELECT key, value FROM meta WHERE key LIKE 'landing_pending:%' ORDER BY key")?;
        let v = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<std::result::Result<Vec<_>, _>>()?;
        v
    };
    let cwd = ctx.cwd();
    let mut done = vec![];
    for (key, value) in rows {
        let Some(id) = key.strip_prefix(LANDING_PENDING).and_then(|i| i.parse::<i64>().ok()) else { continue };
        let v: serde_json::Value = serde_json::from_str(&value).unwrap_or_default();
        let (Some(commit), target) = (v["commit"].as_str(), v["target"].as_str()) else { continue };
        let view = landing_view(ctx, target);
        let found = mascc_stig_git::git::with_view(view.clone(), || rev_parse(&cwd, &format!("{commit}^{{commit}}")).map(|_| rev_parse(&cwd, &format!("{commit}^1"))));
        let Some(parent) = found else { continue };
        in_tx(db, |db| {
            db.conn().execute("UPDATE commit_rec SET target_tip = ? WHERE txn_id = ? AND candidate = ? AND target_tip IS NULL", mascc_stig_store::rusqlite::params![parent, id, commit])?;
            db.set_meta(&key, None)?;
            Ok(())
        })?;
        if let (Some(t), Some(tn)) = (db.get_txn(id)?, target) {
            mascc_stig_git::git::with_view(view, || -> Result<()> {
                let policy = crate::check::landing_policy(ctx, &cwd, tn)?;
                if policy.landing.warn {
                    crate::land::notify_others(db, ctx, &t, tn, &policy);
                }
                Ok(())
            })?;
            crate::state::queue(ctx, crate::state::Job::Landed(t.id, true));
        }
        done.push(id);
    }
    Ok(done)
}

/// Another host's landing of the work `txn` in `commit` on `target`, applied from its log: the other open works are
/// told what it changed (through [`landing_view`]) when the commit is here, in the repository or the store's object
/// database; else it waits for the commit as a `land --record` of a commit this host lacks waits
/// ([`resolve_pending_landings`]). True: told now.
pub fn landed_elsewhere(db: &Db, ctx: &RepoContext, txn: &TxnRow, commit: Option<&str>, target: &str, policy: &mascc_stig_core::Policy) -> (bool, Option<Error>) {
    let cwd = ctx.cwd();
    let view = landing_view(ctx, Some(target));
    if let Some(c) = commit.filter(|c| full_oid(c)) {
        let here = mascc_stig_git::git::with_view(view.clone(), || rev_parse(&cwd, &format!("{c}^{{commit}}")).is_some());
        if !here {
            let key = format!("{LANDING_PENDING}{}", txn.id);
            let r = db.set_meta(&key, Some(&json!({ "commit": c.to_ascii_lowercase(), "target": target }).to_string()));
            return (false, r.err().map(Error::from));
        }
    }
    let (_, err) = mascc_stig_git::git::with_view(view, || crate::land::notify_others(db, ctx, txn, target, policy));
    (true, err)
}

/// `mascc land --record <commit> --task <key>`: the host landed the task's work in `commit` (its own merge commit, or the
/// work's): the work is closed as landed there (a `commit_rec` row, result `landed`, whose candidate is the commit and
/// whose target tip is its first parent), its task's reservation released, the other open works told what it changed,
/// and the attachment closed.
pub fn record_landing(db: &Db, ctx: &RepoContext, task: &str, commit: &str, target: Option<&str>, now: i64) -> Result<Recorded> {
    let cwd = ctx.cwd();
    // A commit the store's object database has (a `--refs-in` brought the remote's branch) is here, as one the
    // repository has. A commit neither has (the host landed it on the remote, and its objects have not reached this
    // host): with `--target`, recorded by its full id; what it means for the other works waits for its objects.
    let found = mascc_stig_git::git::with_view(landing_view(ctx, None), || rev_parse(&cwd, &format!("{commit}^{{commit}}")));
    let (commit, pending) = match found {
        Some(c) => (c, false),
        None if target.is_some() && full_oid(commit) => (commit.to_ascii_lowercase(), true),
        None if full_oid(commit) => return Err(Error::Msg(format!("{commit} is not a commit of the repository: give --target <branch> to record a landing whose objects have not arrived yet"))),
        None => return Err(Error::Msg(format!("{commit} is not a commit of the repository (a landing whose objects have not arrived yet is recorded by its full id, with --target)"))),
    };
    let txn = open_work_of_task(db, task)?;
    // Another host's work under `sync.content: metadata`: its code never left its host, which lands it and logs it
    // (spec/distributed.md §7).
    if let Some(t) = txn.as_ref().filter(|t| t.current().is_some_and(|h| mascc_stig_store::log::store_host(db).is_ok_and(|me| me != h))) {
        if mascc_stig_store::log::work_content(db, t.id)? == mascc_stig_core::policy::CONTENT_METADATA {
            return Err(Error::Msg(format!(
                "the task {task}'s work ({}) is host {}'s, under sync.content: metadata: its host lands it and records it, and this host learns it from its log",
                t.global_id(),
                t.current().unwrap_or("?")
            )));
        }
    }
    // A work another host continues now (or none does): its landing is that host's to record.
    if let Some(t) = &txn {
        ensure_continued_here(db, task, t, "records its landing (`mascc land --record` there), and this host learns it from its log")?;
    }
    let ws_id = txn.as_ref().map(|t| t.workspace.id.clone()).unwrap_or_else(|| task_workspace(db, ctx, task).unwrap_or_else(|_| kind::id_for(this_machine(), task)));
    let target = target_of(db, ctx, &ws_id, target)?;
    let mut notified = 0;
    if let Some(t) = &txn {
        let view = landing_view(ctx, target.as_deref());
        let parent = if pending { None } else { mascc_stig_git::git::with_view(view.clone(), || rev_parse(&cwd, &format!("{commit}^1"))) };
        let base = t.base_commit.clone();
        let tname = target.clone().unwrap_or_default();
        in_tx(db, |db| {
            mascc_stig_store::land::insert_commit_rec(
                db,
                &mascc_stig_store::land::CommitRec {
                    txn_id: t.id,
                    target: &tname,
                    base: base.as_deref(),
                    target_tip: parent.as_deref(),
                    candidate: Some(&commit),
                    result: "landed",
                    reason: Some("recorded by its host (land --record)"),
                    attempts: 1,
                    checks_json: "[]".into(),
                    started_at: now,
                    finished_at: now,
                    cause: "landed",
                    waits_for_json: None,
                },
            )?;
            release_reservations(db, &t.task_key.clone().unwrap_or_else(|| t.id.to_string()), now, "landed")?;
            // `tip` and `target_tip` as any landing's commit event has them: what another host judges the change by.
            db.set_txn_status(t.id, "committed", now, Some(&json!({ "landed": commit, "target": target, "via": "record", "tip": commit, "target_tip": parent })))?;
            if pending {
                db.set_meta(&format!("{LANDING_PENDING}{}", t.id), Some(&json!({ "commit": commit, "target": target }).to_string()))?;
            }
            Ok(())
        })?;
        if let Some(tn) = target.as_ref().filter(|_| !pending) {
            notified = mascc_stig_git::git::with_view(view, || -> Result<i64> {
                let policy = crate::check::landing_policy(ctx, &cwd, tn)?;
                Ok(if policy.landing.warn { crate::land::notify_others(db, ctx, t, tn, &policy).0 } else { 0 })
            })?;
        }
        crate::state::queue(ctx, crate::state::Job::Landed(t.id, true));
    }
    // The task's attachment closes (the work's workspace, if of another kind, stays: only its work landed).
    let att = attachment_of_task(ctx, task).map(|a| a.id).unwrap_or_else(|| kind::id_for(this_machine(), task));
    let detached = detach(db, ctx, &att, now)?;
    Ok(Recorded { txn: txn.map(|t| t.id), commit, target, notified, detached, pending })
}

/// What [`abandon_idle`] did for one attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Abandoned {
    pub workspace: String,
    pub task: String,
    pub txn: Option<i64>,
}

/// When the attachment's work was last heard of: its attach, its sessions' events, its open work's calls, its begin,
/// re-attaches, prepares, holds and resumes, and the end (`--until`) of its last hold.
fn last_heard(db: &Db, a: &Attachment, txn: Option<&TxnRow>, now: i64) -> Result<i64> {
    let mut last = a.attached_at;
    let seen: Option<Option<i64>> = db.one("SELECT MAX(last_seen_at) FROM session WHERE workspace_id = ?", [&a.id])?;
    last = last.max(seen.flatten().unwrap_or(0));
    if let Some(t) = txn {
        // Its own news (spec/store.md §5.4), the same as others' warnings judge its liveness by.
        last = last.max(mascc_stig_store::lease::last_heard(db, t, now)?);
    }
    Ok(last)
}

/// The reason recorded on a work abandoned for idleness.
pub const IDLE: &str = "idle";

/// Abort the open work of every attachment on this machine that nothing was heard of for `after_ms` (no event of its
/// sessions, no call, no attach), and close the attachment: its host may never say that the work ended (a session
/// closed elsewhere). As `mascc abort`: its task's reservation released, its undelivered warnings withdrawn, the
/// agents that read its uncommitted changes warned. Each in its own store transaction.
pub fn abandon_idle(db: &Db, ctx: &RepoContext, after_ms: i64, now: i64) -> Result<Vec<Abandoned>> {
    abandon_idle_except(db, ctx, after_ms, now, None)
}

/// [`abandon_idle`], but never the workspace `except` (the hook's own: its event is news of it).
pub fn abandon_idle_except(db: &Db, ctx: &RepoContext, after_ms: i64, now: i64, except: Option<&str>) -> Result<Vec<Abandoned>> {
    let mut out = vec![];
    for a in kind::list(&ctx.data_dir) {
        if a.machine != this_machine() || Some(a.id.as_str()) == except {
            continue;
        }
        let txn = db.list_txns(Some("open"), Some(&a.id))?.pop();
        // A held work waits for a person, as its host said: never abandoned while the hold holds.
        if let Some(t) = &txn {
            if mascc_stig_store::lease::held(db, t.id, now)?.is_some() {
                continue;
            }
        }
        let last = last_heard(db, &a, txn.as_ref(), now)?;
        if now - last < after_ms {
            continue;
        }
        if let Some(t) = &txn {
            in_tx(db, |db| {
                let still = db.get_txn(t.id)?.is_some_and(|x| x.status == "open");
                if still {
                    db.set_txn_status(t.id, "aborted", now, Some(&json!({ "explicit": false, "reason": IDLE, "idle_ms": now - last, "after_ms": after_ms })))?;
                    release_reservations(db, &t.task_key.clone().unwrap_or_else(|| t.id.to_string()), now, IDLE)?;
                    reader_notices(db, t.id, now, true)?;
                }
                Ok(())
            })?;
        }
        detach(db, ctx, &a.id, now)?;
        out.push(Abandoned { workspace: a.id.clone(), task: a.task.clone(), txn: txn.map(|t| t.id) });
    }
    Ok(out)
}

/// The sentence `mascc land` (and a landing through the SDK) refuses an attached workspace's work with.
pub fn land_refusal(txn: &TxnRow, task: Option<&str>) -> String {
    let key = task.or(txn.task_key.as_deref()).unwrap_or("<task>");
    format!(
        "txn #{} is the work of an attached workspace ({}): its host manages that directory and lands its work itself; once it has, it records the landing with `mascc land --record <commit> --task {key}`",
        txn.id, txn.workspace.locator
    )
}

#[cfg(test)]
mod tests {
    use super::Limit;

    #[test]
    fn a_limit_is_a_whole_number_in_range_or_policy() {
        assert_eq!(Limit::per_delivery("1"), Ok(Limit::Set(1)));
        assert_eq!(Limit::per_delivery("20"), Ok(Limit::Set(20)));
        assert_eq!(Limit::per_delivery("policy"), Ok(Limit::Policy));
        for bad in ["0", "21", "+3", "1.0", "", "two", "-1"] {
            assert!(Limit::per_delivery(bad).is_err(), "{bad:?}");
        }
        assert_eq!(Limit::per_hour("0"), Ok(Limit::Set(0)));
        assert_eq!(Limit::per_hour("40"), Ok(Limit::Set(40)));
        for bad in ["-1", "1.5", "many", " 3"] {
            assert!(Limit::per_hour(bad).is_err(), "{bad:?}");
        }
    }
}
