//! A transaction's workspace, reached only through its kind (mascc-stig-git `kinds`): its content and
//! snapshot, whether it is still there, and the target its kind lands on. No analysis reads a workspace's files or runs
//! git in a workspace's directory itself.

use std::path::Path;

use mascc_stig_core::workspace::{Content, Target, Workspace};
use mascc_stig_git::kinds;

use crate::RepoContext;

/// The workspace's current state (None: gone, or not reachable from here).
pub fn content(ws: &Workspace) -> Option<Box<dyn Content>> {
    kinds::content(ws)
}

/// Its uncommitted changes (git's short status; empty: none). None: it can't be read.
pub fn status(ws: &Workspace) -> Option<String> {
    content(ws)?.status()
}

/// The commit it is on.
pub fn head(ws: &Workspace) -> Option<String> {
    content(ws)?.head()
}

/// The reflog of `branch` of the workspace `ws` (newest first), as `git reflog show --date=unix
/// --format=%H%x09%gd%x09%gs` prints it: its kind's (a clone's own, published), else the coordinator's at `cwd`.
pub fn branch_reflog(cwd: &Path, ws: &Workspace, branch: &str) -> Option<String> {
    content(ws).and_then(|c| c.branch_reflog()).or_else(|| mascc_stig_git::git_maybe(cwd, &["reflog", "show", "--date=unix", "--format=%H%x09%gd%x09%gs", &format!("refs/heads/{branch}")]))
}

/// Whether it is still there.
pub fn exists(ws: &Workspace) -> bool {
    kinds::exists(ws)
}

/// The target `name` as the kind of `ws` lands on it (the local kind's when there is no workspace), in the
/// coordinator's clone (`ctx`).
pub fn target(ctx: &RepoContext, ws: Option<&Workspace>, name: &str) -> Box<dyn Target> {
    let kind = ws.and_then(kinds::of).unwrap_or_else(kinds::local);
    kind.target(Path::new(&ctx.cwd()), name)
}

/// The event that marks a transaction opened from the workspace's diff, not by a hook or an SDK call (the
/// isolation profile: no hook per tool call is required).
pub const FROM_DIFF: &str = "from_diff";

/// The open work of a workspace no hook and no SDK observation opened: a workspace is known by its
/// branch and its base even if no hook ever ran. When the workspace has none open and its HEAD has commits `target`
/// doesn't have (or uncommitted changes), a transaction is opened for it, based at the merge base of its HEAD and the
/// target: its write set is then the diff against that base, as for any work. None: it has open work already (the
/// caller looks for it first), nothing to land, or no branch and no target to judge it against.
pub fn open_from_diff(db: &crate::Db, ctx: &RepoContext, ws: &Workspace, target: &str, now: i64) -> crate::Result<Option<mascc_stig_core::TxnRow>> {
    use mascc_stig_store::Store;
    if !ws.is_here() && !mascc_stig_core::workspace::is_clone_kind(&ws.kind) {
        return Ok(None);
    }
    if let Some(t) = db.list_txns(Some("open"), Some(&ws.id))?.pop() {
        return Ok(Some(t));
    }
    let branch = kinds::branch_of(ws);
    if branch.as_deref() == Some(target) {
        return Ok(None);
    }
    let (Some(head), Some(tip)) = (head(ws), self::target(ctx, Some(ws), target).tip()) else { return Ok(None) };
    let cwd = ctx.cwd();
    let ahead = !mascc_stig_git::git::commits_between(&cwd, &tip, &head).is_empty();
    let dirty = status(ws).is_some_and(|s| !s.trim().is_empty());
    if !ahead && !dirty {
        return Ok(None);
    }
    // Work dropped on purpose (`mascc abort`) stays dropped until the workspace commits again.
    let last = db.list_txns(None, Some(&ws.id))?.into_iter().filter(|t| t.branch == branch).max_by_key(|t| t.id);
    if let Some(t) = last.filter(|t| t.status == "aborted") {
        let committed_ms = mascc_stig_git::git::git_maybe(&cwd, &["log", "-1", "--format=%ct", &head]).and_then(|s| s.trim().parse::<i64>().ok()).map(|s| s * 1000);
        if committed_ms.is_none_or(|c| t.ended_at.is_some_and(|e| c <= e)) {
            return Ok(None);
        }
    }
    let base = mascc_stig_git::git::merge_base(&cwd, &tip, &head).unwrap_or(head);
    let id = crate::land::in_tx(db, |db| {
        let id = db.open_txn_for(ws, branch.as_deref(), Some(&base), now, None)?;
        db.insert_txn_event(id, FROM_DIFF, now, Some(&serde_json::json!({ "base_commit": base, "target": target })))?;
        Ok(id)
    })?;
    Ok(db.get_txn(id)?)
}

/// Whether no call of `txn` was recorded: no hook and no SDK observation saw its work, so its reads are unknown (the
/// landing judges it from its diff alone, and says once that stale reads were not checked).
pub fn uncaptured(db: &crate::Db, txn_id: i64) -> bool {
    db.one::<i64>("SELECT COUNT(*) FROM call WHERE txn_id = ?1", [txn_id]).ok().flatten().unwrap_or(0) == 0
}

/// A workspace whose git link is broken: how (`why`, [`mascc_stig_git::git_worktree::link::LinkBreak::why`])
/// and the sentence for a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Broken {
    pub why: &'static str,
    pub sentence: String,
}

impl Broken {
    /// The error code sync, prepare and commit fail with (`workspace-broken`).
    pub const CODE: &'static str = mascc_stig_git::git_worktree::link::WORKSPACE_BROKEN;
}

/// Is `ws`, a git worktree on this machine, no longer a working worktree of the coordinator's repository (`ctx`)?
/// With `target`, also when its HEAD shares no history with the target. None: it is fine, or it is not a local git
/// worktree (another kind judges its own state).
pub fn broken(ctx: &RepoContext, ws: &Workspace, target: Option<&str>) -> Option<Broken> {
    use mascc_stig_git::git_worktree::link;
    if ws.kind != mascc_stig_core::workspace::GIT_WORKTREE || !ws.is_here() {
        return None;
    }
    let root = Path::new(&ws.locator);
    let repo = link::repo_name(&ctx.repo.common_dir);
    let say = |b: link::LinkBreak| Some(Broken { why: b.why(), sentence: b.sentence(&ws.locator, &repo) });
    if let Some(b) = link::check(root, &ctx.repo.common_dir) {
        return say(b);
    }
    let target = target?;
    let found = mascc_stig_git::gitinfo::find_repo(root)?;
    if link::is_main_checkout(&found) {
        return None;
    }
    let head = mascc_stig_git::gitinfo::read_head(&found);
    let tip = mascc_stig_git::git::rev_parse(ctx.cwd(), &format!("refs/heads/{target}"))?;
    link::check_history(Path::new(&ctx.cwd()), head.commit.as_deref()?, head.branch.as_deref(), target, &tip).and_then(say)
}
