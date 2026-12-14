//! What git brought into a workspace during a shell call (a merge, a rebase, a pull, a checkout of another commit):
//! Claude Code's bashEditDiff lists those files with the ones the command itself changed, but they came from the
//! target (or wherever git took them from), not from the work. Recorded as the work's writes, they made other works
//! be warned about files it never touched. The work's own changes are measured from
//! the merge base with the target (the landing check, `mascc diff`); its writes must not count what came from there.

use std::collections::HashSet;
use std::path::Path;

use mascc_stig_core::types::{AccessMode, AccessRecord};
use mascc_stig_git::git::{blob_bytes, dirty_paths, git_bytes, git_maybe, rev_parse};
use serde_json::Value;

/// Is `after` a commit made on `before` by `git commit`: one parent, `before`, and HEAD's reflog says a commit made it
/// (a fast-forward by one commit has the same parents, but git brought it). Making one leaves the workspace's files as
/// they were. Without a reflog, the parents decide.
pub fn is_commit_of(root: &str, before: Option<&str>, after: Option<&str>) -> bool {
    let (Some(before), Some(after)) = (before, after) else { return false };
    let out = git_maybe(root, &["rev-list", "--parents", "-n", "1", after]).unwrap_or_default();
    let parents: Vec<&str> = out.trim().split(' ').skip(1).collect();
    if !(parents.len() == 1 && parents[0] == before) {
        return false;
    }
    let last = git_maybe(root, &["reflog", "-1", "--format=%H%x09%gs", "HEAD"]).unwrap_or_default();
    match last.trim().split_once('\t') {
        Some((oid, subject)) if oid == after => subject.starts_with("commit"),
        _ => true,
    }
}

/// The git dir's markers of an operation that stops with the workspace half-way: its files are partly git's.
const IN_PROGRESS: &[&str] = &["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply"];
/// The refs whose files such an operation brings in.
const INCOMING: &[&str] = &["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"];

fn in_progress(root: &str) -> bool {
    let Some(dir) = git_maybe(root, &["rev-parse", "--absolute-git-dir"]) else { return false };
    let dir = Path::new(dir.trim());
    IN_PROGRESS.iter().any(|m| dir.join(m).exists())
}

/// Did git change the workspace's files under the call: HEAD moved other than by a commit made in it, or (for a command
/// that runs one) a merge, rebase, cherry-pick or revert is in progress after it.
pub fn git_moved_files(root: &str, head_before: Option<&str>, head_after: Option<&str>, rewrites: bool) -> bool {
    let moved = head_before.is_some() && head_before != head_after && !is_commit_of(root, head_before, head_after);
    moved || (rewrites && in_progress(root))
}

fn from_bash_edit_diff(a: &AccessRecord) -> bool {
    a.mode == AccessMode::Write && a.detail.as_ref().and_then(|d| d.get("via")).and_then(Value::as_str) == Some("bashEditDiff")
}

/// Drop from `accesses` the bashEditDiff writes, in the workspace at `root` (id `workspace_id`), of files git brought in
/// during the call (call it when [`git_moved_files`]): a file that is now as HEAD has it (the rebase or merge put it
/// there), one git left unmerged, or one as the incoming side of a merge, cherry-pick or revert in progress has it. A
/// file the command changed itself still differs from all of those: it stays. Nothing is dropped when git can't say.
pub fn drop_git_brought(accesses: &mut Vec<AccessRecord>, root: &str, workspace_id: Option<&str>) {
    let ours = |a: &AccessRecord| {
        from_bash_edit_diff(a)
            && a.workspace_id.as_deref() == workspace_id
            && a.resource.as_ref().is_some_and(|r| r.kind == "file" && r.scope == "repo")
    };
    if !accesses.iter().any(ours) {
        return;
    }
    let Some(dirty) = dirty_paths(root) else { return };
    let dirty: HashSet<String> = dirty.into_iter().collect();
    let unmerged: HashSet<String> = git_bytes(root, &["diff", "--name-only", "--diff-filter=U", "-z"], &[])
        .map(|o| o.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect())
        .unwrap_or_default();
    let incoming: Vec<String> = INCOMING.iter().filter_map(|r| rev_parse(root, r)).collect();
    let brought = |rel: &str| {
        if unmerged.contains(rel) || !dirty.contains(rel) {
            return true;
        }
        let now = std::fs::read(Path::new(root).join(rel)).ok();
        incoming.iter().any(|r| blob_bytes(root, r, rel) == now)
    };
    accesses.retain(|a| !(ours(a) && brought(&a.resource.as_ref().unwrap().path)));
}

