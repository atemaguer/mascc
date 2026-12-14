//! Transaction lifecycle under the working definition: a txn is one
//! branch's work in one workspace, from its snapshot to its integration. The hook only opens transactions; commit,
//! abort and snapshot refresh are inferred here from git state whenever an analysis command runs.

use crate::workspaces;
use crate::{Db, RepoContext, Result};
use mascc_stig_core::TxnRow;
use mascc_stig_git::git::{commits_between, git_maybe, is_ancestor, merge_base, rev_parse};
use mascc_stig_git::gitinfo::read_ref;
use mascc_stig_store::Store;
use regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;

/// A transaction's snapshot with respect to a target (src/analysis/lifecycle.ts Snapshot).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    /// Snapshot base the txn started from: merge-base(target, base_commit).
    pub original_base: Option<String>,
    /// Current snapshot base after any refreshes (git.ts workspaceBase).
    pub base: Option<String>,
    /// Branch tip (or the workspace's HEAD if the branch ref is gone).
    pub tip: Option<String>,
    pub target_tip: Option<String>,
    /// Commits on the target since the current snapshot base, oldest first.
    pub concurrent_commits: Vec<String>,
}

impl Snapshot {
    /// The JSON shape (`{ base, originalBase, tip, targetTip, concurrentCommits }`, as check --json prints it).
    pub fn to_json(&self) -> Value {
        json!({
            "originalBase": self.original_base,
            "base": self.base,
            "tip": self.tip,
            "targetTip": self.target_tip,
            "concurrentCommits": self.concurrent_commits,
        })
    }
}

pub fn snapshot_of(ctx: &RepoContext, txn: &TxnRow, target: &str) -> Snapshot {
    let cwd = &ctx.repo.workspace_root;
    // The target's tip as the landing reads it (prepare's base is this), or any other revision named so.
    let target_tip = workspaces::target(ctx, Some(&txn.workspace), target).tip().or_else(|| rev_parse(cwd, target));
    let tip = txn
        .branch
        .as_ref()
        .and_then(|b| rev_parse(cwd, &format!("refs/heads/{b}")))
        .or_else(|| workspaces::head(&txn.workspace));
    let original_base = match (&target_tip, &txn.base_commit) {
        (Some(t), Some(b)) => merge_base(cwd, t, b),
        _ => None,
    };
    let base = match (&target_tip, &tip) {
        (Some(t), Some(tp)) => match workspaces::content(&txn.workspace) {
            Some(c) => c.base(t, Some(tp)),
            None => merge_base(cwd, t, tp),
        },
        _ => original_base.clone(),
    };
    let concurrent_commits = match (&base, &target_tip) {
        (Some(b), Some(t)) => commits_between(cwd, b, t),
        _ => vec![],
    };
    Snapshot { original_base, base, tip, target_tip, concurrent_commits }
}

/// One inferred status change (src/analysis/lifecycle.ts LifecycleChange).
#[derive(Debug, Clone, PartialEq)]
pub struct LifecycleChange {
    pub txn_id: i64,
    /// 'committed' | 'aborted' | 'refreshed'
    pub change: &'static str,
    pub detail: Value,
}

impl LifecycleChange {
    pub fn to_json(&self) -> Value {
        json!({ "txnId": self.txn_id, "change": self.change, "detail": self.detail })
    }
}

/// Last snapshot base recorded for a txn (begin's base, moved by refresh events).
fn last_recorded_base(db: &Db, txn: &TxnRow, original: Option<&str>) -> Result<Option<String>> {
    let d: Option<Option<String>> =
        db.one("SELECT detail_json FROM txn_event WHERE txn_id = ? AND kind = 'refresh' ORDER BY id DESC LIMIT 1", [txn.id])?;
    let Some(Some(d)) = d else { return Ok(original.map(str::to_string)) };
    let to = serde_json::from_str::<Value>(&d).ok().and_then(|v| v.get("to").and_then(Value::as_str).map(str::to_string));
    Ok(to.or_else(|| original.map(str::to_string)))
}

/// Bring open transactions' status in line with git:
/// - abort: workspace gone, or branch deleted without having been integrated
/// - commit: the branch has commits of its own, all of them are on the target, and the workspace is clean
/// - refresh: the snapshot base moved forward (rebase onto / merge of a newer target)
pub fn sync_lifecycle(db: &Db, ctx: &RepoContext, target: &str, now: i64) -> Result<Vec<LifecycleChange>> {
    let mut changes = Vec::new();
    let cwd = &ctx.repo.workspace_root;
    let host = mascc_stig_store::log::store_host(db)?;
    for txn in db.list_txns(Some("open"), None)? {
        // Another host's work: its host judges it, and its log says what became of it (spec/distributed.md).
        if txn.policy != "branch" || txn.current().is_some_and(|h| h != host) {
            continue;
        }
        // A git worktree whose link to the repository is broken while its folder is still there
        // was neither removed nor abandoned: its work stays open, and syncing or landing it says what is wrong.
        let broken_link = || Path::new(&txn.workspace.locator).is_dir() && workspaces::broken(ctx, &txn.workspace, None).is_some();
        let gone = !workspaces::exists(&txn.workspace);
        if gone && broken_link() {
            continue;
        }
        if gone {
            // A removed workspace whose branch's own commits are all on the target was integrated, not abandoned.
            let tip = txn.branch.as_ref().and_then(|b| rev_parse(cwd, &format!("refs/heads/{b}")));
            let target_tip = rev_parse(cwd, &format!("refs/heads/{target}"));
            // A git that failed is not a missing ref: judge the work once git answers.
            if (txn.branch.is_some() && tip.is_none() && !ref_missing(ctx, txn.branch.as_deref().unwrap()))
                || (target_tip.is_none() && !ref_missing(ctx, target))
            {
                continue;
            }
            let own = match &tip {
                Some(t) => own_commits_of(cwd, &txn, txn.branch.as_deref().unwrap(), t),
                None => vec![],
            };
            if let (Some(tip), Some(tt)) = (&tip, &target_tip) {
                if !own.is_empty() && is_ancestor(cwd, tip, tt) && txn.branch.as_deref() != Some(target) {
                    let detail = json!({ "target": target, "tip": tip, "target_tip": tt, "commits": own.len(), "workspace": "removed" });
                    db.set_txn_status(txn.id, "committed", now, Some(&detail))?;
                    changes.push(LifecycleChange { txn_id: txn.id, change: "committed", detail });
                    continue;
                }
            }
            let detail = json!({ "reason": "workspace removed" });
            db.set_txn_status(txn.id, "aborted", now, Some(&detail))?;
            changes.push(LifecycleChange { txn_id: txn.id, change: "aborted", detail });
            continue;
        }
        let Some(branch) = txn.branch.clone() else { continue }; // detached HEAD: no integration to track
        let snap = snapshot_of(ctx, &txn, target);
        let Some(branch_tip) = rev_parse(cwd, &format!("refs/heads/{branch}")) else {
            // Only a ref that is really missing is a deleted branch.
            if !ref_missing(ctx, &branch) || broken_link() {
                continue;
            }
            db.set_txn_status(txn.id, "aborted", now, Some(&json!({ "reason": "branch deleted" })))?;
            changes.push(LifecycleChange { txn_id: txn.id, change: "aborted", detail: json!({ "reason": "branch deleted", "branch": branch }) });
            continue;
        };
        let (Some(snap_target_tip), Some(snap_base)) = (&snap.target_tip, &snap.base) else { continue };

        let own = own_commits_of(cwd, &txn, &branch, &branch_tip);
        let integrated = !own.is_empty() && is_ancestor(cwd, &branch_tip, snap_target_tip);
        let clean = workspaces::status(&txn.workspace).as_deref().unwrap_or("dirty").is_empty();
        if integrated && clean && branch != target {
            let detail = json!({ "target": target, "tip": branch_tip, "target_tip": snap_target_tip, "commits": own.len() });
            db.set_txn_status(txn.id, "committed", now, Some(&detail))?;
            changes.push(LifecycleChange { txn_id: txn.id, change: "committed", detail });
            continue;
        }

        let recorded = last_recorded_base(db, &txn, snap.original_base.as_deref())?;
        if let Some(recorded) = recorded {
            if snap_base != &recorded && is_ancestor(cwd, &recorded, snap_base) {
                let detail = json!({ "from": recorded, "to": snap_base, "target": target });
                db.insert_txn_event(txn.id, "refresh", now, Some(&detail))?;
                changes.push(LifecycleChange { txn_id: txn.id, change: "refreshed", detail });
            }
        }
    }
    Ok(changes)
}

/// Whether refs/heads/<branch> is really missing, after rev_parse returned None: not in the ref files, and git
/// itself answers.
fn ref_missing(ctx: &RepoContext, branch: &str) -> bool {
    let r = format!("refs/heads/{branch}");
    if read_ref(&ctx.repo, &r).is_some() {
        return false;
    }
    git_maybe(&ctx.repo.workspace_root, &["rev-parse", "--git-dir"]).is_some() && rev_parse(&ctx.repo.workspace_root, &r).is_none()
}

fn own_commit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(commit( \((amend|merge|initial)\))?|rebase( -i)? \((pick|reword|edit|squash|fixup)\)|cherry-pick):").unwrap())
}

/// [`own_commits`] of a transaction's branch: from the reflog its workspace's kind gives (a clone's, made in the
/// clone), else the coordinator's.
fn own_commits_of(cwd: &Path, txn: &TxnRow, branch: &str, tip: &str) -> Vec<String> {
    let reflog = workspaces::content(&txn.workspace).and_then(|c| c.branch_reflog());
    own_commits_in(cwd, branch, txn.began_at, tip, reflog, txn.base_commit.as_deref())
}

/// Commits created on `branch` since `since_ms` that are still in its history (from the branch reflog).
pub fn own_commits(cwd: impl AsRef<Path>, branch: &str, since_ms: Option<i64>, tip: &str) -> Vec<String> {
    own_commits_in(cwd.as_ref(), branch, since_ms, tip, None, None)
}

/// [`own_commits`], from the given reflog text (None: the branch's reflog in `cwd`). `base`: where the work started; a
/// commit made on the branch after it is the work's own even when it is older than the work's record (work no hook saw
/// is recorded only when it is prepared or landed, after its commits: under load, more than a second after).
fn own_commits_in(cwd: &Path, branch: &str, since_ms: Option<i64>, tip: &str, reflog: Option<String>, base: Option<&str>) -> Vec<String> {
    let Some(out) = reflog.or_else(|| git_maybe(cwd, &["reflog", "show", "--date=unix", "--format=%H%x09%gd%x09%gs", &format!("refs/heads/{branch}")])) else {
        return vec![];
    };
    static SEL: OnceLock<Regex> = OnceLock::new();
    let sel = SEL.get_or_init(|| Regex::new(r"@\{(\d+)\}").unwrap());
    static FINISH: OnceLock<Regex> = OnceLock::new();
    let finish_re = FINISH.get_or_init(|| Regex::new(r"^rebase( -i)? \(finish\): \S+ onto ([0-9a-f]{7,40})").unwrap());
    // Math.floor(ms / 1000) - 1
    let since = (since_ms.unwrap_or(0) as f64 / 1000.0).floor() as i64 - 1;
    let mut own: Vec<String> = Vec::new();
    for line in out.split('\n') {
        let mut parts = line.split('\t');
        let oid = parts.next().unwrap_or("");
        let selector = parts.next().unwrap_or("");
        let subject = parts.next().unwrap_or("");
        let Some(ts) = sel.captures(selector).and_then(|c| c[1].parse::<i64>().ok()) else { continue };
        if oid.is_empty() || subject.is_empty() {
            continue;
        }
        if ts < since && base.is_none_or(|b| oid == b || is_ancestor(cwd, oid, b)) {
            continue;
        }
        if let Some(f) = finish_re.captures(subject) {
            if is_ancestor(cwd, oid, tip) {
                for c in commits_between(cwd, &f[2], oid) {
                    if !own.contains(&c) {
                        own.push(c);
                    }
                }
            }
            continue;
        }
        if !own_commit_re().is_match(subject) {
            continue;
        }
        if is_ancestor(cwd, oid, tip) && !own.iter().any(|o| o == oid) {
            own.push(oid.to_string());
        }
    }
    own
}

/// Snapshot refreshes recorded for a txn that mascc made itself (automation.sync auto, src/refresh.ts).
pub fn mascc_refresh_count(db: &Db, txn_id: i64) -> Result<i64> {
    Ok(db
        .one(
            "SELECT COUNT(*) AS n FROM txn_event WHERE txn_id = ? AND kind = 'refresh' AND json_extract(detail_json, '$.origin') = 'mascc'",
            [txn_id],
        )?
        .unwrap_or(0))
}

/// Number of snapshot refreshes (retries) recorded for a txn.
pub fn refresh_count(db: &Db, txn_id: i64) -> Result<i64> {
    Ok(db.one("SELECT COUNT(*) AS n FROM txn_event WHERE txn_id = ? AND kind = 'refresh'", [txn_id])?.unwrap_or(0))
}
