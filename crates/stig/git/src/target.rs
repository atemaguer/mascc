//! The integration branch: where `mascc land` integrates, and what snapshots and concurrent
//! work are measured against.
//!
//! The integration branch is the repository's, chosen on purpose: never just the branch a checkout happens to have
//! checked out (the main checkout may sit on an old preservation or side branch for days). Resolution, first match
//! wins:
//!   1. explicit: --target;
//!   2. the target recorded for the workspace when mascc created or recorded it (`mascc worktree new`, the
//!      WorktreeCreate hook);
//!   3. the policy's "target";
//!   4. the branch the transaction's branch was created from, by name, from its reflog ("branch: Created from
//!      feature-x"; not "Created from HEAD");
//!   5. the target `mascc setup` recorded (the store's `meta` `target`: the repository's default branch at setup, or
//!      `mascc setup --target`);
//!   6. the repository's default branch: the remote's (`refs/remotes/origin/HEAD`) when this repository has that
//!      branch, else main, else master;
//!   7. only when the repository has none of these: the branch checked out in the main checkout.
//!
//! A main checkout on another branch than the target changes nothing of this (spec/policy.md "The integration
//! branch").

use std::fmt;

use serde::Serialize;
use std::path::Path;

use crate::git::{default_target, git, git_maybe, rev_parse};
use crate::gitinfo::{find_repo, read_head, read_head_dirs, RepoInfo};

/// The repository's committed policy file (src/policy.ts `REPO_POLICY_FILE`).
pub const REPO_POLICY_FILE: &str = ".mascc/policy.json";

/// The landing policy's text from the target's committed tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetPolicy {
    /// `<target>:.mascc/policy.json`: the policy's `source` and the prefix of its error messages.
    pub source: String,
    /// The file's text; None when the target has no policy file (the defaults apply).
    pub text: Option<String>,
}

/// The target's policy could not be read: landing must stop. The message is the TypeScript build's `PolicyError`'s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetPolicyError(pub String);

impl fmt::Display for TargetPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TargetPolicyError {}

/// The landing policy's text from the target's committed tree, even if another workspace has it checked out (and
/// whatever is uncommitted there). Parsing is the policy module's (mascc-stig-core: `loadPolicyFromText(text, source, …)`).
pub fn target_policy_text(cwd: impl AsRef<Path>, target: &str) -> Result<TargetPolicy, TargetPolicyError> {
    let cwd = cwd.as_ref();
    let source = format!("{target}:{REPO_POLICY_FILE}");
    let tip = rev_parse(cwd, &format!("refs/heads/{target}")).ok_or_else(|| TargetPolicyError(format!("{source}: target branch not found")))?;
    let cannot = |e: crate::git::GitError| TargetPolicyError(format!("{source}: cannot read: {}", e.message));
    // Test for absence separately: a missing policy means defaults, while a failed read must stop the landing.
    let exists = git(cwd, &["ls-tree", "-z", &tip, "--", REPO_POLICY_FILE]).map_err(cannot)?;
    let text = if exists.is_empty() { None } else { Some(git(cwd, &["show", &format!("{tip}:{REPO_POLICY_FILE}")]).map_err(cannot)?) };
    Ok(TargetPolicy { source, text })
}

/// The branch checked out in the workspace containing `dir` (None if detached, or not in a repository).
pub fn branch_at(dir: impl AsRef<Path>) -> Option<String> {
    find_repo(dir).and_then(|r| read_head(&r).branch)
}

/// The local branch `branch` was created from, if its reflog names one ("Created from HEAD" doesn't).
///
/// The reflog is read from its file (`logs/refs/heads/<branch>`, oldest entry first), as `git reflog show --format=%gs`
/// would list it: the hook asks at every PostToolUse, and a git process is most of its time. Repositories whose refs
/// git keeps elsewhere (reftable) ask git.
pub fn created_from(cwd: impl AsRef<Path>, branch: &str) -> Option<String> {
    let cwd = cwd.as_ref();
    let repo = find_repo(cwd).filter(|r| !r.common_dir.join("reftable").exists());
    let first = match &repo {
        Some(r) => first_reflog_subject(r, branch)?,
        None => {
            let out = git_maybe(cwd, &["reflog", "show", "--format=%gs", &format!("refs/heads/{branch}")])?;
            out.split('\n').rfind(|l| !l.is_empty()).unwrap_or("").to_string()
        }
    };
    let from = first.strip_prefix("branch: Created from ")?;
    if from.is_empty() {
        return None;
    }
    let from = from.strip_prefix("refs/heads/").unwrap_or(from);
    let exists = match &repo {
        Some(r) => crate::gitinfo::read_ref(r, &format!("refs/heads/{from}")).is_some(),
        None => rev_parse(cwd, &format!("refs/heads/{from}")).is_some(),
    };
    if from == "HEAD" || from == branch || !exists {
        return None;
    }
    Some(from.to_string())
}

/// The subject of a branch's oldest reflog entry that has one ("" when none has; None without a reflog). An entry is
/// `<old> <new> <who> <time> <tz>\t<message>`.
fn first_reflog_subject(repo: &RepoInfo, branch: &str) -> Option<String> {
    let text = std::fs::read_to_string(repo.common_dir.join("logs/refs/heads").join(branch)).ok()?;
    let subject = text.split('\n').filter_map(|l| l.split_once('\t').map(|(_, m)| m.trim_end_matches('\r'))).find(|m| !m.is_empty());
    Some(subject.unwrap_or("").to_string())
}

/// The branch checked out in the repository's main workspace (None if it's detached, or the repository is bare).
pub fn main_workspace_branch(repo: &RepoInfo) -> Option<String> {
    if repo.common_dir.file_name().is_none_or(|n| n != ".git") {
        return None;
    }
    read_head_dirs(&repo.common_dir, &repo.common_dir).branch
}

/// What [`integration_target`] knows beyond the repository.
#[derive(Debug, Clone, Copy, Default)]
pub struct TargetHints<'a> {
    pub explicit: Option<&'a str>,
    pub recorded: Option<&'a str>,
    /// The policy's `target`.
    pub configured: Option<&'a str>,
    /// The target `mascc setup` recorded (the store's `meta` `target`).
    pub setup: Option<&'a str>,
    pub branch: Option<&'a str>,
}

/// The integration branch for a transaction on `hints.branch` (or, without one, for the repository).
pub fn integration_target(repo: &RepoInfo, hints: &TargetHints<'_>) -> Option<String> {
    let cwd = &repo.workspace_root;
    fn nonempty(s: Option<&str>) -> Option<&str> {
        s.filter(|s| !s.is_empty())
    }
    if let Some(first) = nonempty(hints.explicit).or(nonempty(hints.recorded)).or(nonempty(hints.configured)) {
        return Some(first.to_string());
    }
    if let Some(b) = nonempty(hints.branch) {
        if let Some(from) = created_from(cwd, b) {
            return Some(from);
        }
    }
    if let Some(setup) = nonempty(hints.setup) {
        return Some(setup.to_string());
    }
    if let Some(d) = default_target(cwd, None) {
        return Some(d);
    }
    // A repository with no default branch to find (no origin/HEAD, main or master): the main checkout's branch is the
    // only guess left.
    main_workspace_branch(repo).filter(|m| Some(m.as_str()) != hints.branch)
}

/// A commit with its subject line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitSubject {
    pub sha: String,
    pub subject: String,
}

/// History a workspace started from that isn't on the integration branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ForeignBase {
    pub base: String,
    /// Commits the workspace started with that the integration branch lacks, and that other branches have: newest first.
    pub commits: Vec<CommitSubject>,
    /// A ref that has them (e.g. origin/main): where the workspace was most likely created from.
    pub from: Option<String>,
}

/// Whether the workspace started from history that isn't on the integration branch: e.g. Claude Code's workspaces start
/// from the remote's default branch while you develop on a feature branch, so landing would merge that branch in too.
///
/// Counted: commits reachable from the base, not from the target (patch-equivalent ones excluded, so a rebase landing
/// doesn't count), that some other branch or remote branch also has (a workspace's own commits made before mascc first
/// saw it are not foreign history).
pub fn foreign_base(cwd: impl AsRef<Path>, base: Option<&str>, target: &str, own_branch: Option<&str>) -> Option<ForeignBase> {
    let cwd = cwd.as_ref();
    let base = base.filter(|b| !b.is_empty())?;
    let target_ref = format!("refs/heads/{target}");
    rev_parse(cwd, &target_ref)?;
    let ahead = git_maybe(cwd, &["rev-list", "--cherry-pick", "--right-only", &format!("{target_ref}...{base}")]).filter(|a| !a.is_empty())?;
    let mut args = vec!["rev-list".to_string()];
    if let Some(b) = own_branch.filter(|b| !b.is_empty()) {
        // Unprefixed: git matches --exclude against `--branches` refs without `refs/heads/` (a prefixed pattern
        // excludes nothing, and the branch's own commits would count as foreign).
        args.push(format!("--exclude={b}"));
    }
    args.extend(["--branches".into(), "--remotes".into(), "--not".into(), target_ref.clone()]);
    let elsewhere: std::collections::HashSet<String> =
        git_maybe(cwd, &args).unwrap_or_default().split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect();
    let shas: Vec<&str> = ahead.split('\n').filter(|s| !s.is_empty() && elsewhere.contains(*s)).collect();
    let first = *shas.first()?;
    let commits = shas
        .iter()
        .take(50)
        .map(|sha| CommitSubject { sha: sha.to_string(), subject: git_maybe(cwd, &["log", "-1", "--format=%s", sha]).unwrap_or_default() })
        .collect();
    let refs_out = git_maybe(cwd, &["for-each-ref", "--contains", first, "--format=%(refname:short)", "refs/heads", "refs/remotes"]).unwrap_or_default();
    let refs: Vec<&str> = refs_out.split('\n').filter(|r| !r.is_empty() && Some(*r) != own_branch && !r.ends_with("/HEAD")).collect();
    let from = refs.iter().find(|r| r.contains('/')).or(refs.first()).map(|r| r.to_string());
    Some(ForeignBase { base: base.to_string(), commits, from })
}

