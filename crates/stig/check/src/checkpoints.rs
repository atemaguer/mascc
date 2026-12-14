//! Checkpoint attribution. A transaction's branch is a
//! sequence of the agent's own commits; to validate or land a prefix of them, each recorded call is assigned to the
//! checkpoint whose work it is.
//!
//! Rule: a call made while HEAD was checkpoint Cᵢ contributes to Cᵢ₊₁; HEAD at the tip means uncommitted work; HEAD at
//! the snapshot base (or before the checkpoints) means the first checkpoint. Amends fold calls into the replacement;
//! rebased commits are matched by (author date, subject), with patch-id to break ties. A call that can't be placed
//! goes to the first checkpoint: attribution errors cost precision, never soundness.

use crate::{Db, Result};
use mascc_stig_core::TxnRow;
use mascc_stig_git::git::{git_maybe, is_ancestor};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub index: usize,
    pub commit: String,
    pub subject: String,
    /// Files this checkpoint changed (first parent → commit).
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    /// merge-base(target, tip): where the checkpoints start.
    pub base: String,
    pub tip: String,
    pub checkpoints: Vec<Checkpoint>,
    /// Call id → checkpoint index; `checkpoints.len()` = uncommitted work after the tip. (A Map in insertion order.)
    pub by_call: Vec<(i64, usize)>,
    /// Calls placed through the rewrite mapping (their HEAD was rebased or amended away).
    pub remapped: Vec<i64>,
    /// Calls whose HEAD couldn't be placed: attributed to checkpoint 0.
    pub unplaced: Vec<i64>,
}

impl Attribution {
    /// The checkpoint index of a call.
    pub fn of_call(&self, call: i64) -> Option<usize> {
        self.by_call.iter().find(|(c, _)| *c == call).map(|(_, i)| *i)
    }
}

struct CommitInfo {
    author_time: String,
    subject: String,
}

fn info(cwd: &str, commit: &str) -> Option<CommitInfo> {
    let out = git_maybe(cwd, &["show", "-s", "--format=%H%x09%at%x09%s", commit])?;
    let mut parts = out.split('\t');
    let _c = parts.next();
    let at = parts.next().unwrap_or("").to_string();
    let subject = parts.collect::<Vec<_>>().join("\t");
    Some(CommitInfo { author_time: at, subject })
}

fn patch_id(cwd: &str, commit: &str) -> Option<String> {
    let diff = git_maybe(cwd, &["show", "--format=", "--no-color", commit])?;
    let mut child = Command::new("git").args(["patch-id", "--stable"]).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    {
        let mut stdin = child.stdin.take()?;
        // git_maybe dropped one trailing newline; what git patch-id reads is the same diff.
        let _ = stdin.write_all(diff.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    let first = s.split(' ').next().unwrap_or("");
    if first.is_empty() {
        None
    } else {
        Some(first.to_string())
    }
}

fn nonempty_lines(s: Option<String>) -> Vec<String> {
    s.map(|o| o.split('\n').filter(|l| !l.is_empty()).map(str::to_string).collect()).unwrap_or_default()
}

/// The branch's checkpoints from merge-base(target, tip) to tip, following first parents, oldest first.
pub fn checkpoints_of(cwd: &str, base: &str, tip: &str) -> Vec<Checkpoint> {
    if base == tip {
        return vec![];
    }
    nonempty_lines(git_maybe(cwd, &["rev-list", "--reverse", "--first-parent", &format!("{base}..{tip}")]))
        .into_iter()
        .enumerate()
        .map(|(index, commit)| Checkpoint {
            index,
            subject: info(cwd, &commit).map(|i| i.subject).unwrap_or_default(),
            files: nonempty_lines(Some(git_maybe(cwd, &["diff", "--no-renames", "--name-only", &format!("{commit}^"), &commit]).unwrap_or_default())),
            commit,
        })
        .collect()
}

/// Attribute every call of `txn` to a checkpoint of the branch ending at `tip`.
pub fn attribute(db: &Db, txn: &TxnRow, cwd: &str, base: &str, tip: &str) -> Result<Attribution> {
    let checkpoints = checkpoints_of(cwd, base, tip);
    let n = checkpoints.len();
    let index: HashMap<&str, usize> = checkpoints.iter().map(|c| (c.commit.as_str(), c.index)).collect();
    let mut out = Attribution { base: base.into(), tip: tip.into(), checkpoints: vec![], by_call: vec![], remapped: vec![], unplaced: vec![] };
    let first_parent = if n > 0 { git_maybe(cwd, &["rev-parse", &format!("{}^", checkpoints[0].commit)]) } else { Some(base.to_string()) };

    let key_of = |c: &CommitInfo| format!("{}\t{}", c.author_time, c.subject);
    let by_key: RefCell<Option<HashMap<String, Vec<usize>>>> = RefCell::new(None);
    let rewritten: RefCell<HashMap<String, Option<usize>>> = RefCell::new(HashMap::new());
    let map_rewritten = |head: &str| -> Option<usize> {
        if let Some(r) = rewritten.borrow().get(head) {
            return *r;
        }
        let mut bk = by_key.borrow_mut();
        let bk = bk.get_or_insert_with(|| {
            let mut m: HashMap<String, Vec<usize>> = HashMap::new();
            for c in &checkpoints {
                if let Some(i) = info(cwd, &c.commit) {
                    m.entry(key_of(&i)).or_default().push(c.index);
                }
            }
            m
        });
        let mut found = None;
        if let Some(old) = info(cwd, head) {
            let same = bk.get(&key_of(&old)).cloned().unwrap_or_default();
            if same.len() == 1 {
                found = Some(same[0]);
            } else if same.len() > 1 {
                let pid = patch_id(cwd, head);
                let hit: Vec<usize> = match &pid {
                    Some(p) => same.iter().copied().filter(|&i| patch_id(cwd, &checkpoints[i].commit).as_ref() == Some(p)).collect(),
                    None => vec![],
                };
                if hit.len() == 1 {
                    found = Some(hit[0]);
                }
            }
        }
        rewritten.borrow_mut().insert(head.to_string(), found);
        found
    };

    // Amends, from the branch reflog (newest first): each "commit (amend)" entry replaced the entry before it.
    let mut amended_to: HashMap<String, String> = HashMap::new();
    if let Some(branch) = &txn.branch {
        // `%H\t%gs`: the commit and the subject of each entry.
        let full = crate::workspaces::branch_reflog(std::path::Path::new(&cwd.to_string()), &txn.workspace, branch);
        let lines: Vec<String> = nonempty_lines(full).into_iter().map(|l| { let mut p = l.splitn(3, '\t'); let h = p.next().unwrap_or(""); let _ = p.next(); format!("{h}\t{}", p.next().unwrap_or("")) }).collect();
        for k in 0..lines.len().saturating_sub(1) {
            let mut p = lines[k].split('\t');
            let now = p.next().unwrap_or("");
            let subject = p.next();
            if subject.is_some_and(|s| s.starts_with("commit (amend)")) {
                amended_to.insert(lines[k + 1].split('\t').next().unwrap_or("").to_string(), now.to_string());
            }
        }
    }
    let final_amend = |h: &str| -> String {
        let mut h = h.to_string();
        let mut seen = std::collections::HashSet::new();
        while let Some(next) = amended_to.get(&h) {
            if !seen.insert(h.clone()) {
                break;
            }
            h = next.clone();
        }
        h
    };
    let place = |c: &str| -> Option<usize> { index.get(c).copied().or_else(|| map_rewritten(c)) };

    let mut stmt = db.conn().prepare("SELECT id, head_commit AS head FROM call WHERE txn_id = ? ORDER BY id")?;
    let calls: Vec<(i64, Option<String>)> = stmt.query_map([txn.id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
    let mut ancestor_cache: HashMap<String, bool> = HashMap::new();
    let mut precedes = |h: &str| -> bool {
        let Some(fp) = &first_parent else { return false };
        *ancestor_cache.entry(h.to_string()).or_insert_with(|| h == fp || is_ancestor(cwd, h, fp))
    };
    for (id, head) in calls {
        let Some(head) = head.filter(|h| !h.is_empty()) else {
            out.by_call.push((id, 0));
            out.unplaced.push(id);
            continue;
        };
        if let Some(&i) = index.get(head.as_str()) {
            out.by_call.push((id, i + 1));
            continue;
        }
        if head == base || precedes(&head) {
            out.by_call.push((id, 0));
            continue;
        }
        if amended_to.contains_key(&head) {
            if let Some(j) = place(&final_amend(&head)) {
                out.by_call.push((id, j));
                out.remapped.push(id);
                continue;
            }
        }
        if let Some(j) = map_rewritten(&head) {
            out.by_call.push((id, j + 1));
            out.remapped.push(id);
            continue;
        }
        out.by_call.push((id, 0));
        if !is_ancestor(cwd, &head, base) && !is_ancestor(cwd, &head, tip) {
            out.unplaced.push(id);
        }
    }
    out.checkpoints = checkpoints;
    Ok(out)
}

/// One row of [`attribution_summary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointSummary {
    pub index: usize,
    pub commit: Option<String>,
    pub subject: String,
    pub files: Vec<String>,
    pub calls: i64,
    pub reads: i64,
    pub writes: i64,
    pub notices: i64,
}

impl CheckpointSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "index": self.index, "commit": self.commit, "subject": self.subject, "files": self.files,
            "calls": self.calls, "reads": self.reads, "writes": self.writes, "notices": self.notices,
        })
    }
}

/// Per checkpoint (and the uncommitted remainder): how many calls, reads, writes and delivered notices it holds.
pub fn attribution_summary(db: &Db, txn: &TxnRow, a: &Attribution) -> Result<Vec<CheckpointSummary>> {
    let mut counts: HashMap<usize, [i64; 4]> = HashMap::new();
    let by_call: HashMap<i64, usize> = a.by_call.iter().copied().collect();
    for (_, i) in &a.by_call {
        counts.entry(*i).or_default()[0] += 1;
    }
    let mut stmt = db
        .conn()
        .prepare("SELECT a.call_id AS call, a.mode FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ? AND a.mode IN ('read', 'write')")?;
    let acc: Vec<(i64, String)> = stmt.query_map([txn.id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
    for (call, mode) in acc {
        let Some(&i) = by_call.get(&call) else { continue };
        counts.entry(i).or_default()[if mode == "read" { 1 } else { 2 }] += 1;
    }
    let mut stmt = db.conn().prepare("SELECT delivered_call AS call FROM notification WHERE recipient_txn = ? AND delivered_call IS NOT NULL")?;
    let notes: Vec<i64> = stmt.query_map([txn.id], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    for call in notes {
        if let Some(&i) = by_call.get(&call) {
            counts.entry(i).or_default()[3] += 1;
        }
    }
    let row = |index: usize, commit: Option<String>, subject: String, files: Vec<String>, c: [i64; 4]| CheckpointSummary {
        index,
        commit,
        subject,
        files,
        calls: c[0],
        reads: c[1],
        writes: c[2],
        notices: c[3],
    };
    let mut rows: Vec<CheckpointSummary> = a
        .checkpoints
        .iter()
        .map(|c| row(c.index, Some(c.commit.clone()), c.subject.clone(), c.files.clone(), counts.get(&c.index).copied().unwrap_or_default()))
        .collect();
    if let Some(rest) = counts.get(&a.checkpoints.len()) {
        rows.push(row(a.checkpoints.len(), None, "(uncommitted)".into(), vec![], *rest));
    }
    Ok(rows)
}
