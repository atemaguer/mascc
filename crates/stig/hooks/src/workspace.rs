//! Workspaces, the store side: mascc creates agents' workspaces of the `git-worktree` kind itself
//! where it can (`mascc worktree new`, Claude Code's WorktreeCreate hook, steering) and adopts the ones it didn't create.
//! The kind (mascc-stig-git `git_worktree`) does the git part (names, `git worktree add` / `remove` under its lock, bases);
//! this module records them in the store, copies the agent hooks into a new workspace, and decides which workspaces can
//! go.

use crate::codex_sandbox::{has_codex_sandbox, install_codex_sandbox, SandboxChange, CODEX_CONFIG};
use crate::context::RepoContext;
use crate::settings::{has_workspace_hooks, hook_command, installed_hooks, merge_hooks, read_settings, update_settings_file};
use mascc_stig_core::policy::Policy;
use mascc_stig_core::types::WorkspaceRow;
use mascc_stig_git::git::{git, git_maybe, rev_parse};
use mascc_stig_git::gitinfo::real_path_loose;
use mascc_stig_git::target::{integration_target, TargetHints};
use mascc_stig_git::git_worktree::create as gw;
use mascc_stig_git::git_worktree::files::{update_local_excludes, ExcludeKind, AGENTS};
use mascc_stig_store::{SqliteStore, Store, StoreError};
use std::path::{Path, PathBuf};

pub use mascc_stig_git::git_worktree::create::{main_root, slug, CREATING_ENV};

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// What to create (src/workspace.ts NewWorkspace).
#[derive(Debug, Clone, Default)]
pub struct NewWorkspace<'a> {
    pub name: Option<&'a str>,
    /// Integration branch; default: resolved as for landing (policy, `mascc setup`, the main workspace's branch, main).
    pub target: Option<&'a str>,
    pub task: Option<&'a str>,
    /// Exact directory; default `<workspaces root>/<name>`.
    pub dir: Option<&'a str>,
    pub session_id: Option<&'a str>,
    /// 'mascc' | 'claude-code' | 'steered'.
    pub origin: &'a str,
    pub now: i64,
}

#[derive(Debug, Clone)]
pub struct CreatedWorkspace {
    pub path: String,
    pub branch: String,
    pub base: String,
    pub target: String,
    pub name: String,
    /// Agent hook files installed into the new workspace (copied from the workspace it was created from).
    pub hooks: Vec<String>,
}

impl CreatedWorkspace {
    /// As `JSON.stringify(created)` orders it.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "path": self.path, "branch": self.branch, "base": self.base, "target": self.target, "name": self.name, "hooks": self.hooks })
    }
}

/// Create a workspace on a new branch at the integration branch's tip, record it, and give it this workspace's hooks.
/// Not in a store transaction: `git worktree add` holds the workspace lock, never the store's write lock.
pub fn create_workspace(ctx: &RepoContext, db: Option<&SqliteStore>, policy: &Policy, o: &NewWorkspace<'_>) -> Result<CreatedWorkspace, String> {
    let meta_target = match db {
        Some(db) => db.get_meta("target").map_err(|e| e.to_string())?,
        None => None,
    };
    let configured = policy.target.clone().or(meta_target);
    let created = gw::create_worktree(
        &ctx.repo,
        &ctx.data_dir,
        &ctx.workspaces,
        &gw::NewWorktree {
            name: o.name,
            target: o.target,
            configured_target: configured.as_deref(),
            task: o.task,
            dir: o.dir,
            policy_root: policy.workspaces.root.as_deref(),
            branch_prefix: &policy.workspaces.branch_prefix,
            now_ms: o.now,
        },
    )
    .map_err(|e| e.to_string())?;
    let real = s(&created.path);
    if let Some(db) = db {
        let row = WorkspaceRow {
            workspace: ctx.workspace_at(&created.path),
            owner: o.session_id.map(str::to_string),
            branch: Some(created.branch.clone()),
            base_commit: Some(created.base.clone()),
            target: Some(created.target.clone()),
            origin: o.origin.to_string(),
            name: Some(created.name.clone()),
            task_key: o.task.map(str::to_string),
            created_at: Some(o.now),
            removed_at: None,
        };
        if let Err(e) = db.with_tx(|db| db.record_workspace(&row)) {
            return Err(match e {
                StoreError::Busy { .. } => format!("created {real} (branch {}), but {e}; mascc records it as adopted when a session starts there", created.branch),
                e => e.to_string(),
            });
        }
    }
    let hooks = copy_hooks(&ctx.repo.workspace_root, &created.path);
    Ok(CreatedWorkspace { path: real, branch: created.branch, base: created.base, target: created.target, name: created.name, hooks })
}

/// A workspace mascc did not create, adopted: what was recorded, and the hook files installed into it.
#[derive(Debug, Clone)]
pub struct Adopted {
    pub row: WorkspaceRow,
    pub hooks: Vec<String>,
}

/// Record a linked workspace a harness created itself, as `mascc worktree new` would have: its branch, its base and its
/// integration branch. With `copy`, also install the main workspace's agent hooks into it. Nothing for the main
/// workspace, or a workspace that already has a record. Runs git, so not on the hook's hot path (SessionStart,
/// SubagentStart, post-checkout).
pub fn adopt_workspace(ctx: &RepoContext, db: &SqliteStore, policy: &Policy, root: &Path, session_id: Option<&str>, now: i64, copy: bool) -> Result<Option<Adopted>, String> {
    // The landing's own checkouts (`<state dir>/candidates/`) are not anyone's workspace: git's post-checkout hook
    // fires there too, when a landing makes one (with the hooks on, as an older mascc did).
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if canon(root).starts_with(canon(&ctx.data_dir.join("candidates"))) {
        return Err(format!("{} is a landing's candidate checkout (mascc's own), not a workspace", root.display()));
    }
    let main = main_root(&ctx.repo);
    let here = ctx.workspace_at(root);
    if main.as_deref() == Some(root) || db.get_workspace(&here.id).map_err(|e| e.to_string())?.is_some() {
        return Ok(None);
    }
    // git first, outside the store transaction (it must not hold the write lock); the record, in one.
    let Some(head) = gw::adopt_head(root) else { return Ok(None) };
    let setup = db.get_meta("target").map_err(|e| e.to_string())?;
    let target = integration_target(&ctx.repo, &TargetHints { configured: policy.target.as_deref(), setup: setup.as_deref(), branch: head.branch.as_deref(), ..Default::default() });
    let open_base: Option<String> = db
        .one(
            "SELECT base_commit FROM txn WHERE workspace_id = ? AND status = 'open' AND base_commit IS NOT NULL ORDER BY id LIMIT 1",
            [&here.id],
        )
        .map_err(|e| e.to_string())?;
    let base = open_base.unwrap_or_else(|| gw::adopted_base(root, &head.head, head.branch.as_deref(), target.as_deref()));
    let row = WorkspaceRow {
        workspace: here.clone(),
        owner: session_id.map(str::to_string),
        branch: head.branch.clone(),
        base_commit: Some(base),
        target,
        origin: "adopted".into(),
        name: root.file_name().map(|n| n.to_string_lossy().into_owned()),
        task_key: None,
        created_at: Some(now),
        removed_at: None,
    };
    // Another process (the post-checkout hook, a SessionStart) may have recorded it meanwhile: the first record stays.
    let recorded = db
        .with_tx(|db| {
            if db.get_workspace(&here.id)?.is_some() {
                return Ok(false);
            }
            db.record_workspace(&row)?;
            Ok(true)
        })
        .map_err(|e| e.to_string())?;
    if !recorded {
        return Ok(None);
    }
    let hooks = match &main {
        Some(m) if copy && m.as_path() != root => copy_hooks(m, root),
        _ => vec![],
    };
    Ok(Some(Adopted { row, hooks }))
}

/// Keep an agent's per-workspace hook files out of the commits of the repository whose git common dir is `common_dir`
/// (not those git tracks, or the repository already ignores, in the workspace `root`).
pub fn exclude_agent_files(common_dir: &Path, root: &Path, agent: &str) -> Result<(), String> {
    update_local_excludes(common_dir, &[root], &[agent], false, &[ExcludeKind::Hooks, ExcludeKind::Config]).map(|_| ()).map_err(|e| e.to_string())
}

/// Install into `to` the agent hooks the workspace `from` has in its per-workspace files (`mascc setup`'s local scope
/// writes them into each workspace that exists at the time, so a new one would otherwise go uncaptured).
pub fn copy_hooks(from: &Path, to: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for agent in AGENTS {
        let rel = crate::settings::hook_file(agent);
        let Ok(source) = read_settings(&from.join(rel)) else { continue }; // unreadable: leave it to `mascc setup`
        if !source.exists {
            continue;
        }
        let (_, commands) = installed_hooks(&source.settings);
        let Some(first) = commands.first() else { continue };
        let command = if first.is_empty() { hook_command(&crate::settings::current_exe(), agent) } else { first.clone() };
        let file = to.join(rel);
        let Some(common) = git(to, &["rev-parse", "--git-common-dir"]).ok() else { continue };
        let common_dir = mascc_stig_core::home::resolve(&to.join(common.trim()));
        let _ = update_local_excludes(&common_dir, &[to], &[agent], false, &[ExcludeKind::Hooks, ExcludeKind::Config]);
        let workspaces = has_workspace_hooks(&source.settings);
        if update_settings_file(&file, |st| merge_hooks(st, &command, agent, Some(workspaces)), false).is_err() {
            continue;
        }
        out.push(s(&file));
        // Codex's sandbox block names this workspace's own git directory: written for it, not copied.
        if agent == "codex"
            && has_codex_sandbox(from)
            && install_codex_sandbox(to, false).is_ok_and(|r| matches!(r.change, SandboxChange::Written | SandboxChange::Unchanged))
        {
            out.push(s(&to.join(CODEX_CONFIG)));
        }
    }
    out
}

/// Give the clone at `clone` the git hooks of the coordinator's checkout (mascc-stig-git
/// `githooks::copy_git_hooks`): the files written. None when the checkout has none, or core.hooksPath points the
/// clone's elsewhere (logged: another tool manages that directory).
pub fn copy_git_hooks(ctx: &RepoContext, clone: &Path) -> Vec<String> {
    let coord = &ctx.repo;
    use mascc_stig_git::githooks::{clone_hooks_dir, hooks_dir, HookChange};
    let from = hooks_dir(&coord.workspace_root, &coord.common_dir);
    let to = match clone_hooks_dir(clone, from.hooks_path.as_deref()) {
        Ok(Some(d)) => d,
        Ok(None) => return vec![],
        Err(p) => {
            mascc_stig_core::home::log_error(Some(&ctx.data_dir), &format!("the clone {} has core.hooksPath {}: mascc's git hooks are not installed there", clone.display(), p.display()));
            return vec![];
        }
    };
    match mascc_stig_git::githooks::copy_git_hooks(&from.dir, &to) {
        Ok(r) => r.into_iter().filter(|r| r.change != HookChange::Skipped).map(|r| s(&r.file)).collect(),
        Err(e) => {
            mascc_stig_core::home::log_error(Some(&ctx.data_dir), &format!("installing mascc's git hooks in the clone {}: {e}", clone.display()));
            vec![]
        }
    }
}

/// A workspace removed (or found gone), and its branch.
#[derive(Debug, Clone)]
pub struct Removal {
    pub path: String,
    /// Whether the workspace was removed now (false: it was already gone).
    pub removed: bool,
    /// The workspace's branch, deleted because it held no commits beyond its base; None when kept or none.
    pub branch_deleted: Option<String>,
    /// Why the branch was kept, if there is one.
    pub branch_kept: Option<String>,
}

fn wref(w: &WorkspaceRow) -> gw::WorkspaceRef<'_> {
    gw::WorkspaceRef { branch: w.branch.as_deref(), base_commit: w.base_commit.as_deref(), target: w.target.as_deref() }
}

/// Remove a workspace (Claude Code's WorktreeRemove hook, `mascc workspace remove`), and its branch if mascc created it
/// and it has no commits beyond its base: a branch with work still to land is never deleted.
pub fn remove_workspace(ctx: &RepoContext, db: Option<&SqliteStore>, dir: &Path, now: i64) -> Result<Removal, String> {
    let r = gw::remove_worktree(&ctx.repo, &ctx.data_dir, dir).map_err(|e| e.to_string())?;
    let real = s(&r.path);
    let here = ctx.workspace_at(&r.path);
    let w = match db {
        Some(db) => db.get_workspace(&here.id).map_err(|e| e.to_string())?,
        None => None,
    };
    let branch = w.as_ref().map(|w| gw::drop_branch(&ctx.repo.workspace_root, &wref(w))).unwrap_or_default();
    if let Some(db) = db {
        db.mark_workspace_removed(&here.id, now).map_err(|e| e.to_string())?;
    }
    Ok(Removal { path: real, removed: r.removed, branch_deleted: branch.deleted, branch_kept: branch.kept })
}

/// A session last seen this long ago that never ended (it crashed, or SessionEnd was lost) no longer holds a workspace.
const LIVE_SESSION_MS: i64 = 24 * 60 * 60 * 1000;

/// Why a workspace must stay, or None if it can go without losing anything: no live session in it, no changed or
/// untracked files (the hook files mascc put there don't count), and no commits beyond its base.
pub fn must_keep(ctx: &RepoContext, db: &SqliteStore, w: &WorkspaceRow, now: i64) -> Result<Option<String>, String> {
    let live: Option<String> = db
        .one(
            "SELECT id FROM session WHERE workspace_id = ? AND ended_at IS NULL AND last_seen_at > ? LIMIT 1",
            mascc_stig_store::rusqlite::params![w.workspace.id, now - LIVE_SESSION_MS],
        )
        .map_err(|e| e.to_string())?;
    if let Some(id) = live {
        return Ok(Some(format!("session {id} is still in it")));
    }
    Ok(gw::must_keep_git(&ctx.repo.workspace_root, &w.workspace.locator, &wref(w)))
}

/// A workspace cleaned (removed with its branch), or kept, and why.
#[derive(Debug, Clone)]
pub struct Cleanup {
    pub path: String,
    pub branch: Option<String>,
    pub removed: bool,
    pub reason: Option<String>,
}

/// Remove a workspace if nothing in it would be lost (must_keep), with its branch. The workspace may already be gone.
pub fn clean_workspace(ctx: &RepoContext, db: &SqliteStore, w: &WorkspaceRow, now: i64) -> Cleanup {
    let base = |removed: bool, reason: Option<String>| Cleanup { path: w.workspace.locator.clone(), branch: w.branch.clone(), removed, reason };
    if Path::new(&w.workspace.locator).exists() {
        match must_keep(ctx, db, w, now) {
            Ok(Some(keep)) => return base(false, Some(keep)),
            Ok(None) => {}
            Err(e) => return base(false, Some(e)),
        }
    }
    match remove_workspace(ctx, Some(db), Path::new(&w.workspace.locator), now) {
        Ok(r) => base(true, (!r.removed).then(|| "already gone".to_string())),
        Err(e) => base(false, Some(e)),
    }
}

/// At a session's end: clean the workspaces made for it that hold nothing to lose: those Claude Code's WorktreeCreate
/// hook made for its subagents (not the one the session itself ran in), and the one mascc steered it into.
pub fn clean_session_workspaces(ctx: &RepoContext, db: &SqliteStore, session_id: &str, now: i64) -> Result<Vec<Cleanup>, String> {
    let rows: Vec<WorkspaceRow> = {
        let mut st = db
            .conn()
            .prepare(
                "SELECT w.* FROM workspace w WHERE w.removed_at IS NULL AND w.origin = 'claude-code' AND w.owner = ?
                   AND EXISTS (SELECT 1 FROM session s WHERE s.parent_id = ? AND s.workspace_id = w.id)
                   AND NOT EXISTS (SELECT 1 FROM session s WHERE s.id = ? AND s.workspace_id = w.id)
                 UNION SELECT w.* FROM workspace w WHERE w.removed_at IS NULL AND w.origin = 'steered' AND w.owner = ?
                 ORDER BY created_at",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([session_id, session_id, session_id, session_id], <WorkspaceRow as mascc_stig_store::FromRow>::from_row)
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        rows
    };
    Ok(rows.iter().map(|w| clean_workspace(ctx, db, w, now)).collect())
}

/// The realpath of a directory that may not exist (src/gitinfo.ts realPathLoose).
pub fn real_loose(p: &Path) -> PathBuf {
    real_path_loose(p)
}

/// `git rev-parse <rev>` in `cwd`.
pub fn rev(cwd: &Path, r: &str) -> Option<String> {
    rev_parse(cwd, r)
}

/// `git <args>` in `cwd`, None on failure.
pub fn git_opt(cwd: &Path, args: &[&str]) -> Option<String> {
    git_maybe(cwd, args)
}

/// How often a workspace of `kind` publishes its state at most, in ms: the policy's `workspaces.publish_interval`
/// (for the kind), or the test-only `MASCC_TEST_PUBLISH_INTERVAL_MS`.
pub fn publish_interval(policy: Option<&mascc_stig_core::Policy>, kind: &str) -> i64 {
    if let Some(ms) = mascc_stig_core::env::env_var("MASCC_TEST_PUBLISH_INTERVAL_MS").and_then(|v| v.trim().parse::<i64>().ok()) {
        return ms.max(0);
    }
    policy.map(|p| p.workspaces.for_kind(kind).publish_interval_ms).unwrap_or(mascc_stig_core::policy::DEFAULT_PUBLISH_INTERVAL_MS)
}

/// Publish the state of `ws` for the coordinator (a clone's work-in-progress ref; nothing for a git worktree): by the
/// clone's background process within the interval (the hook after a write: this returns at once), or now, waiting
/// for it (`now`: a turn or a session ended, a command is about to read it). A failure is logged, never the agent's
/// problem.
pub fn publish(ctx: &RepoContext, ws: &mascc_stig_core::Workspace, policy: Option<&mascc_stig_core::Policy>, now: bool) -> mascc_stig_core::workspace::Published {
    if ws.kind == mascc_stig_core::workspace::GIT_WORKTREE {
        return mascc_stig_core::workspace::Published::NotNeeded;
    }
    let interval = if now { 0 } else { publish_interval(policy, &ws.kind) };
    let r = mascc_stig_git::kinds::publish(ws, interval);
    match &r {
        mascc_stig_core::workspace::Published::Failed(e) => {
            mascc_stig_core::home::log_error(Some(&ctx.data_dir), &format!("publishing the state of {} ({}): {e}", ws.locator, ws.id));
        }
        // This process is the coordinator too (one machine): it takes the state in now (a new one, or one another
        // process of the workspace published), as any reader would.
        mascc_stig_core::workspace::Published::Pushed { .. } | mascc_stig_core::workspace::Published::Unchanged => {
            let _ = mascc_stig_git::kinds::content(ws);
        }
        _ => {}
    }
    r
}

/// At PreToolUse in a clone: when the coordinator's target is ahead of the clone's copy (and visible under the news
/// delay), the clone should fetch it. The hook does not fetch (it never waits for the network): it asks the clone's
/// background process to, and goes on with the copy the last fetch left. With an interval of 0 (a test setting), or
/// when no background process can be started, it fetches now, as [`follow_target`].
pub fn follow_target_soon(ctx: &RepoContext, db: &SqliteStore, ws: &mascc_stig_core::Workspace, target: &str, policy: Option<&Policy>, deadline: i64) {
    if ws.kind == mascc_stig_core::workspace::GIT_WORKTREE || !ws.is_here() {
        return;
    }
    let refname = format!("refs/heads/{target}");
    let Some(coord) = mascc_stig_git::gitinfo::read_ref(&ctx.repo, &refname) else { return };
    let Some(repo) = mascc_stig_git::find_repo(&ws.locator) else { return };
    if mascc_stig_git::gitinfo::read_ref(&repo, &refname).as_deref() == Some(coord.as_str()) {
        return;
    }
    match mascc_stig_live::refresh::visible_tip(db, target, coord.clone()) {
        Ok(v) if v == coord => {}
        _ => return,
    }
    if publish_interval(policy, &ws.kind) > 0 {
        use mascc_stig_git::clone::background;
        background::request(&repo.git_dir, background::Job::Fetch, target);
        if background::ensure(&ws.locator, &repo.git_dir) {
            return;
        }
    }
    follow_target(ctx, db, ws, target, deadline);
}

/// A clone's background process (`mascc workspace publish --background`; mascc-stig-git `clone::background`): serve the
/// publish and fetch requests the hooks make, each at most once per the publish interval, one at a time, until none
/// came for a while (twice the interval, at least 2 s). Returns at once if another process serves the clone.
pub fn background(ctx: &RepoContext, ws: &mascc_stig_core::Workspace, policy: Option<&Policy>) {
    use mascc_stig_git::clone::background::{self as bg, Job};
    use std::time::{Duration, Instant};
    let Some(repo) = mascc_stig_git::find_repo(&ws.locator) else { return };
    let gd = repo.git_dir.clone();
    let interval = publish_interval(policy, &ws.kind).max(0);
    let linger = Duration::from_millis((2 * interval).clamp(2000, 60_000) as u64);
    // Its lifeline (crate::detached): the clone's git directory, the repository and its store, as they are now.
    let mut life = crate::detached::Detached::start(Some(&ctx.data_dir), "publish", &[&Path::new(&ws.locator).join(".git"), &ctx.repo.common_dir, &ctx.db_path]);
    life.exit_when_gone(crate::detached::GRACE);
    let gone = |life: &mut crate::detached::Detached| life.gone().is_some() || !Path::new(&ws.locator).join(".git").exists();
    mascc_stig_git::clone::wip::prune_cache(&ctx.repo.workspace_root);
    loop {
        let Some(lock) = bg::take_lock(&gd) else { return };
        let mut idle = Instant::now();
        // A request the hooks made since it was last seen: what keeps it going (a push that keeps failing does not).
        let mut seen = (bg::request_of(&gd, Job::Publish).0, bg::request_of(&gd, Job::Fetch).0);
        while !gone(&mut life) {
            let now = mascc_stig_core::clock::wall_ms();
            let requests = (bg::request_of(&gd, Job::Publish).0, bg::request_of(&gd, Job::Fetch).0);
            if requests != seen {
                seen = requests;
                idle = Instant::now();
            }
            let publish_due = bg::pending(&gd, Job::Publish).then(|| (mascc_stig_git::clone::wip::last_pushed(&gd) + interval).max(now));
            let fetch_due = bg::pending(&gd, Job::Fetch).then(|| (bg::fetch_started(&gd) + interval).max(now));
            let due = match (publish_due, fetch_due) {
                (Some(p), Some(f)) => Some(p.min(f)),
                (p, f) => p.or(f),
            };
            let Some(due) = due else {
                if idle.elapsed() >= linger {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            if due > now {
                std::thread::sleep(Duration::from_millis((due - now).min(100) as u64));
                continue;
            }
            if publish_due == Some(due) {
                if let mascc_stig_core::workspace::Published::Failed(e) = publish(ctx, ws, policy, true) {
                    // Logged; try again after a pause (the remote may be back), not in a tight loop; and not for ever:
                    // after FAILING_FOR with no new request, the next hook starts another process if it needs one.
                    if idle.elapsed() >= FAILING_FOR {
                        crate::context::log_error(Some(&ctx.data_dir), &format!("mascc workspace publish --background ({}): giving up after {} s of failed pushes and no new request: {e}", ws.id, FAILING_FOR.as_secs()));
                        return;
                    }
                    if !life.sleep(Duration::from_millis(interval.max(1000) as u64)) {
                        break;
                    }
                    continue;
                }
            } else {
                let (_, target) = bg::request_of(&gd, Job::Fetch);
                bg::fetch_starts(&gd, now);
                if !target.is_empty() {
                    if let Ok(db) = SqliteStore::open(&ctx.db_path, mascc_stig_store::StoreOptions::default()) {
                        follow_target(ctx, &db, ws, &target, now + 30_000);
                    }
                }
            }
            idle = Instant::now();
        }
        drop(lock);
        // A request made as the lock was let go: serve it (unless another process has started meanwhile).
        if gone(&mut life) || !(bg::pending(&gd, Job::Publish) || bg::pending(&gd, Job::Fetch)) {
            return;
        }
    }
}

/// How long a background publisher keeps trying a push that fails, with no new request from the hooks.
const FAILING_FOR: std::time::Duration = std::time::Duration::from_secs(600);

/// What to create for `mascc workspace new --kind clone`.
#[derive(Debug, Clone, Default)]
pub struct NewClone<'a> {
    pub name: Option<&'a str>,
    /// Integration branch; default: resolved as for landing.
    pub target: Option<&'a str>,
    pub task: Option<&'a str>,
    /// Exact directory; default `<main checkout>.clones/<name>` (or `workspaces.kinds.clone.root`).
    pub dir: Option<&'a str>,
    /// The clone's branch; default `<branch_prefix><name>`.
    pub branch: Option<&'a str>,
    /// What it starts from (a commit-ish); default the integration branch.
    pub from: Option<&'a str>,
    /// The shared remote (see mascc-stig-git `clone::create::shared_remote`).
    pub remote: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub origin: &'a str,
    pub now: i64,
}

/// Create a clone of the repository's shared remote, record it, and give it this checkout's agent hooks.
pub fn create_clone(ctx: &RepoContext, db: Option<&SqliteStore>, policy: &Policy, o: &NewClone<'_>) -> Result<(CreatedWorkspace, mascc_stig_core::Workspace, String), String> {
    let setup = match db {
        Some(db) => db.get_meta("target").map_err(|e| e.to_string())?,
        None => None,
    };
    // As for a git worktree: a clone made from a branch lands into that branch (`--from feature/alice`), unless
    // `--target` or the policy names another (it beats the target setup recorded, as a branch created from a named one).
    let from_branch = o
        .from
        .filter(|f| policy.target.is_none() && mascc_stig_git::git::rev_parse(&ctx.repo.workspace_root, &format!("refs/heads/{f}")).is_some())
        .map(str::to_string);
    let target = match (o.target, from_branch) {
        (Some(t), _) => t.to_string(),
        (None, Some(f)) => f,
        (None, None) => integration_target(&ctx.repo, &TargetHints { configured: policy.target.as_deref(), setup: setup.as_deref(), ..Default::default() })
            .ok_or("no integration branch found (pass --target <branch>)")?,
    };
    let rules = policy.workspaces.for_kind(mascc_stig_core::workspace::CLONE);
    let name = o.name.map(slug).or_else(|| o.task.map(slug)).filter(|n| !n.is_empty()).unwrap_or_else(|| format!("clone-{}", &mascc_stig_core::home::sha1_hex(format!("{}{}", o.now, std::process::id()).as_bytes())[..6]));
    let main = main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    let dir = match (o.dir, &rules.root) {
        (Some(d), _) => mascc_stig_core::home::resolve(Path::new(d)),
        (None, Some(r)) => mascc_stig_core::home::resolve(&main.join(r)).join(&name),
        (None, None) => PathBuf::from(format!("{}.clones", main.display())).join(&name),
    };
    let branch = o.branch.map(str::to_string).unwrap_or_else(|| format!("{}{name}", rules.branch_prefix));
    let from = o.from.unwrap_or(&target).to_string();
    let created = mascc_stig_git::clone::create::create(
        &ctx.repo,
        &ctx.data_dir,
        &mascc_stig_git::clone::create::NewClone { path: &dir, branch: &branch, from: &from, target: &target, remote: o.remote },
    )
    .map_err(|e| e.to_string())?;
    if let Some(db) = db {
        let row = WorkspaceRow {
            workspace: created.workspace.clone(),
            owner: o.session_id.map(str::to_string),
            branch: Some(created.branch.clone()),
            base_commit: Some(created.base.clone()),
            target: Some(target.clone()),
            origin: o.origin.to_string(),
            name: Some(name.clone()),
            task_key: o.task.map(str::to_string),
            created_at: Some(o.now),
            removed_at: None,
        };
        db.with_tx(|db| db.record_workspace(&row)).map_err(|e| e.to_string())?;
    }
    let hooks = copy_hooks(&ctx.repo.workspace_root, &created.path);
    copy_git_hooks(ctx, &created.path);
    let out = CreatedWorkspace { path: s(&created.path), branch: created.branch, base: created.base, target, name, hooks };
    Ok((out, created.workspace, created.remote))
}

/// Register a clone a harness made (its `origin` is the repository's shared remote): see mascc-stig-git
/// `clone::create::adopt`. Its row is recorded (origin `registered`) unless it has one.
pub fn register_clone(ctx: &RepoContext, db: &SqliteStore, policy: &Policy, path: &Path, owner: Option<&str>, now: i64) -> Result<mascc_stig_core::Workspace, String> {
    let setup = db.get_meta("target").map_err(|e| e.to_string())?;
    let branch = mascc_stig_git::find_repo(path).map(|r| mascc_stig_git::gitinfo::read_head(&r).branch).unwrap_or_default();
    let target = integration_target(&ctx.repo, &TargetHints { configured: policy.target.as_deref(), setup: setup.as_deref(), branch: branch.as_deref(), ..Default::default() })
        .ok_or("no integration branch found")?;
    let ws = mascc_stig_git::clone::create::adopt(&ctx.repo, &ctx.data_dir, path, &target).map_err(|e| e.to_string())?;
    copy_git_hooks(ctx, Path::new(&ws.locator));
    db.with_tx(|db| {
        if db.get_workspace(&ws.id)?.is_none() {
            db.record_workspace(&WorkspaceRow {
                workspace: ws.clone(),
                owner: owner.map(str::to_string),
                branch,
                base_commit: None,
                target: Some(target.clone()),
                origin: "registered".into(),
                name: Path::new(&ws.locator).file_name().map(|n| n.to_string_lossy().into_owned()),
                task_key: None,
                created_at: Some(now),
                removed_at: None,
            })?;
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    Ok(ws)
}

/// Remove a clone (its work-in-progress ref, its index entry, its directory when it is on this machine, and its
/// branch in the coordinator when that has nothing the target lacks) and mark its record removed.
pub fn remove_clone(ctx: &RepoContext, db: &SqliteStore, ws: &mascc_stig_core::Workspace, now: i64) -> Result<Removal, String> {
    let base = db.get_workspace(&ws.id).map_err(|e| e.to_string())?.and_then(|w| w.base_commit);
    let r = mascc_stig_git::clone::create::remove(&ctx.repo, &ctx.data_dir, ws, true, base.as_deref()).map_err(|e| e.to_string())?;
    db.with_tx(|db| db.mark_workspace_removed(&ws.id, now)).map_err(|e| e.to_string())?;
    Ok(Removal { path: ws.locator.clone(), removed: r.files, branch_deleted: r.branch_deleted, branch_kept: r.branch_kept })
}

/// Before a tool call in a workspace that keeps its own copy of the target (a clone): when the coordinator's target has
/// moved past it, fetch it (the kind's `fetch`), so that the agent's own `git merge main` there means the target as it
/// is. Not while the test-only news delay holds a landing back. Errors are logged.
pub fn follow_target(ctx: &RepoContext, db: &SqliteStore, ws: &mascc_stig_core::Workspace, target: &str, deadline: i64) {
    if ws.kind == mascc_stig_core::workspace::GIT_WORKTREE || !ws.is_here() {
        return;
    }
    let refname = format!("refs/heads/{target}");
    let Some(coord) = mascc_stig_git::gitinfo::read_ref(&ctx.repo, &refname) else { return };
    let mine = mascc_stig_git::find_repo(&ws.locator).and_then(|r| mascc_stig_git::gitinfo::read_ref(&r, &refname));
    if mine.as_deref() == Some(coord.as_str()) {
        return;
    }
    match mascc_stig_live::refresh::visible_tip(db, target, coord.clone()) {
        Ok(v) if v == coord => {}
        _ => return,
    }
    let Some(kind) = mascc_stig_git::kinds::of(ws) else { return };
    let Some(tip) = kind.target(&ctx.repo.workspace_root, target).tip() else { return };
    if let Err(e) = kind.fetch(ws, &tip, target, deadline) {
        mascc_stig_core::home::log_error(Some(&ctx.data_dir), &format!("fetching {target} into {}: {e}", ws.locator));
    }
}
