//! Research metrics: per-transaction counters and a run summary, from the store alone (no git, no
//! filesystem), so they work on archived copies of state.db. Shapes: TxnMetrics and MetricsSummary.

use crate::{FromRow, NotificationRow, SqliteStore, StoreResult, TxnRow};
use mascc_stig_core::json::{js_number, num};
use mascc_stig_core::types::WRITE_TOOLS;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

pub struct MetricsOptions {
    /// Keep transactions that began, or had calls, at or after this time (epoch ms).
    pub since: Option<i64>,
    pub now: i64,
}

/// Lower median (the smaller middle value for even counts).
pub fn lower_median(xs: &[i64]) -> Option<i64> {
    if xs.is_empty() {
        return None;
    }
    let mut s = xs.to_vec();
    s.sort();
    Some(s[(s.len() - 1) / 2])
}

/// Maps a session id to its top-level session: parent_id, else the `<session>/<agent>` prefix.
pub struct TopLevel(HashMap<String, Option<String>>);

impl TopLevel {
    pub fn load(s: &SqliteStore) -> StoreResult<TopLevel> {
        let mut st = s.conn().prepare("SELECT id, parent_id FROM session")?;
        let m = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?.collect::<Result<HashMap<_, _>, _>>()?;
        Ok(TopLevel(m))
    }
    pub fn of(&self, id: &str) -> String {
        let mut cur = id.to_string();
        for _ in 0..32 {
            let p = match self.0.get(&cur) {
                Some(Some(p)) => Some(p.clone()),
                _ => cur.find('/').map(|i| cur[..i].to_string()),
            };
            match p {
                Some(p) if !p.is_empty() && p != cur => cur = p,
                _ => break,
            }
        }
        cur
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TxnMetrics {
    pub txn_id: i64,
    pub workspace: String,
    pub branch: Option<String>,
    pub status: String,
    pub policy: String,
    pub began_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub sessions: i64,
    pub calls: i64,
    pub failed_calls: i64,
    pub denied_calls: i64,
    pub reads: i64,
    pub writes: i64,
    pub predicates: i64,
    pub exec_calls: i64,
    pub files_written: i64,
    pub notices_received: i64,
    pub notices_delivered: i64,
    pub notice_latency_ms_p50: Option<i64>,
    pub refreshes: i64,
    pub land_attempts: i64,
    pub land_result: Option<String>,
    pub reject_reasons: Vec<String>,
}

/// TxnMetrics fields in declaration order (the CSV column order).
pub const TXN_METRICS_FIELDS: &[&str] = &[
    "txnId", "workspace", "branch", "status", "policy", "beganAt", "endedAt", "durationMs", "sessions", "calls", "failedCalls", "deniedCalls", "reads",
    "writes", "predicates", "execCalls", "filesWritten", "noticesReceived", "noticesDelivered", "noticeLatencyMsP50", "refreshes", "landAttempts",
    "landResult", "rejectReasons",
];

impl TxnMetrics {
    pub fn to_json(&self) -> Value {
        json!({
            "txnId": self.txn_id, "workspace": self.workspace, "branch": self.branch, "status": self.status, "policy": self.policy,
            "beganAt": self.began_at, "endedAt": self.ended_at, "durationMs": self.duration_ms, "sessions": self.sessions, "calls": self.calls,
            "failedCalls": self.failed_calls, "deniedCalls": self.denied_calls, "reads": self.reads, "writes": self.writes,
            "predicates": self.predicates, "execCalls": self.exec_calls, "filesWritten": self.files_written,
            "noticesReceived": self.notices_received, "noticesDelivered": self.notices_delivered,
            "noticeLatencyMsP50": self.notice_latency_ms_p50, "refreshes": self.refreshes, "landAttempts": self.land_attempts,
            "landResult": self.land_result, "rejectReasons": self.reject_reasons,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MetricsSummary {
    pub from: Option<i64>,
    pub to: i64,
    pub transactions: i64,
    pub committed: i64,
    pub aborted: i64,
    pub open: i64,
    pub landed: i64,
    pub rejected_landings: i64,
    pub reject_rate: Option<f64>,
    pub notices_queued: i64,
    pub notices_delivered: i64,
    /// In the order each kind was first counted.
    pub notices_by_kind: Vec<(String, i64)>,
    pub median_notice_latency_ms: Option<i64>,
    pub denied_writes: i64,
    pub refreshes: i64,
    pub committed_per_hour: Option<f64>,
    pub median_txn_duration_ms: Option<i64>,
}

impl MetricsSummary {
    pub fn to_json(&self) -> Value {
        let kinds: Map<String, Value> = self.notices_by_kind.iter().map(|(k, n)| (k.clone(), json!(n))).collect();
        json!({
            "from": self.from, "to": self.to, "transactions": self.transactions, "committed": self.committed, "aborted": self.aborted,
            "open": self.open, "landed": self.landed, "rejectedLandings": self.rejected_landings,
            "rejectRate": self.reject_rate.map(num), "noticesQueued": self.notices_queued, "noticesDelivered": self.notices_delivered,
            "noticesByKind": kinds, "medianNoticeLatencyMs": self.median_notice_latency_ms, "deniedWrites": self.denied_writes,
            "refreshes": self.refreshes, "committedPerHour": self.committed_per_hour.map(num), "medianTxnDurationMs": self.median_txn_duration_ms,
        })
    }
}

fn all_txns(s: &SqliteStore) -> StoreResult<Vec<TxnRow>> {
    let mut st = s.conn().prepare("SELECT * FROM txn_workspace ORDER BY id")?;
    let rows = st.query_map([], TxnRow::from_row)?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn all_notices(s: &SqliteStore) -> StoreResult<Vec<NotificationRow>> {
    let mut st = s.conn().prepare("SELECT * FROM notification ORDER BY id")?;
    let rows = st.query_map([], NotificationRow::from_row)?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn sessions_of(s: &SqliteStore, top: &TopLevel, keep: Option<&HashSet<i64>>) -> StoreResult<HashMap<i64, HashSet<String>>> {
    let mut out: HashMap<i64, HashSet<String>> = HashMap::new();
    let mut st = s.conn().prepare("SELECT DISTINCT txn_id, session_id FROM call WHERE txn_id IS NOT NULL AND session_id IS NOT NULL")?;
    for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (t, sid) = r?;
        if keep.is_some_and(|k| !k.contains(&t)) {
            continue;
        }
        out.entry(t).or_default().insert(top.of(&sid));
    }
    Ok(out)
}

/// Notifications attributed to each transaction: by recipient_txn, else by recipient session within its lifetime.
fn notices_by_txn(
    notices: &[NotificationRow], txns: &[TxnRow], sessions: &HashMap<i64, HashSet<String>>, top: &TopLevel, now: i64,
) -> Vec<(i64, Vec<NotificationRow>)> {
    let mut out: Vec<(i64, Vec<NotificationRow>)> = txns.iter().map(|t| (t.id, vec![])).collect();
    let idx: HashMap<i64, usize> = txns.iter().enumerate().map(|(i, t)| (t.id, i)).collect();
    for n in notices {
        if let Some(rt) = n.recipient_txn {
            if let Some(&i) = idx.get(&rt) {
                out[i].1.push(n.clone());
            }
            continue;
        }
        let who = top.of(&n.recipient_session);
        for (i, t) in txns.iter().enumerate() {
            if !sessions.get(&t.id).is_some_and(|s| s.contains(&who)) {
                continue;
            }
            if t.began_at.is_some_and(|b| n.created_at < b) {
                continue;
            }
            if n.created_at > t.ended_at.unwrap_or(now) {
                continue;
            }
            out[i].1.push(n.clone());
            break;
        }
    }
    out
}

fn write_tools_in() -> String {
    WRITE_TOOLS.iter().map(|_| "?").collect::<Vec<_>>().join(",")
}

pub fn txn_metrics(s: &SqliteStore, o: &MetricsOptions) -> StoreResult<Vec<TxnMetrics>> {
    let top = TopLevel::load(s)?;
    // calls: txn → (calls, failed, denied, last_ts)
    let mut calls: HashMap<i64, (i64, i64, i64, Option<i64>)> = HashMap::new();
    {
        let sql = format!(
            "SELECT txn_id, COUNT(*) AS calls,
                    COALESCE(SUM(status = 'failed'), 0) AS failed,
                    COALESCE(SUM(status = 'denied'), 0) AS denied,
                    COALESCE(SUM(status = 'denied' AND tool_name IN ({})), 0) AS denied_writes,
                    MAX(MAX(COALESCE(ts_pre, 0), COALESCE(ts_post, 0))) AS last_ts
               FROM call WHERE txn_id IS NOT NULL GROUP BY txn_id",
            write_tools_in()
        );
        let mut st = s.conn().prepare(&sql)?;
        for r in st.query_map(rusqlite::params_from_iter(WRITE_TOOLS), |r| Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?, r.get(5)?))))? {
            let (k, v) = r?;
            calls.insert(k, v);
        }
    }
    let mut accesses: HashMap<i64, [i64; 5]> = HashMap::new();
    {
        let mut st = s.conn().prepare(
            "SELECT c.txn_id,
                    COALESCE(SUM(a.mode = 'read'), 0) AS reads,
                    COALESCE(SUM(a.mode = 'write'), 0) AS writes,
                    COALESCE(SUM(a.mode = 'predicate'), 0) AS predicates,
                    COUNT(DISTINCT CASE WHEN a.mode = 'exec' THEN c.id END) AS exec_calls,
                    COUNT(DISTINCT CASE WHEN a.mode = 'write' AND r.kind = 'file'
                                        THEN COALESCE(a.workspace_id, '') || char(0) || r.id END) AS files_written
               FROM access a JOIN call c ON c.id = a.call_id LEFT JOIN resource r ON r.id = a.resource_id
              WHERE c.txn_id IS NOT NULL GROUP BY c.txn_id",
        )?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?])))? {
            let (k, v) = r?;
            accesses.insert(k, v);
        }
    }
    let sessions = sessions_of(s, &top, None)?;
    let mut refreshes: HashMap<i64, i64> = HashMap::new();
    {
        let mut st = s.conn().prepare("SELECT txn_id, COUNT(*) AS n FROM txn_event WHERE kind = 'refresh' GROUP BY txn_id")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (k, v) = r?;
            refreshes.insert(k, v);
        }
    }
    let mut recs: HashMap<i64, Vec<(String, Option<String>)>> = HashMap::new();
    {
        let mut st = s.conn().prepare("SELECT txn_id, result, reason FROM commit_rec ORDER BY started_at, id")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))? {
            let (t, res, why) = r?;
            recs.entry(t).or_default().push((res, why));
        }
    }
    let mut txns = all_txns(s)?;
    if let Some(since) = o.since {
        txns.retain(|t| t.began_at.is_some_and(|b| b >= since) || calls.get(&t.id).and_then(|c| c.3).is_some_and(|l| l >= since));
    }
    let notices = notices_by_txn(&all_notices(s)?, &txns, &sessions, &top, o.now);
    Ok(txns
        .iter()
        .zip(notices)
        .map(|(t, (_, ns))| {
            let c = calls.get(&t.id).copied().unwrap_or((0, 0, 0, None));
            let a = accesses.get(&t.id).copied().unwrap_or([0; 5]);
            let delivered: Vec<&NotificationRow> = ns.iter().filter(|n| n.delivered_at.is_some()).collect();
            let attempts = recs.get(&t.id).cloned().unwrap_or_default();
            let last = attempts.iter().rfind(|(r, _)| r == "landed" || r == "rejected").map(|(r, _)| r.clone());
            let end = t.ended_at.or((t.status == "open" || t.status == "validating").then_some(o.now));
            TxnMetrics {
                txn_id: t.id,
                workspace: t.workspace.short_name(),
                branch: t.branch.clone(),
                status: t.status.clone(),
                policy: t.policy.clone(),
                began_at: t.began_at,
                ended_at: t.ended_at,
                duration_ms: match (t.began_at, end) {
                    (Some(b), Some(e)) => Some(e - b),
                    _ => None,
                },
                sessions: sessions.get(&t.id).map(|s| s.len() as i64).unwrap_or(0),
                calls: c.0,
                failed_calls: c.1,
                denied_calls: c.2,
                reads: a[0],
                writes: a[1],
                predicates: a[2],
                exec_calls: a[3],
                files_written: a[4],
                notices_received: ns.len() as i64,
                notices_delivered: delivered.len() as i64,
                notice_latency_ms_p50: lower_median(&delivered.iter().map(|n| n.delivered_at.unwrap_or(0) - n.created_at).collect::<Vec<_>>()),
                refreshes: refreshes.get(&t.id).copied().unwrap_or(0),
                land_attempts: attempts.len() as i64,
                land_result: last,
                reject_reasons: attempts.iter().filter(|(r, why)| r == "rejected" && why.as_deref().is_some_and(|w| !w.is_empty())).filter_map(|(_, w)| w.clone()).collect(),
            }
        })
        .collect())
}

/// The run summary over `rows` (txn_metrics with the same options).
pub fn summarize(rows: &[TxnMetrics], s: &SqliteStore, o: &MetricsOptions) -> StoreResult<MetricsSummary> {
    let ids: HashSet<i64> = rows.iter().map(|r| r.txn_id).collect();
    let count = |st: &str| rows.iter().filter(|r| r.status == st).count() as i64;
    let (mut landed, mut rejected) = (0, 0);
    {
        let mut st = s.conn().prepare("SELECT txn_id, result FROM commit_rec")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let (t, res) = r?;
            if !ids.contains(&t) {
                continue;
            }
            if res == "landed" {
                landed += 1;
            } else if res == "rejected" {
                rejected += 1;
            }
        }
    }
    let top = TopLevel::load(s)?;
    let txns: Vec<TxnRow> = all_txns(s)?.into_iter().filter(|t| ids.contains(&t.id)).collect();
    let sessions = sessions_of(s, &top, Some(&ids))?;
    let all = all_notices(s)?;
    let mut attributed: HashSet<i64> = HashSet::new();
    let mut notices: Vec<NotificationRow> = vec![];
    for (_, list) in notices_by_txn(&all, &txns, &sessions, &top, o.now) {
        for n in list {
            attributed.insert(n.id);
            notices.push(n);
        }
    }
    let all_ids: HashSet<i64> = all_txns(s)?.iter().map(|t| t.id).collect();
    for n in &all {
        if attributed.contains(&n.id) {
            continue;
        }
        if n.recipient_txn.is_some_and(|t| all_ids.contains(&t)) {
            continue;
        }
        if o.since.is_some_and(|since| n.created_at < since) {
            continue;
        }
        notices.push(n.clone());
    }
    let mut by_kind: Vec<(String, i64)> = vec![];
    for n in &notices {
        match by_kind.iter_mut().find(|(k, _)| *k == n.kind) {
            Some(e) => e.1 += 1,
            None => by_kind.push((n.kind.clone(), 1)),
        }
    }
    let delivered: Vec<&NotificationRow> = notices.iter().filter(|n| n.delivered_at.is_some()).collect();
    let mut denied_writes = 0;
    {
        let sql = format!(
            "SELECT txn_id, COUNT(*) AS n FROM call WHERE status = 'denied' AND txn_id IS NOT NULL AND tool_name IN ({}) GROUP BY txn_id",
            write_tools_in()
        );
        let mut st = s.conn().prepare(&sql)?;
        for r in st.query_map(rusqlite::params_from_iter(WRITE_TOOLS), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (t, n) = r?;
            if ids.contains(&t) {
                denied_writes += n;
            }
        }
    }
    let committed: Vec<&TxnMetrics> = rows.iter().filter(|r| r.status == "committed").collect();
    let began: Vec<i64> = committed.iter().filter_map(|r| r.began_at).collect();
    let ended: Vec<i64> = committed.iter().filter_map(|r| r.ended_at).collect();
    let mut per_hour = None;
    if committed.len() >= 2 && !began.is_empty() && !ended.is_empty() {
        let span = ended.iter().max().unwrap() - began.iter().min().unwrap();
        if span > 0 {
            per_hour = Some(committed.len() as f64 / (span as f64 / 3_600_000.0));
        }
    }
    Ok(MetricsSummary {
        from: o.since,
        to: o.now,
        transactions: rows.len() as i64,
        committed: committed.len() as i64,
        aborted: count("aborted"),
        open: count("open") + count("validating"),
        landed,
        rejected_landings: rejected,
        reject_rate: (landed + rejected > 0).then(|| rejected as f64 / (landed + rejected) as f64),
        notices_queued: notices.len() as i64,
        notices_delivered: delivered.len() as i64,
        notices_by_kind: by_kind,
        median_notice_latency_ms: lower_median(&delivered.iter().map(|n| n.delivered_at.unwrap_or(0) - n.created_at).collect::<Vec<_>>()),
        denied_writes,
        refreshes: rows.iter().map(|r| r.refreshes).sum(),
        committed_per_hour: per_hour,
        median_txn_duration_ms: lower_median(&rows.iter().filter_map(|r| r.duration_ms).collect::<Vec<_>>()),
    })
}

/// RFC 4180 field: quoted when it contains a comma, quote, CR or LF.
pub fn csv_field(v: &Value) -> String {
    let s = match v {
        Value::Null => String::new(),
        Value::Array(a) => a.iter().map(|x| x.as_str().map(String::from).unwrap_or_else(|| x.to_string())).collect::<Vec<_>>().join(" | "),
        Value::String(s) => s.clone(),
        Value::Number(n) => js_number(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => b.to_string(),
        Value::Object(_) => "[object Object]".into(),
    };
    if s.contains(['"', ',', '\r', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// Header plus one row per transaction, CRLF line endings.
pub fn to_csv(rows: &[TxnMetrics]) -> String {
    let mut lines = vec![TXN_METRICS_FIELDS.join(",")];
    for r in rows {
        let j = r.to_json();
        lines.push(TXN_METRICS_FIELDS.iter().map(|f| csv_field(&j[*f])).collect::<Vec<_>>().join(","));
    }
    lines.join("\r\n") + "\r\n"
}
