//! Sync for the `git-worktree` kind: merge the target into the worktree in place,
//! keeping uncommitted changes, without touching anything until the merge is known to be clean.

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use mascc_stig_core::workspace::{Hold, SkipReason, SyncOutcome};

use crate::git::{run as git_run, RunError, RunOpts};
use crate::gitinfo::{find_repo, read_head};

/// The wall clock (Date.now()), which deadlines are in.
fn wall() -> i64 {
    mascc_stig_core::clock::wall_ms()
}

struct Run {
    code: i32,
    out: String,
    err: String,
}

enum Fail {
    Budget,
    Step(String),
}

fn run_env(cwd: &str, args: &[&str], env: &[(&str, &OsStr)], timeout_ms: Option<i64>) -> Result<Run, Fail> {
    let o = RunOpts { env: env.to_vec(), timeout: timeout_ms.map(|t| Duration::from_millis(t.max(1) as u64)), input: None };
    match git_run(cwd, args, &o) {
        Ok(r) => Ok(Run { code: r.code, out: r.out, err: r.err }),
        Err(RunError::Timeout) => Err(Fail::Budget),
        Err(RunError::Spawn(e)) => Ok(Run { code: -1, out: String::new(), err: e }),
    }
}

fn run(cwd: &str, args: &[&str]) -> Run {
    run_env(cwd, args, &[], None).unwrap_or(Run { code: -1, out: String::new(), err: "time budget".into() })
}

fn must(r: Run, what: &str) -> Result<String, Fail> {
    if r.code != 0 {
        return Err(Fail::Step(format!("{what}: {}", if r.err.is_empty() { format!("exit {}", r.code) } else { r.err })));
    }
    Ok(r.out)
}

/// A git operation in progress in this worktree (its own git dir), or a lock git holds: by name; None if none.
pub fn in_progress_op(git_dir: &Path) -> Option<&'static str> {
    let has = |f: &str| git_dir.join(f).exists();
    if has("MERGE_HEAD") {
        return Some("a merge");
    }
    if has("rebase-merge") || has("rebase-apply") {
        return Some("a rebase");
    }
    if has("CHERRY_PICK_HEAD") {
        return Some("a cherry-pick");
    }
    if has("REVERT_HEAD") {
        return Some("a revert");
    }
    if has("BISECT_LOG") {
        return Some("a bisect");
    }
    if has("sequencer") {
        return Some("a cherry-pick or revert");
    }
    if has("index.lock") {
        return Some("another git command (index.lock)");
    }
    if has("HEAD.lock") {
        return Some("another git command (HEAD.lock)");
    }
    None
}

/// The step after which a test makes the merge fail (to check that the worktree is restored).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailPoint {
    /// After the files are updated.
    Files,
    Ref,
    Index,
}

impl FailPoint {
    pub fn parse(s: &str) -> Option<FailPoint> {
        match s {
            "files" => Some(FailPoint::Files),
            "ref" => Some(FailPoint::Ref),
            "index" => Some(FailPoint::Index),
            _ => None,
        }
    }

    /// The test-only fault switch (spec/hooks.md §7): `MASCC_TEST_FAIL_AT=files|ref|index` makes every sync of this
    /// process fail right after that step, as a git failure would. Any other value is ignored.
    pub fn from_env() -> Option<FailPoint> {
        mascc_stig_core::env::env_var("MASCC_TEST_FAIL_AT").and_then(|v| FailPoint::parse(&v))
    }
}

fn no(reason: SkipReason, files: Vec<String>, detail: impl Into<String>) -> SyncOutcome {
    SyncOutcome::Skipped { reason, files, detail: detail.into() }
}

/// Copy the index keeping its own time: git trusts a cached entry only if the file is older than the index ("racily
/// clean" otherwise). A copy made now would make a same-size edit from the same second look unchanged, and the sync
/// would overwrite it.
fn copy_keeping_time(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::copy(from, to)?;
    let m = std::fs::metadata(from)?;
    let times = std::fs::FileTimes::new().set_accessed(m.accessed()?).set_modified(m.modified()?);
    std::fs::OpenOptions::new().write(true).open(to)?.set_times(times)
}

/// Where a test pauses (`MASCC_TEST_SYNC_PAUSE_AT`): a sync before its writes (the default), or in them; the hook after
/// its sync, before its delivery; `mascc check` once its reports are made, before it queues their warnings.
#[derive(PartialEq, Clone, Copy)]
pub enum PauseAt {
    Checks,
    Writes,
    Delivery,
    Notify,
}

impl PauseAt {
    fn from_env() -> PauseAt {
        match mascc_stig_core::env::env_var("MASCC_TEST_SYNC_PAUSE_AT").as_deref().map(str::trim) {
            Some("writes") => PauseAt::Writes,
            Some("delivery") => PauseAt::Delivery,
            Some("notify") => PauseAt::Notify,
            _ => PauseAt::Checks,
        }
    }
}

/// Test only (`MASCC_TEST_SYNC_PAUSE_MS`, spec/hooks.md §7): at the point `MASCC_TEST_SYNC_PAUSE_AT` names (`at`), put
/// the file `mascc-test-sync-paused` in `git_dir` and wait until it is gone (the test removes it) or that many ms have
/// passed, never past the step's deadline (`left` ms from now): a test does something in between.
pub fn pause(git_dir: &Path, at: PauseAt, left: i64) {
    let Some(ms) = mascc_stig_core::env::env_var("MASCC_TEST_SYNC_PAUSE_MS").and_then(|v| v.trim().parse::<i64>().ok()) else { return };
    if PauseAt::from_env() != at {
        return;
    }
    let until = wall() + ms.min(left - 1);
    let marker = git_dir.join("mascc-test-sync-paused");
    if until <= wall() || std::fs::write(&marker, "").is_err() {
        return;
    }
    while wall() < until && marker.exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = std::fs::remove_file(&marker);
}

/// Merge `tip` into the worktree, keeping uncommitted changes, without touching anything until the merge is known to be
/// clean. `deadline` (wall-clock ms): the checks give up after it; the writes, once started, are not interrupted.
/// `hold`: asked right before the writes; `Some(why)` writes nothing (skipped, `InProgressOp`, `why`).
/// `fail_at`: tests only (else MASCC_TEST_FAIL_AT).
pub fn bring_in(worktree_root: &str, tip: &str, target: &str, deadline: i64, hold: Hold, fail_at: Option<FailPoint>) -> SyncOutcome {
    let fail_at = fail_at.or_else(FailPoint::from_env);
    let Some(repo) = find_repo(worktree_root) else { return no(SkipReason::Failed, vec![], "not a git checkout") };
    if let Some(op) = in_progress_op(&repo.git_dir) {
        return no(SkipReason::InProgressOp, vec![], format!("{op} is in progress"));
    }
    let head = read_head(&repo);
    let Some(h) = head.commit.clone() else { return no(SkipReason::Failed, vec![], "no commit checked out") };
    let lock = repo.git_dir.join("mascc-refresh.lock");
    let fd = match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
        Ok(f) => f,
        Err(_) => {
            // Another hook of this worktree is syncing it (a stale lock from a crash is removed after a minute).
            if let Ok(m) = std::fs::metadata(&lock).and_then(|m| m.modified()) {
                if m.elapsed().map(|e| e.as_millis() > 60_000).unwrap_or(false) {
                    let _ = std::fs::remove_file(&lock);
                }
            }
            return no(SkipReason::InProgressOp, vec![], "another refresh of this workspace is running");
        }
    };
    let tmp = match tempfile::Builder::new().prefix("mascc-refresh-").tempdir() {
        Ok(t) => t,
        Err(e) => {
            drop(fd);
            let _ = std::fs::remove_file(&lock);
            return no(SkipReason::Failed, vec![], e.to_string());
        }
    };
    let r = bring_in_locked(worktree_root, &repo.git_dir, &h, head.branch.as_deref(), tip, target, deadline, hold, fail_at, tmp.path());
    drop(tmp);
    drop(fd);
    let _ = std::fs::remove_file(&lock);
    match r {
        Ok(b) => b,
        Err(Fail::Budget) => no(SkipReason::Budget, vec![], "it would not finish within the time budget"),
        Err(Fail::Step(m)) => no(SkipReason::Failed, vec![], m),
    }
}

#[allow(clippy::too_many_arguments)]
fn bring_in_locked(cwd: &str, git_dir: &Path, h: &str, branch: Option<&str>, tip: &str, target: &str, deadline: i64, hold: Hold, fail_at: Option<FailPoint>, tmp: &Path) -> Result<SyncOutcome, Fail> {
    let left = || deadline - wall();
    let q = |args: &[&str]| -> Result<Run, Fail> {
        if left() <= 0 {
            return Err(Fail::Budget);
        }
        run_env(cwd, args, &[], Some(left()))
    };
    if q(&["merge-base", "--is-ancestor", tip, h])?.code == 0 {
        return Ok(no(SkipReason::NoChange, vec![], format!("the workspace already has {target}")));
    }
    let fast_forward = q(&["merge-base", "--is-ancestor", h, tip])?.code == 0;
    let head_tree = must(q(&["rev-parse", &format!("{h}^{{tree}}")])?, "rev-parse")?;
    // 1. The committed side.
    let merged_tree = if fast_forward {
        must(q(&["rev-parse", &format!("{tip}^{{tree}}")])?, "rev-parse")?
    } else {
        let m = q(&["merge-tree", "--write-tree", "--name-only", "--no-messages", h, tip])?;
        if m.code == 1 {
            let files = m.out.split('\n').skip(1).filter(|s| !s.is_empty()).map(str::to_string).collect();
            return Ok(no(SkipReason::NotClean, files, format!("your commits and {target} change the same lines")));
        }
        must(m, "merge-tree")?.split('\n').next().unwrap_or("").to_string()
    };
    // 2. The uncommitted side: the worktree as a tree, from a copy of the index (its stat cache spares rehashing).
    let real_index = git_dir.join("index");
    let backup = tmp.join("index.orig");
    let work = tmp.join("index.work");
    let had_index = real_index.exists();
    if had_index {
        std::fs::copy(&real_index, &backup).map_err(|e| Fail::Step(e.to_string()))?;
        copy_keeping_time(&real_index, &work).map_err(|e| Fail::Step(e.to_string()))?;
    }
    let work_env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", work.as_os_str())];
    let wq = |args: &[&str]| -> Result<Run, Fail> {
        if left() <= 0 {
            return Err(Fail::Budget);
        }
        run_env(cwd, args, &work_env, Some(left()))
    };
    must(wq(&["add", "-A", "--", "."])?, "add")?;
    let worktree_tree = must(wq(&["write-tree"])?, "write-tree")?;
    // Not under a timeout: write-tree may rewrite the real index (its cache of trees), and a killed git would leave index.lock.
    if left() <= 0 {
        return Err(Fail::Budget);
    }
    // A three-way merge of trees: `merge-tree --merge-base=<base>` (git 2.40); with older git, the same merge of two
    // commits on no ref whose one merge base is a commit of `base` (crate::version).
    let three_way = |base: &str, ours: &str, theirs: &str, name_only: bool| -> Result<Run, Fail> {
        let mut args = vec!["merge-tree", "--write-tree"];
        if name_only {
            args.push("--name-only");
        }
        args.push("--no-messages");
        if crate::version::merge_base_option() {
            let mb = format!("--merge-base={base}");
            args.extend([mb.as_str(), ours, theirs]);
            return q(&args);
        }
        let id: [(&str, &OsStr); 4] = [
            ("GIT_AUTHOR_NAME", OsStr::new("mascc")),
            ("GIT_AUTHOR_EMAIL", OsStr::new("mascc@localhost")),
            ("GIT_COMMITTER_NAME", OsStr::new("mascc")),
            ("GIT_COMMITTER_EMAIL", OsStr::new("mascc@localhost")),
        ];
        let commit = |tree: &str, parent: Option<&str>| -> Result<String, Fail> {
            if left() <= 0 {
                return Err(Fail::Budget);
            }
            let mut a = vec!["commit-tree", tree, "-m", "mascc sync: a merge side"];
            if let Some(p) = parent {
                a.extend(["-p", p]);
            }
            must(run_env(cwd, &a, &id, Some(left().max(1)))?, "commit-tree (merge side)")
        };
        let b = commit(base, None)?;
        let (o, t) = (commit(ours, Some(&b))?, commit(theirs, Some(&b))?);
        args.extend([o.as_str(), t.as_str()]);
        q(&args)
    };
    // The index as a tree, from its copy too: `write-tree` on the real index takes its lock (to write its cache of
    // trees back) even when nothing changes, and the agent may be running git here (a tool call beside this one's).
    let backup_env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", backup.as_os_str())];
    let index_tree = if had_index { must(run_env(cwd, &["write-tree"], &backup_env, None)?, "write-tree (index)")? } else { head_tree.clone() };
    let mut result = merged_tree.clone();
    if worktree_tree != head_tree {
        let m = three_way(&head_tree, &merged_tree, &worktree_tree, true)?;
        if m.code == 1 {
            let files = m.out.split('\n').skip(1).filter(|s| !s.is_empty()).map(str::to_string).collect();
            return Ok(no(SkipReason::NotClean, files, format!("your uncommitted changes and {target} change the same lines")));
        }
        result = must(m, "merge-tree (uncommitted)")?.split('\n').next().unwrap_or("").to_string();
    }
    // Staged changes (rare for agents) are kept staged when they merge cleanly too.
    let mut new_index = merged_tree.clone();
    if index_tree != head_tree {
        let m = three_way(&head_tree, &merged_tree, &index_tree, false)?;
        if m.code != 0 {
            return Ok(no(SkipReason::NotClean, vec![], format!("your staged changes and {target} change the same lines")));
        }
        new_index = m.out.split('\n').next().unwrap_or("").to_string();
    }
    let files: Vec<String> = must(q(&["diff", "--no-renames", "--name-only", &worktree_tree, &result])?, "diff")?.split('\n').filter(|s| !s.is_empty()).map(str::to_string).collect();
    // The new HEAD: the target itself, or a merge commit (as `git merge` makes it; never one of the agent's own commits).
    let mut c = tip.to_string();
    if !fast_forward {
        let msg = format!("Merge branch '{target}'{} (mascc sync)", branch.map(|b| format!(" into {b}")).unwrap_or_default());
        // The user's identity, not one git would guess from the host; else mascc's (spec/cli.md "Requirements").
        let mut r = q(&["-c", "user.useConfigOnly=true", "commit-tree", &merged_tree, "-p", h, "-p", tip, "-m", &msg])?;
        if r.code != 0 && regex_identity(&r.err) {
            let env: [(&str, &OsStr); 4] = [
                ("GIT_AUTHOR_NAME", OsStr::new("mascc")),
                ("GIT_AUTHOR_EMAIL", OsStr::new("mascc@localhost")),
                ("GIT_COMMITTER_NAME", OsStr::new("mascc")),
                ("GIT_COMMITTER_EMAIL", OsStr::new("mascc@localhost")),
            ];
            r = run_env(cwd, &["commit-tree", &merged_tree, "-p", h, "-p", tip, "-m", &msg], &env, Some(left().max(1)))?;
        }
        c = must(r, "commit-tree")?;
    }
    pause(git_dir, PauseAt::Checks, left());
    if left() <= 0 {
        return Err(Fail::Budget);
    }
    // The write phase is marked before the last look at what holds it back: a tool call that may write records itself
    // before it looks for the mark, so it is either seen here or waits for the writes to end (inflight.rs).
    let _writing = super::inflight::begin_writes(git_dir);
    if in_progress_op(git_dir).is_some() {
        return Ok(no(SkipReason::InProgressOp, vec![], "another git command started"));
    }
    // The checks above take a while: whatever started meanwhile (a tool call beside the one whose hook syncs, which
    // may run git here; a background shell) holds the writes back.
    if let Some(why) = hold() {
        return Ok(no(SkipReason::InProgressOp, vec![], why));
    }
    pause(git_dir, PauseAt::Writes, left());

    // 3. The writes. From here on, any failure restores what was done.
    let mut moved_files = false;
    let mut moved_ref = false;
    let steps = (|| -> Result<(), String> {
        let step = |r: Result<Run, Fail>, what: &str| -> Result<(), String> {
            match r {
                Ok(r) if r.code == 0 => Ok(()),
                Ok(r) => Err(format!("{what}: {}", if r.err.is_empty() { format!("exit {}", r.code) } else { r.err })),
                Err(_) => Err(format!("{what}: time budget")),
            }
        };
        if !files.is_empty() {
            // The scratch index is the worktree's tree; moving it to the result updates exactly the files that differ,
            // and refuses if one of them changed since step 2.
            step(run_env(cwd, &["read-tree", "-m", "-u", &worktree_tree, &result], &work_env, None), "read-tree -u")?;
            moved_files = true;
        }
        if fail_at == Some(FailPoint::Files) {
            return Err("test failure after the files update".into());
        }
        step(run_env(cwd, &["update-ref", "-m", &format!("merge {target}: mascc sync"), "HEAD", &c, h], &[], None), "update-ref")?;
        moved_ref = true;
        if fail_at == Some(FailPoint::Ref) {
            return Err("test failure after the ref update".into());
        }
        // The index: two-way from what it was to the new one (keeps the stat cache), then refreshed.
        step(run_env(cwd, &["read-tree", "-m", "-i", &index_tree, &new_index], &[], None), "read-tree (index)")?;
        if fail_at == Some(FailPoint::Index) {
            return Err("test failure after the index update".into());
        }
        run(cwd, &["update-index", "-q", "--refresh"]);
        Ok(())
    })();
    if let Err(why) = steps {
        let mut problems: Vec<String> = Vec::new();
        if moved_ref {
            let r = run(cwd, &["update-ref", "-m", "mascc sync: undo", "HEAD", h, &c]);
            if r.code != 0 {
                problems.push(format!("HEAD: {}", r.err));
            }
        }
        if moved_files {
            // Back from `result` to the worktree's own tree: a scratch index at `result`, then a reset to the old tree.
            let back = tmp.join("index.back");
            let env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", back.as_os_str())];
            let r1 = run_env(cwd, &["read-tree", &result], &env, None).unwrap_or(Run { code: -1, out: String::new(), err: String::new() });
            let r2 = if r1.code == 0 { run_env(cwd, &["read-tree", "--reset", "-u", &worktree_tree], &env, None).unwrap_or(Run { code: -1, out: String::new(), err: String::new() }) } else { r1 };
            if r2.code != 0 {
                problems.push(format!("files: {}", r2.err));
            }
        }
        let restored = if had_index { std::fs::copy(&backup, &real_index).map(|_| ()) } else { std::fs::remove_file(&real_index).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }) };
        if let Err(e) = restored {
            problems.push(format!("index: {e}"));
        }
        let tail = if problems.is_empty() { "; the workspace was restored".to_string() } else { format!("; restoring also failed ({})", problems.join("; ")) };
        return Ok(no(SkipReason::Failed, vec![], format!("{why}{tail}")));
    }
    Ok(SyncOutcome::Merged { from: h.to_string(), head: c, fast_forward, files })
}

/// `/identity|name|email/i`.
fn regex_identity(s: &str) -> bool {
    let l = s.to_lowercase();
    l.contains("identity") || l.contains("name") || l.contains("email")
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_progress() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(in_progress_op(d.path()), None);
        std::fs::write(d.path().join("MERGE_HEAD"), "").unwrap();
        assert_eq!(in_progress_op(d.path()), Some("a merge"));
    }
}
