//! The store queries of the history checker (`load_ops`, `load_calls` and `group_calls`):
//! the recorded reads and writes with their versions, and the calls regrouped by a boundary policy. The dependency
//! graph and the read-version rule over them need the symbol analysis (mascc-stig-check).

use crate::{SqliteStore, StoreResult};
use std::collections::HashMap;

pub const BOUNDARY_POLICIES: &[&str] = &["branch", "session", "session-split", "prompt", "head-epoch", "checkpoint"];

/// One recorded read or write of a repository file by a successful call.
#[derive(Debug, Clone, PartialEq)]
pub struct Op {
    pub access_id: i64,
    pub call_id: i64,
    /// 'read' | 'write'
    pub mode: String,
    pub path: String,
    pub workspace: Option<String>,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub v_before: Option<String>,
    pub v_after: Option<String>,
    /// The store revision of the call: revisions, not times, decide what came first.
    pub ts: i64,
    pub head: Option<String>,
}

/// The ops of every successful call, by call id, in access order.
pub fn load_ops(s: &SqliteStore) -> StoreResult<HashMap<i64, Vec<Op>>> {
    let mut st = s.conn().prepare(
        "SELECT a.id AS accessId, a.call_id AS callId, a.mode, r.path, (SELECT w.locator FROM workspace w WHERE w.id = a.workspace_id) AS workspace,
                CASE WHEN a.mode = 'write' THEN a.old_start ELSE a.line_start END AS start,
                CASE WHEN a.mode = 'write' THEN a.old_end ELSE a.line_end END AS \"end\",
                a.version_before AS vBefore, a.version_after AS vAfter, COALESCE(c.rev_post, c.rev_pre) AS ts, c.head_commit AS head
         FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
         WHERE c.status = 'ok' AND r.kind = 'file' AND r.scope = 'repo' AND a.mode IN ('read', 'write')
         ORDER BY a.id",
    )?;
    let mut out: HashMap<i64, Vec<Op>> = HashMap::new();
    for r in st.query_map([], |r| {
        Ok(Op {
            access_id: r.get(0)?,
            call_id: r.get(1)?,
            mode: r.get(2)?,
            path: r.get(3)?,
            workspace: r.get(4)?,
            start: r.get(5)?,
            end: r.get(6)?,
            v_before: r.get(7)?,
            v_after: r.get(8)?,
            ts: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
            head: r.get(10)?,
        })
    })? {
        let o = r?;
        out.entry(o.call_id).or_default().push(o);
    }
    Ok(out)
}

/// A successful call, as the boundary policies see it.
#[derive(Debug, Clone, PartialEq)]
pub struct CallRef {
    pub call_id: i64,
    pub session_id: Option<String>,
    pub root_session: Option<String>,
    pub branch_txn: Option<i64>,
    pub workspace: Option<String>,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub prompt_id: Option<String>,
    pub ts: i64,
    pub rev: i64,
}

pub fn load_calls(s: &SqliteStore) -> StoreResult<Vec<CallRef>> {
    let mut st = s.conn().prepare(
        "SELECT c.id AS callId, c.session_id AS sessionId,
                COALESCE(s.parent_id, CASE WHEN instr(c.session_id, '/') > 0 THEN substr(c.session_id, 1, instr(c.session_id, '/') - 1) ELSE c.session_id END) AS rootSession,
                c.txn_id AS branchTxn, (SELECT w.locator FROM workspace w WHERE w.id = c.workspace_id) AS workspace, c.branch, c.head_commit AS head, c.prompt_id AS promptId,
                COALESCE(c.ts_pre, c.ts_post) AS ts, COALESCE(c.rev_pre, c.rev_post) AS rev
         FROM call c LEFT JOIN session s ON s.id = c.session_id
         WHERE c.status = 'ok'
         ORDER BY COALESCE(c.rev_pre, c.rev_post), c.id",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok(CallRef {
                call_id: r.get(0)?,
                session_id: r.get(1)?,
                root_session: r.get(2)?,
                branch_txn: r.get(3)?,
                workspace: r.get(4)?,
                branch: r.get(5)?,
                head: r.get(6)?,
                prompt_id: r.get(7)?,
                ts: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                rev: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A transaction under a boundary policy.
#[derive(Debug, Clone, PartialEq)]
pub struct TxnGroup {
    pub key: String,
    pub calls: Vec<CallRef>,
    pub workspace: Option<String>,
    pub branch: Option<String>,
    pub first_ts: i64,
    pub last_ts: i64,
    pub first_rev: i64,
    pub last_rev: i64,
    /// committed iff every underlying branch transaction committed; aborted iff any aborted; else open.
    pub status: &'static str,
    pub commit_rev: Option<i64>,
    pub branch_txns: Vec<i64>,
}

fn opt<T: std::fmt::Display>(v: &Option<T>, dflt: &str) -> String {
    v.as_ref().map(|x| x.to_string()).unwrap_or_else(|| dflt.to_string())
}

/// The group key of a call under a policy.
pub fn key_for(c: &CallRef, policy: &str) -> String {
    match policy {
        "branch" => match c.branch_txn {
            Some(t) => format!("branch:{t}"),
            None => format!("branch:{}|{}", opt(&c.workspace, "null"), opt(&c.branch, "null")),
        },
        "session" => format!("session:{}", opt(&c.root_session, "-")),
        "session-split" => format!("session:{}", opt(&c.session_id, "-")),
        "prompt" => format!("prompt:{}:{}", opt(&c.root_session, "-"), opt(&c.prompt_id, "none")),
        "head-epoch" => format!("epoch:{}|{}|{}", opt(&c.workspace, "-"), opt(&c.branch, "-"), opt(&c.head, "unborn")),
        _ => format!("cp:{}:0", opt(&c.branch_txn, "-")),
    }
}

/// Regroup the calls under a boundary policy, ordered by their first revision.
/// A caller's own grouping of a call (None: the policy's).
pub type KeyOf<'a> = &'a dyn Fn(&CallRef) -> Option<String>;

pub fn group_calls(s: &SqliteStore, policy: &str, calls: Vec<CallRef>, key_of: Option<KeyOf>) -> StoreResult<Vec<TxnGroup>> {
    let mut txns: HashMap<i64, (String, Option<i64>)> = HashMap::new();
    {
        let mut st = s.conn().prepare("SELECT id, status, ended_rev FROM txn")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?)))? {
            let (id, status, rev) = r?;
            txns.insert(id, (status, rev));
        }
    }
    let mut groups: Vec<TxnGroup> = vec![];
    let mut index: HashMap<String, usize> = HashMap::new();
    for c in calls {
        let key = key_of.and_then(|f| f(&c)).unwrap_or_else(|| key_for(&c, policy));
        let i = *index.entry(key.clone()).or_insert_with(|| {
            groups.push(TxnGroup {
                key,
                calls: vec![],
                workspace: c.workspace.clone(),
                branch: c.branch.clone(),
                first_ts: c.ts,
                last_ts: c.ts,
                first_rev: c.rev,
                last_rev: c.rev,
                status: "open",
                commit_rev: None,
                branch_txns: vec![],
            });
            groups.len() - 1
        });
        let g = &mut groups[i];
        g.last_ts = g.last_ts.max(c.ts);
        g.last_rev = g.last_rev.max(c.rev);
        if let Some(t) = c.branch_txn {
            if !g.branch_txns.contains(&t) {
                g.branch_txns.push(t);
            }
        }
        g.calls.push(c);
    }
    for g in &mut groups {
        let ts: Vec<&(String, Option<i64>)> = g.branch_txns.iter().filter_map(|id| txns.get(id)).collect();
        if ts.iter().any(|t| t.0 == "aborted") {
            g.status = "aborted";
        } else if !ts.is_empty() && ts.iter().all(|t| t.0 == "committed") {
            g.status = "committed";
            g.commit_rev = ts.iter().map(|t| t.1.unwrap_or(0)).max();
        }
    }
    groups.sort_by_key(|g| g.first_rev);
    Ok(groups)
}
