//! mascc sessions: one row per agent session with activity counts.

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::context::require_enabled;
use crate::format::{fmt_date_time, short_session, since_option, table, workspace_label, Colors, TableOpts};
use mascc_stig_core::json::pretty;
use mascc_stig_store::{FromRow, SessionRow, SqliteStore, Store, CALL_AT};
use serde_json::{json, Value};
use std::collections::HashMap;

const USAGE: &str = include_str!("../../help/sessions.txt");
/// A session seen in the last 30 minutes is active.
pub const ACTIVE_WINDOW_MS: i64 = 30 * 60_000;

pub struct SessionSummary {
    pub row: SessionRow,
    /// Where its workspace is (its locator: the directory, for the local kind).
    pub workspace_root: Option<String>,
    pub calls: i64,
    pub reads: i64,
    pub writes: i64,
    pub files_written: i64,
    pub state: &'static str,
}

impl SessionSummary {
    fn to_json(&self) -> Value {
        let s = &self.row;
        json!({
            "id": s.id, "parent_id": s.parent_id, "agent_kind": s.agent_kind, "harness": s.harness, "model": s.model, "agent_type": s.agent_type, "label": s.label,
            "workspace_root": self.workspace_root, "branch": s.branch, "base_commit": s.base_commit, "started_at": s.started_at,
            "last_seen_at": s.last_seen_at, "ended_at": s.ended_at, "end_reason": s.end_reason, "calls": self.calls, "reads": self.reads,
            "writes": self.writes, "files_written": self.files_written, "state": self.state,
        })
    }
}

struct CallAgg {
    calls: i64,
    first_ts: Option<i64>,
    last_ts: Option<i64>,
    workspace_root: Option<String>,
    branch: Option<String>,
}

pub fn summarize_sessions(db: &SqliteStore, since: Option<i64>, now: i64) -> crate::Result<Vec<SessionSummary>> {
    let ts_cond = if since.is_some() { "AND COALESCE(c.ts_pre, c.ts_post) >= ?" } else { "" };
    let p: Vec<i64> = since.into_iter().collect();
    let mut calls: Vec<(String, CallAgg)> = vec![];
    {
        let mut st = db.conn().prepare(&format!(
            "SELECT c.session_id, COUNT(*) AS calls, MIN(COALESCE(c.ts_pre, c.ts_post)) AS first_ts,
                    MAX(MAX(COALESCE(c.ts_post, 0), COALESCE(c.ts_pre, 0))) AS last_ts,
                    MAX(c.workspace_root) AS workspace_root, MAX(c.branch) AS branch
               FROM {CALL_AT} c WHERE c.session_id IS NOT NULL {ts_cond} GROUP BY c.session_id"
        ))?;
        for r in st.query_map(mascc_stig_store::rusqlite::params_from_iter(&p), |r| {
            Ok((r.get::<_, String>(0)?, CallAgg { calls: r.get(1)?, first_ts: r.get(2)?, last_ts: r.get(3)?, workspace_root: r.get(4)?, branch: r.get(5)? }))
        })? {
            calls.push(r?);
        }
    }
    let mut accesses: HashMap<String, (i64, i64, i64)> = HashMap::new();
    {
        let mut st = db.conn().prepare(&format!(
            "SELECT c.session_id,
                    SUM(a.mode = 'read') AS reads,
                    SUM(a.mode = 'write') AS writes,
                    COUNT(DISTINCT CASE WHEN a.mode = 'write' AND r.kind = 'file'
                                        THEN COALESCE(a.workspace_id, '') || char(0) || r.id END) AS files_written
               FROM access a JOIN call c ON c.id = a.call_id LEFT JOIN resource r ON r.id = a.resource_id
              WHERE c.session_id IS NOT NULL {ts_cond} GROUP BY c.session_id"
        ))?;
        for r in st.query_map(mascc_stig_store::rusqlite::params_from_iter(&p), |r| {
            Ok((r.get::<_, String>(0)?, (r.get::<_, Option<i64>>(1)?.unwrap_or(0), r.get::<_, Option<i64>>(2)?.unwrap_or(0), r.get::<_, i64>(3)?)))
        })? {
            let (k, v) = r?;
            accesses.insert(k, v);
        }
    }
    let mut rows: Vec<SessionRow> = {
        let mut st = db.conn().prepare("SELECT * FROM session")?;
        let r = st.query_map([], SessionRow::from_row)?.collect::<Result<Vec<_>, _>>()?;
        r
    };
    // Calls whose session row is missing (e.g. SessionStart not seen) still count as sessions.
    for (id, c) in &calls {
        if !rows.iter().any(|s| &s.id == id) {
            let parent = id.find('/').filter(|i| *i > 0).map(|i| id[..i].to_string());
            rows.push(SessionRow {
                id: id.clone(),
                parent_id: parent,
                agent_kind: "claude-code".into(),
                agent_type: None,
                label: None,
                workspace_id: None,
                branch: c.branch.clone(),
                base_commit: None,
                started_at: None,
                ended_at: None,
                last_seen_at: None,
                end_reason: None,
                model: None,
                harness: None,
            });
        }
    }
    let locators: HashMap<String, String> = db.all_workspaces()?.into_iter().map(|w| (w.workspace.id, w.workspace.locator)).collect();
    let mut out = vec![];
    for mut s in rows {
        let c = calls.iter().find(|(id, _)| *id == s.id).map(|(_, c)| c);
        let a = accesses.get(&s.id).copied().unwrap_or((0, 0, 0));
        // `c?.last_ts || null`: a 0 counts as unknown
        let last_seen = [s.last_seen_at, c.and_then(|c| c.last_ts).filter(|t| *t != 0), s.ended_at].into_iter().flatten().max();
        let started = s.started_at.or(c.and_then(|c| c.first_ts));
        if let Some(since) = since {
            if c.is_none() && last_seen.or(started).is_none_or(|t| t < since) {
                continue;
            }
        }
        let state = if s.ended_at.is_some() {
            "ended"
        } else if last_seen.is_some_and(|l| now - l <= ACTIVE_WINDOW_MS) {
            "active"
        } else {
            "idle"
        };
        let workspace_root = s.workspace_id.as_ref().and_then(|id| locators.get(id).cloned()).or_else(|| c.and_then(|c| c.workspace_root.clone()));
        if s.branch.is_none() {
            s.branch = c.and_then(|c| c.branch.clone());
        }
        s.started_at = started;
        s.last_seen_at = last_seen;
        out.push(SessionSummary { row: s, workspace_root, calls: c.map(|c| c.calls).unwrap_or(0), reads: a.0, writes: a.1, files_written: a.2, state });
    }
    // started_at (unknown last), then id (localeCompare; ids are ASCII)
    out.sort_by(|x, y| {
        let k = |s: &SessionSummary| s.row.started_at.map(|t| t as f64).unwrap_or(f64::INFINITY);
        k(x).partial_cmp(&k(y)).unwrap_or(std::cmp::Ordering::Equal).then_with(|| locale_compare(&x.row.id, &y.row.id))
    });
    Ok(out)
}

/// `a.localeCompare(b)` for identifiers: case-insensitive first, then lower case before upper.
pub fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a))
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let p = match parse_cli("sessions", args, &[string("since"), flag("json")], USAGE, false) {
        Cli::Exit(c) => return Ok(c),
        Cli::Run(p) => p,
    };
    let since = match since_option(p.str("since")) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mascc sessions: {}", e.0);
            return Ok(1);
        }
    };
    let Some((_ctx, db)) = require_enabled()? else { return Ok(1) };
    let now = mascc_stig_core::clock::now_ms();
    let list = summarize_sessions(&db, since, now)?;
    if p.flag("json") {
        out(&format!("{}\n", pretty(&Value::Array(list.iter().map(|s| s.to_json()).collect()))));
        return Ok(0);
    }
    if list.is_empty() {
        out("no sessions\n");
        return Ok(0);
    }
    let c = Colors::auto();
    let rows: Vec<Vec<String>> = list
        .iter()
        .map(|s| {
            let r = &s.row;
            let agent = r.label.clone().or(r.agent_type.clone()).or(r.harness.clone()).unwrap_or_else(|| if !r.agent_kind.is_empty() && r.agent_kind != "claude-code" { r.agent_kind.clone() } else { String::new() });
            let state = match s.state {
                "active" => c.green(s.state),
                "idle" => c.yellow(s.state),
                _ => c.dim(s.state),
            };
            vec![
                c.magenta(&short_session(Some(&r.id))),
                agent,
                c.cyan(&workspace_label(s.workspace_root.as_deref(), None)),
                r.branch.clone().unwrap_or_else(|| "-".into()),
                fmt_date_time(r.started_at, now),
                fmt_date_time(r.last_seen_at, now),
                s.calls.to_string(),
                s.reads.to_string(),
                s.writes.to_string(),
                s.files_written.to_string(),
                state,
            ]
        })
        .collect();
    let header = ["SESSION", "AGENT", "WORKSPACE", "BRANCH", "STARTED", "LAST SEEN", "CALLS", "READS", "WRITES", "FILES W", "STATE"].iter().map(|h| c.bold(h)).collect();
    out(&format!("{}\n", table(&rows, &TableOpts { header: Some(header), right_align: &[6, 7, 8, 9], ..Default::default() })));
    Ok(0)
}
