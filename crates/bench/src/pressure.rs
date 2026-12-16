//! Replays recorded stig notifications through a proposed pressure score
//! (offline calibration; nothing here runs in stig). `features` recomputes, for every notification in a copy of a
//! store, what the proposal's rules look at: the signal and how much the receiving work depends on it, the exceptions
//! that always interrupt, the rules that never do, the read it rests on, whether it was moot when it would have been
//! delivered, and the receiving session's situation. `replay` then runs the score per work, in time order, for one set
//! of parameters, and says of each notification whether it would have interrupted (at once, or folded into a later
//! crossing), waited for the digest, or only been recorded. `trace_features` reads the warnings of a golden trace
//! (crates/conformance/traces) the same way, from their text. The command line is
//! examples/pressure_replay.rs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;

/// How much the receiving work depends on what changed, weakest first: lines it only read, a name its read lines
/// refer to, lines it wrote, a name its own written code calls, defines or removes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Dep {
    None,
    Read,
    SymRead,
    Wrote,
    SymWritten,
}

impl Dep {
    pub fn read_based(self) -> bool {
        matches!(self, Dep::Read | Dep::SymRead)
    }
}

/// The "never interrupts" rules of the proposal, plus `NotMine` (an access finding told to a session that did not make
/// the access: the shared-checkout rule).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Never {
    CrossWorkspace,
    Ignored,
    Role,
    Moot,
    NotMine,
    /// Not a rule of the proposal: today's names rule (mascc-stig-lang `names`, since the stores were recorded) gives none
    /// of the finding's reasons, so today's sender would not make it. On, the replay also weighs the other findings by
    /// the reasons today's rule keeps (`dep_today`).
    NamesDropped,
}

pub const NEVERS: [Never; 6] = [Never::CrossWorkspace, Never::Ignored, Never::Role, Never::Moot, Never::NotMine, Never::NamesDropped];

/// What the score does with one notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// It crossed the threshold (or is an exception): a message at the next tool call.
    Interrupt,
    /// Below the threshold when it came, but part of a later crossing's message.
    Late,
    /// Below the threshold until it stopped counting: kept for the digest.
    Digest,
    /// A "never" rule: recorded only.
    Record,
}

/// The features of one notification.
#[derive(Clone, Debug, Serialize)]
pub struct Feat {
    /// `<store>:<notification id>` (or `<trace>:<seq>.<n>`).
    pub key: String,
    pub kind: String,
    /// The refresh status, landing result, isolation violation, or `live`/`check`/`landed` (the finding's origin).
    pub sub: String,
    pub severity: String,
    pub session: String,
    /// The receiving work: its transaction, else the session.
    pub work: String,
    /// The receiving workspace's name (`main` for the main checkout).
    pub worker: String,
    pub created: i64,
    pub delivered: Option<i64>,
    /// Shown to the agent today (delivered and not superseded).
    pub shown: bool,
    /// `overlap`, `breaks`, `drift`, `conflicts`, `landing` or `access`.
    pub signal: &'static str,
    pub exception: Option<u8>,
    pub never: Vec<Never>,
    pub dep: Dep,
    /// The dependence from the reasons today's names rule still gives (`dep` when it was not a names finding).
    pub dep_today: Dep,
    /// `dep_today`, a name reason counted as a read when the name is used in another package or language than the
    /// changed file's (a word match across crates or between Rust and TypeScript is rarely a call).
    pub dep_near: Dep,
    pub overlap_lines: i64,
    /// The other work's change hits lines this work read or wrote (not only the same file).
    pub lines_hit: bool,
    /// Lines the receiving work had written when the notification was made.
    pub work_lines: i64,
    /// `fits` units of the work's latest state (places that would not merge).
    pub conflicts: i64,
    /// Commits the work's latest state was behind its target.
    pub behind: i64,
    /// Call sites or references a breaking change hits.
    pub breaks: i64,
    /// When the read the signal rests on was made (read-based signals).
    pub read_at: Option<i64>,
    /// Why it was moot at the next tool call after it was made (when the threshold design would deliver it).
    pub moot: Option<String>,
    /// Why it was moot when it was really delivered.
    pub moot_at_delivery: Option<String>,
    /// When the agent acted on it (re-read or rewrote the path, a sync merged), or its source went away.
    pub acted_at: Option<i64>,
    /// The session works in the main checkout (a reviewer or coordinator).
    pub main_checkout: bool,
    /// Another session shared the checkout at the time.
    pub shared: bool,
    /// The workspace's origin (`mascc`, `adopted`, `seen` ...).
    pub origin: String,
    /// The session ran `mascc land` itself.
    pub lands: bool,
}

// ---------------------------------------------------------------------------------------------------------------
// Reading a store

struct Sess {
    workspace: Option<String>,
    started: i64,
    last_seen: i64,
}

struct Ws {
    name: Option<String>,
    origin: String,
    locator: String,
}

struct Txn {
    status: String,
    ended: Option<i64>,
    workspace: Option<String>,
}

#[derive(Clone)]
struct Acc {
    ts: i64,
    write: bool,
    lines: Option<(i64, i64)>,
}

#[derive(Default)]
struct Index {
    /// Calls per session (root id), their times sorted.
    calls: HashMap<String, Vec<i64>>,
    /// Call id → (session root, workspace accessed is not needed here).
    call_session: HashMap<i64, String>,
    /// (session root, path) → accesses in time order.
    acc: HashMap<(String, String), Vec<Acc>>,
    /// Accesses per call: (path, workspace).
    call_acc: HashMap<i64, Vec<(String, Option<String>)>>,
    /// Per transaction: (ts, fits units, behind) of its state events.
    states: HashMap<i64, Vec<(i64, i64, i64)>>,
    /// Per transaction: times of its refresh (merge) events.
    refreshes: HashMap<i64, Vec<i64>>,
    lands: HashSet<String>,
    /// Per session root: times of its calls that are natural breaks (a commit, a test run).
    breaks: HashMap<String, Vec<i64>>,
}

/// The session a subagent belongs to.
pub fn root(session: &str) -> &str {
    session.split('/').next().unwrap_or(session)
}

fn open(db: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.execute_batch("PRAGMA query_only = 1;")?;
    Ok(c)
}

/// A notification as stored.
pub struct Note {
    pub id: i64,
    pub session: String,
    pub txn: Option<i64>,
    pub source_txn: Option<i64>,
    pub kind: String,
    pub severity: String,
    pub path: Option<String>,
    pub message: String,
    pub detail: Value,
    pub dedupe: String,
    pub created: i64,
    pub delivered: Option<i64>,
}

/// A copy of a store, read into memory.
pub struct Store {
    pub name: String,
    sessions: HashMap<String, Sess>,
    workspaces: HashMap<String, Ws>,
    txns: HashMap<i64, Txn>,
    ix: Index,
    pub notes: Vec<Note>,
}

fn land_command(cmd: &str) -> bool {
    Regex::new(r"(^|[;&|\s])mascc\s+land\b").unwrap().is_match(cmd) && !cmd.contains("--dry-run") && !cmd.contains("--help")
}

/// A shell command that is a natural break for the digest: a commit or a test run (the replay can't tell whether the
/// tests passed).
fn break_command(cmd: &str) -> bool {
    Regex::new(r"git\s+commit|cargo\s+(test|nextest)|pytest|(npm|pnpm|yarn|bun)\s+(run\s+)?test|go\s+test").unwrap().is_match(cmd)
}

impl Store {
    /// Opens a copy of a store read-only (never a live store: copy it with `sqlite3 <db> ".backup <copy>"`).
    pub fn load(name: &str, db: &Path) -> rusqlite::Result<Store> {
        let c = open(db)?;
        let mut sessions = HashMap::new();
        let mut st = c.prepare("SELECT id, workspace_id, started_at, last_seen_at FROM session")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<i64>>(3)?)))? {
            let (id, ws, s, l) = r?;
            sessions.insert(id, Sess { workspace: ws, started: s.unwrap_or(0), last_seen: l.or(s).unwrap_or(0) });
        }
        let mut workspaces = HashMap::new();
        let mut st = c.prepare("SELECT id, name, origin, locator FROM workspace")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
            let (id, name, origin, locator) = r?;
            workspaces.insert(id, Ws { name, origin, locator });
        }
        let mut txns = HashMap::new();
        let mut st = c.prepare("SELECT id, status, ended_at, workspace_id FROM txn")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
            let (id, status, ended, workspace) = r?;
            txns.insert(id, Txn { status, ended, workspace });
        }
        let mut ix = Index::default();
        let mut st = c.prepare("SELECT id, session_id, ts_pre, tool_name, input_json FROM call WHERE session_id IS NOT NULL ORDER BY ts_pre")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?)))? {
            let (id, s, ts, tool, input) = r?;
            let s = root(&s).to_string();
            if let Some(ts) = ts {
                ix.calls.entry(s.clone()).or_default().push(ts);
            }
            if tool.as_deref() == Some("Bash") {
                let cmd = input.and_then(|i| serde_json::from_str::<Value>(&i).ok()).and_then(|v| v["command"].as_str().map(str::to_string)).unwrap_or_default();
                if land_command(&cmd) {
                    ix.lands.insert(s.clone());
                }
                if let (true, Some(ts)) = (break_command(&cmd), ts) {
                    ix.breaks.entry(s.clone()).or_default().push(ts);
                }
            }
            ix.call_session.insert(id, s);
        }
        for v in ix.calls.values_mut().chain(ix.breaks.values_mut()) {
            v.sort();
        }
        let mut st = c.prepare(
            "SELECT a.call_id, r.path, a.mode, a.line_start, a.line_end, a.workspace_id, c.ts_pre, c.session_id FROM access a \
             JOIN resource r ON r.id = a.resource_id JOIN call c ON c.id = a.call_id WHERE r.kind = 'file' AND c.session_id IS NOT NULL ORDER BY c.ts_pre, a.id",
        )?;
        for r in st.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, Option<i64>>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, Option<i64>>(6)?, r.get::<_, String>(7)?))
        })? {
            let (call, path, mode, ls, le, ws, ts, s) = r?;
            ix.call_acc.entry(call).or_default().push((path.clone(), ws));
            if mode != "read" && mode != "write" {
                continue;
            }
            let lines = ls.map(|a| (a, le.unwrap_or(a).max(a)));
            ix.acc.entry((root(&s).to_string(), path)).or_default().push(Acc { ts: ts.unwrap_or(0), write: mode == "write", lines });
        }
        let mut st = c.prepare("SELECT txn_id, kind, ts, detail_json FROM txn_event WHERE kind IN ('state', 'refresh') ORDER BY ts")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?)))? {
            let (txn, kind, ts, d) = r?;
            if kind == "refresh" {
                ix.refreshes.entry(txn).or_default().push(ts);
                continue;
            }
            let d: Value = d.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null);
            let units = if d["fits"]["clean"] == Value::Bool(false) { d["fits"]["units"].as_array().map_or(0, |u| u.len() as i64) } else { 0 };
            let behind = d["behind"]["count"].as_i64().unwrap_or(0);
            ix.states.entry(txn).or_default().push((ts, units, behind));
        }
        let mut notes = Vec::new();
        let mut st = c.prepare(
            "SELECT id, recipient_session, recipient_txn, source_txn, kind, severity, path, message, detail_json, dedupe_key, created_at, delivered_at \
             FROM notification ORDER BY created_at, id",
        )?;
        for r in st.query_map([], |r| {
            Ok(Note {
                id: r.get(0)?,
                session: r.get(1)?,
                txn: r.get(2)?,
                source_txn: r.get(3)?,
                kind: r.get(4)?,
                severity: r.get(5)?,
                path: r.get(6)?,
                message: r.get(7)?,
                detail: r.get::<_, Option<String>>(8)?.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null),
                dedupe: r.get(9)?,
                created: r.get(10)?,
                delivered: r.get(11)?,
            })
        })? {
            notes.push(r?);
        }
        Ok(Store { name: name.to_string(), sessions, workspaces, txns, ix, notes })
    }

    /// The paths whose ignore status matters: the notifications' own, and what the isolation findings' calls touched
    /// in another workspace. To be asked of `git check-ignore` in the repository.
    pub fn candidate_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for n in &self.notes {
            if let Some(p) = &n.path {
                out.push(p.clone());
            }
            for c in n.detail["callIds"].as_array().into_iter().flatten().filter_map(Value::as_i64) {
                out.extend(self.ix.call_acc.get(&c).into_iter().flatten().map(|(p, _)| p.clone()));
            }
        }
        out.sort();
        out.dedup();
        out.retain(|p| !p.starts_with('/'));
        out
    }

    /// Active hours per session root: the time between its calls, a gap of more than `idle_ms` counted as `idle_ms`.
    pub fn active_hours(&self, idle_ms: i64) -> f64 {
        let mut ms = 0i64;
        for ts in self.ix.calls.values() {
            for w in ts.windows(2) {
                ms += (w[1] - w[0]).min(idle_ms);
            }
        }
        ms as f64 / 3_600_000.0
    }

    /// Today's interruptions: the distinct (session, call) deliveries that showed at least one notification.
    pub fn shown_messages(&self) -> usize {
        let mut seen = HashSet::new();
        for n in &self.notes {
            if n.delivered.is_some() && n.detail.get("superseded").is_none() {
                seen.insert((root(&n.session).to_string(), n.delivered));
            }
        }
        seen.len()
    }

    fn next_call(&self, session: &str, after: i64) -> Option<i64> {
        let ts = self.ix.calls.get(session)?;
        let i = ts.partition_point(|&t| t <= after);
        ts.get(i).copied()
    }

    fn accs(&self, session: &str, path: &str) -> &[Acc] {
        self.ix.acc.get(&(session.to_string(), path.to_string())).map_or(&[], Vec::as_slice)
    }

    /// Lines the session had written before `t`: the union of its written ranges per file (a write without lines, as
    /// a whole-file Write or a shell redirect, counts as `WHOLE_FILE_LINES`).
    fn work_lines(&self, session: &str, t: i64) -> i64 {
        const WHOLE_FILE_LINES: i64 = 20;
        let mut total = 0;
        for ((s, _), accs) in &self.ix.acc {
            if s != session {
                continue;
            }
            let mut ranges: Vec<(i64, i64)> = Vec::new();
            let mut whole = false;
            for a in accs.iter().filter(|a| a.write && a.ts <= t) {
                match a.lines {
                    Some(r) => ranges.push(r),
                    None => whole = true,
                }
            }
            total += union_len(&mut ranges);
            if whole && ranges.is_empty() {
                total += WHOLE_FILE_LINES;
            }
        }
        total
    }

    fn situation(&self, session: &str, t: i64, repo: Option<&str>) -> (String, bool, bool, String) {
        let s = self.sessions.get(session);
        let ws = s.and_then(|s| s.workspace.as_ref()).and_then(|w| self.workspaces.get(w));
        let main = match (ws, repo) {
            (Some(w), Some(r)) => w.locator.trim_end_matches('/') == r.trim_end_matches('/'),
            (Some(w), None) => w.origin == "seen" && w.name.is_none(),
            (None, _) => true,
        };
        let name = if main { "main".to_string() } else { ws.and_then(|w| w.name.clone()).unwrap_or_else(|| "?".into()) };
        let wid = s.and_then(|s| s.workspace.clone());
        let shared = wid.is_some()
            && self.sessions.iter().any(|(id, o)| {
                id != session && !id.contains('/') && o.workspace == wid && o.started <= t && o.last_seen >= t
            });
        (name, main, shared, ws.map(|w| w.origin.clone()).unwrap_or_default())
    }

    /// Recomputes the features of every notification. `ignored`: the paths git ignores (from `candidate_paths`);
    /// `repo`: the main checkout's path.
    /// `judge`: for a names finding (its path and detail), whether today's names rule still gives each of its
    /// reasons (`why`, in order), or None when it cannot tell.
    pub fn features(&self, ignored: &HashSet<String>, repo: Option<&str>, judge: Judge) -> Vec<Feat> {
        self.notes.iter().map(|n| self.feature(n, ignored, repo, judge)).collect()
    }

    fn feature(&self, n: &Note, ignored: &HashSet<String>, repo: Option<&str>, judge: Judge) -> Feat {
        let session = root(&n.session).to_string();
        let d = &n.detail;
        let msg = n.message.as_str();
        let origin_of = |k: &str| if k.starts_with("live:") { "live" } else if k.starts_with("check:") { "check" } else if k.starts_with("landed:") { "landed" } else if k.starts_with("auto:") { "auto" } else { "refresh" };
        let sub = match n.kind.as_str() {
            "refresh" => d["refresh"].as_str().unwrap_or("?").to_string(),
            "landing" => d["result"].as_str().unwrap_or("?").to_string(),
            "isolation_violation" => d["violation"].as_str().unwrap_or("?").to_string(),
            _ => origin_of(&n.dedupe).to_string(),
        };
        let path = n.path.clone().unwrap_or_default();

        // What the receiving work did with the lines the finding names, from the finding's own reasons (`why`).
        let accs = self.accs(&session, &path);
        let wrote_at = |p: &str, lines: Option<(i64, i64)>| {
            self.accs(&session, p).iter().any(|a| a.write && a.ts <= n.created && (lines.is_none() || a.lines.is_none() || overlaps(a.lines.unwrap(), lines.unwrap())))
        };
        let mask = if d["precision"] == "names" { judge(&path, d) } else { None };
        let (mut dep, mut dep_today, mut dep_near) = (Dep::None, Dep::None, Dep::None);
        for (i, w) in d["why"].as_array().into_iter().flatten().enumerate() {
            let p = w["path"].as_str().unwrap_or(&path);
            let lines = range(&w["lines"]);
            let this = match w["how"].as_str().unwrap_or("") {
                "wrote" => Dep::Wrote,
                "removes" => Dep::SymWritten,
                "uses" | "read-uses" if wrote_at(p, lines) => Dep::SymWritten,
                "uses" | "read-uses" => Dep::SymRead,
                "read" => Dep::Read,
                _ => Dep::None,
            };
            dep = dep.max(this);
            if mask.as_ref().is_none_or(|m| m.get(i).copied().unwrap_or(true)) {
                dep_today = dep_today.max(this);
                let far = w["word"].is_string() && !near(p, &path);
                dep_near = dep_near.max(if far && this > Dep::SymRead { Dep::SymRead } else { this });
            }
        }
        let names_dropped = mask.as_ref().is_some_and(|m| !m.is_empty() && m.iter().all(|k| !k));
        let (signal, exception, breaks, text_dep) = classify(&n.kind, &sub, &n.dedupe, msg, d);
        if dep == Dep::None {
            dep = text_dep;
        }
        if dep_today == Dep::None {
            dep_today = if names_dropped { Dep::None } else { dep };
        }
        if dep_near == Dep::None {
            dep_near = dep_today;
        }
        let mine = range(&d["mine"]).or_else(|| range(&d["lines"]));
        let theirs = range(&d["theirs"]).or_else(|| range(&d["otherLines"]));
        let overlap_lines = match (mine, theirs) {
            (Some(a), Some(b)) => inter(a, b).max(1),
            (None, Some(b)) => (b.1 - b.0 + 1).clamp(1, 50),
            _ => 1,
        };
        // A live stale read is high or medium when their change hits lines this work read, low when only the file is
        // known (mascc-stig-live live.rs); otherwise the finding's own ranges.
        let lines_hit = match (n.kind.as_str(), sub.as_str()) {
            ("stale_read", "live") => n.severity != "low",
            ("ww", _) | ("write_skew", _) | ("read_version_mismatch", _) => true,
            _ => matches!((mine, theirs), (Some(a), Some(b)) if overlaps(a, b)),
        };
        let mut exception = exception;
        // Exception 1: lines both works wrote (a live overlap whose reasons include the receiver's own write over theirs).
        if n.kind == "ww" && sub == "live" && dep >= Dep::Wrote && d["why"].as_array().into_iter().flatten().any(|w| w["how"] == "wrote") {
            exception = Some(1);
        }
        let lands = self.ix.lands.contains(&session);
        if exception == Some(4) && !lands {
            exception = None;
        }

        let read_at = if dep.read_based() { accs.iter().filter(|a| !a.write && a.ts <= n.created).map(|a| a.ts).max() } else { None };
        let (worker, main_checkout, shared, origin) = self.situation(&n.session, n.created, repo);

        // When the agent acted on it, or its cause went away: a re-read (read-based) or write of the path, a sync, the
        // source work's end.
        let src = n.source_txn.and_then(|t| self.txns.get(&t));
        let src_end = src.and_then(|t| t.ended.map(|e| (e, t.status.clone())));
        // A sync notice is written just before its own refresh event: only a later sync answers it.
        let sync_from = if n.kind == "refresh" { n.created + 60_000 } else { n.created };
        let refreshed_after = |t0: i64| n.txn.and_then(|t| self.ix.refreshes.get(&t)).and_then(|v| v.iter().copied().find(|&r| r > t0));
        let mut acted: Vec<i64> = Vec::new();
        if signal == "overlap" && !path.is_empty() {
            if let Some(a) = accs.iter().find(|a| a.ts > n.created && (a.write || dep.read_based())) {
                acted.push(a.ts);
            }
        }
        if matches!(signal, "drift" | "conflicts") || src_end.as_ref().is_some_and(|(_, s)| s != "aborted") {
            acted.extend(refreshed_after(sync_from));
        }
        if let Some((e, s)) = &src_end {
            if s == "aborted" || dep.read_based() {
                acted.push(*e);
            }
        }
        let acted_at = acted.into_iter().filter(|&t| t > n.created).min();

        let moot_by = |t: Option<i64>| -> Option<String> {
            let Some(t) = t else { return Some("no_next_call".into()) };
            if d.get("superseded").is_some() {
                return Some(format!("answered ({})", d["superseded"].as_str().unwrap_or("?")));
            }
            if let Some((e, s)) = &src_end {
                if *e <= t && (s == "aborted" || (signal == "overlap" && dep.read_based())) {
                    return Some(format!("source {s}"));
                }
            }
            if dep.read_based() && signal == "overlap" && accs.iter().any(|a| !a.write && a.ts > n.created && a.ts < t) {
                return Some("reread".into());
            }
            if n.kind == "landing" {
                if let Some(e) = n.txn.and_then(|x| self.txns.get(&x)).and_then(|x| x.ended) {
                    if e <= t {
                        return Some("work ended".into());
                    }
                }
            }
            if matches!(signal, "drift") && refreshed_after(sync_from).is_some_and(|r| r <= t) {
                return Some("synced".into());
            }
            None
        };
        let moot = moot_by(self.next_call(&session, n.created));
        let moot_at_delivery = moot_by(n.delivered);

        let mut never = Vec::new();
        if n.kind == "isolation_violation" && sub == "cross_workspace" {
            never.push(Never::CrossWorkspace);
        }
        let touched: Vec<(String, Option<String>)> = d["callIds"].as_array().into_iter().flatten().filter_map(Value::as_i64).flat_map(|c| self.ix.call_acc.get(&c).cloned().unwrap_or_default()).collect();
        let my_ws = self.sessions.get(&n.session).and_then(|s| s.workspace.clone());
        let others: Vec<&String> = touched.iter().filter(|(_, w)| w.is_some() && *w != my_ws).map(|(p, _)| p).collect();
        // An isolation finding is about what its calls touched in the other workspace; any other, about its path.
        let paths: Vec<&String> = if n.kind == "isolation_violation" && !others.is_empty() { others } else if !path.is_empty() { vec![&path] } else { vec![] };
        if !paths.is_empty() && paths.iter().all(|p| ignored.contains(p.as_str())) {
            never.push(Never::Ignored);
        }
        if (n.kind == "landing" && !lands) || (main_checkout && signal == "overlap" && dep <= Dep::SymRead) {
            never.push(Never::Role);
        }
        if moot.is_some() {
            never.push(Never::Moot);
        }
        let calls: Vec<i64> = d["callIds"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
        if names_dropped {
            never.push(Never::NamesDropped);
        }
        if n.kind == "isolation_violation" && !calls.is_empty() && calls.iter().all(|c| self.ix.call_session.get(c).is_some_and(|s| *s != session)) {
            never.push(Never::NotMine);
        }

        let (conflicts, behind) = n
            .txn
            .and_then(|t| self.ix.states.get(&t))
            .and_then(|v| v.iter().rev().find(|(ts, _, _)| *ts <= n.created))
            .map_or((0, 0), |&(_, u, b)| (u, b));
        Feat {
            key: format!("{}:{}", self.name, n.id),
            kind: n.kind.clone(),
            sub,
            severity: n.severity.clone(),
            work: n.txn.map_or_else(|| session.clone(), |t| format!("txn{t}")),
            session,
            worker,
            created: n.created,
            delivered: n.delivered,
            shown: n.delivered.is_some() && d.get("superseded").is_none(),
            signal,
            exception,
            never,
            dep,
            dep_today,
            dep_near,
            overlap_lines,
            lines_hit,
            work_lines: self.work_lines(root(&n.session), n.created),
            conflicts,
            behind,
            breaks,
            read_at,
            moot,
            moot_at_delivery,
            acted_at,
            main_checkout,
            shared,
            origin,
            lands,
        }
    }
}

impl Store {
    /// A stored notification as stig's runtime reads it (for `mascc_stig_live::tiers`).
    pub fn row(n: &Note) -> mascc_stig_core::NotificationRow {
        mascc_stig_core::NotificationRow {
            id: n.id,
            recipient_session: n.session.clone(),
            recipient_txn: n.txn,
            source_session: None,
            source_txn: n.source_txn,
            source_call: None,
            kind: n.kind.clone(),
            severity: n.severity.clone(),
            path: n.path.clone(),
            message: n.message.clone(),
            detail_json: (!n.detail.is_null()).then(|| n.detail.to_string()),
            dedupe_key: n.dedupe.clone(),
            coalesce_key: None,
            created_at: n.created,
            delivered_at: None,
            delivered_call: None,
            created_rev: None,
            delivered_rev: None,
            hook_ms: None,
        }
    }

    /// The session's next call after `t`, and its next natural break (a commit or test run; else its last call).
    pub fn next_call_and_break(&self, session: &str, t: i64) -> (Option<i64>, Option<i64>) {
        let s = root(session);
        let next_break = self.ix.breaks.get(s).and_then(|v| v.iter().copied().find(|&b| b > t)).or_else(|| self.ix.calls.get(s).and_then(|v| v.last().copied()).filter(|&l| l > t));
        (self.next_call(s, t), next_break)
    }

    /// What `mascc_stig_live::tiers` needs of the store for notification `n`, as it stood at `at` (its delivery). `told`:
    /// the session was told before that another agent is in its checkout.
    pub fn tier_facts(&self, n: &Note, at: i64, told: bool) -> mascc_stig_live::tiers::Facts {
        let session = root(&n.session).to_string();
        let src = n.source_txn.and_then(|t| self.txns.get(&t));
        let source_status = src.map(|t| match t.ended {
            Some(e) if e <= at => t.status.clone(),
            _ => "open".to_string(),
        });
        let rws = n.txn.and_then(|t| self.txns.get(&t)).and_then(|t| t.workspace.clone());
        let same_checkout = src.is_some_and(|s| s.workspace.is_some() && s.workspace == rws);
        let reread = n.path.as_deref().is_some_and(|p| self.accs(&session, p).iter().any(|a| !a.write && a.ts > n.created && a.ts < at));
        // The reader's newest access of the file before the warning was queued, long before it (warn.reads_fade_after).
        let last = n.path.as_deref().and_then(|p| self.accs(&session, p).iter().filter(|a| a.ts <= n.created).map(|a| a.ts).max());
        let faded = last.is_some_and(|t| n.created - t > mascc_stig_core::policy::DEFAULT_READS_FADE_AFTER_MS);
        mascc_stig_live::tiers::Facts { lands: self.ix.lands.contains(&session) || self.ix.lands.is_empty(), shared_told: told, source_status, same_checkout, reread,
            // A replay has the store, not the works' files: it can't tell a copy equal to the target.
            no_change: false, liveness: None, faded }
    }
}

/// See `Store::features`.
pub type Judge<'a> = &'a dyn Fn(&str, &Value) -> Option<Vec<bool>>;

/// The signal, exception (2, 3 or 4: exception 1 needs the finding's reasons), breaking count, and the dependence the
/// text alone shows, from a finding's kind and words. Shared by stored notifications and golden-trace warnings.
pub fn classify(kind: &str, sub: &str, dedupe: &str, msg: &str, d: &Value) -> (&'static str, Option<u8>, i64, Dep) {
    let count = Regex::new(r"has (\d+) (?:references|calls|call)").unwrap().captures(msg).and_then(|c| c[1].parse::<i64>().ok()).unwrap_or(1);
    let outgoing = dedupe.contains("outgoing") || msg.contains("you changed") || msg.contains("your change breaks") || msg.contains("that your change breaks") || msg.contains("your change to");
    let calls_it = msg.contains("You call") || msg.contains("your calls") || msg.contains("Your calls") || msg.contains("Your code still uses");
    let sig = msg.contains("signature") || msg.contains("changed what") || msg.contains("the parameters of");
    match kind {
        "read_version_mismatch" => ("breaks", Some(2), count, Dep::SymWritten),
        "write_skew" if outgoing => ("breaks", None, count, Dep::SymWritten),
        "write_skew" => ("breaks", Some(2), count, Dep::SymWritten),
        "refresh" => match sub {
            "not_clean" => ("conflicts", Some(3), 1, Dep::Wrote),
            _ if calls_it => ("drift", Some(2), 1, Dep::SymWritten),
            "refreshed" if msg.contains("again before you edit") || d["adapt"].as_array().is_some_and(|a| !a.is_empty()) => ("drift", None, 1, Dep::Read),
            "refreshed" => ("drift", None, 0, Dep::None),
            _ => ("drift", None, 1, Dep::None),
        },
        "landing" if sub == "rejected" => ("landing", Some(4), 1, Dep::None),
        "landing" => ("landing", None, 0, Dep::None),
        "isolation_violation" => ("access", None, 0, Dep::Read),
        "phantom" => ("overlap", None, 1, Dep::Read),
        "stale_read" if sub == "landed" => ("drift", None, 1, Dep::None),
        "stale_read" => {
            let dep = if calls_it { Dep::SymWritten } else if msg.contains("You read ") { Dep::SymRead } else { Dep::Read };
            ("overlap", if calls_it && sig { Some(2) } else { None }, 1, dep)
        }
        // A landed change over lines this work changed: it can no longer land as it is.
        "ww" if sub == "check" && msg.contains("overlapping your change") => ("conflicts", Some(3), 1, Dep::Wrote),
        "ww" => ("overlap", None, 1, Dep::Wrote),
        _ => ("overlap", None, 1, Dep::Read),
    }
}

/// The package a path is in (`crates/x`, `sdk/x`, `packages/x`, else its top directory) and its language (extension).
fn package(p: &str) -> (String, &str) {
    let parts: Vec<&str> = p.split('/').collect();
    let pkg = match parts.as_slice() {
        [top @ ("crates" | "sdk" | "packages" | "apps"), name, _, ..] => format!("{top}/{name}"),
        [top, _, ..] => top.to_string(),
        _ => String::new(),
    };
    let ext = p.rsplit_once('.').map_or("", |(_, e)| e);
    let lang = match ext {
        "ts" | "tsx" | "js" | "mjs" | "cjs" | "jsx" => "js",
        e => e,
    };
    (pkg, lang)
}

/// Two paths in the same package and language.
pub fn near(a: &str, b: &str) -> bool {
    package(a) == package(b)
}

fn range(v: &Value) -> Option<(i64, i64)> {
    let a = v.as_array()?;
    let s = a.first()?.as_i64()?;
    let e = a.get(1).and_then(Value::as_i64).unwrap_or(s);
    Some((s, e.max(s)))
}

fn overlaps(a: (i64, i64), b: (i64, i64)) -> bool {
    a.0 <= b.1 && b.0 <= a.1
}

fn inter(a: (i64, i64), b: (i64, i64)) -> i64 {
    (a.1.min(b.1) - a.0.max(b.0) + 1).max(0)
}

fn union_len(r: &mut [(i64, i64)]) -> i64 {
    r.sort();
    let (mut total, mut cur): (i64, Option<(i64, i64)>) = (0, None);
    for &(s, e) in r.iter() {
        cur = match cur {
            Some((cs, ce)) if s <= ce + 1 => Some((cs, ce.max(e))),
            Some((cs, ce)) => {
                total += ce - cs + 1;
                Some((s, e))
            }
            None => Some((s, e)),
        };
    }
    total + cur.map_or(0, |(s, e)| e - s + 1)
}

// ---------------------------------------------------------------------------------------------------------------
// The score

/// Signal weights. An overlap weighs `dep weight × (overlap / (overlap + work lines))^alpha`; a break `breaks × (1 +
/// ln(call sites))`; drift and conflicts are counted per work from its state (commits behind, fits units), only what
/// grew since the work was last told.
#[derive(Clone, Debug, Serialize)]
pub struct Weights {
    pub sym_written: f64,
    pub wrote: f64,
    pub sym_read: f64,
    pub read: f64,
    pub breaks: f64,
    /// A sync notice or announcement (per notice), and per commit behind.
    pub drift: f64,
    pub drift_commit: f64,
    /// Per fits unit.
    pub conflict: f64,
    /// An access outside the workspace (when the cross-workspace rule is off).
    pub access: f64,
    /// Factor on a read-based overlap known only per file (their change does not hit lines this work read).
    pub file_only: f64,
}

impl Default for Weights {
    fn default() -> Self {
        Weights { sym_written: 1.0, wrote: 0.6, sym_read: 0.25, read: 0.15, breaks: 1.0, drift: 0.2, drift_commit: 0.0, conflict: 0.5, access: 0.15, file_only: 0.5 }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Params {
    pub threshold: f64,
    pub w: Weights,
    /// How strongly the work's own size discounts an overlap (0: not at all).
    pub alpha: f64,
    /// Half-life of a read-based signal, from the read it rests on (None: no decay).
    pub half_life_ms: Option<f64>,
    /// Exceptions 1–4 on.
    pub exceptions: [bool; 4],
    /// The never rules on (NEVERS order).
    pub nevers: [bool; 6],
    /// Weigh name reasons by `dep_near` (with today's names rule on).
    pub near_names: bool,
    /// The least a pending signal must weigh to be carried by a crossing's message (lighter ones stay for the digest).
    pub carry_min: f64,
}

impl Default for Params {
    fn default() -> Self {
        Params { threshold: 1.0, w: Weights::default(), alpha: 0.0, half_life_ms: Some(30.0 * 60_000.0), exceptions: [true; 4], nevers: [true; 6], near_names: true, carry_min: 0.0 }
    }
}

impl Params {
    pub fn never_on(&self, n: Never) -> bool {
        self.nevers[NEVERS.iter().position(|&x| x == n).unwrap()]
    }
}

/// What one notification adds to its work's pressure at `now`, before the work-level drift and conflicts.
pub fn weight(f: &Feat, p: &Params, now: i64) -> f64 {
    let w = &p.w;
    let dep = match (p.never_on(Never::NamesDropped), p.near_names) {
        (true, true) => f.dep_near,
        (true, false) => f.dep_today,
        _ => f.dep,
    };
    let base = match f.signal {
        "overlap" => {
            let dw = match dep {
                Dep::SymWritten => w.sym_written,
                Dep::Wrote => w.wrote,
                Dep::SymRead => w.sym_read,
                Dep::Read | Dep::None => w.read,
            };
            let ov = f.overlap_lines.max(1) as f64;
            let file = if dep.read_based() && !f.lines_hit { w.file_only } else { 1.0 };
            dw * file * (ov / (ov + f.work_lines.max(0) as f64)).powf(p.alpha)
        }
        "breaks" => w.breaks * (1.0 + (f.breaks.max(1) as f64).ln()),
        "drift" => {
            if dep >= Dep::SymWritten {
                w.sym_written
            } else if f.breaks == 0 {
                0.0
            } else {
                w.drift.max(if dep.read_based() { w.read } else { 0.0 })
            }
        }
        "conflicts" => w.conflict * f.breaks.max(1) as f64,
        "landing" => if f.exception.is_some() { w.breaks } else { 0.0 },
        "access" => w.access,
        _ => 0.0,
    };
    let decay = match (p.half_life_ms, dep.read_based() && f.signal != "breaks") {
        (Some(h), true) => {
            let at = f.read_at.unwrap_or(f.created);
            0.5f64.powf((now - at).max(0) as f64 / h)
        }
        _ => 1.0,
    };
    base * decay
}

/// The result of a replay.
#[derive(Default, Debug)]
pub struct Replay {
    pub outcome: HashMap<String, Outcome>,
    /// Messages per session (crossings and exceptions).
    pub messages: BTreeMap<String, usize>,
}

/// Runs the score over the features, per work in time order.
pub fn replay(feats: &[Feat], p: &Params) -> Replay {
    let mut by: BTreeMap<(String, String), Vec<&Feat>> = BTreeMap::new();
    for f in feats {
        by.entry((f.session.clone(), f.work.clone())).or_default().push(f);
    }
    let mut out = Replay::default();
    for ((session, _), mut fs) in by {
        fs.sort_by_key(|f| f.created);
        let mut active: Vec<&Feat> = Vec::new();
        let (mut told_c, mut told_b) = (0i64, 0i64);
        for f in fs {
            if f.never.iter().any(|&n| p.never_on(n)) {
                out.outcome.insert(f.key.clone(), Outcome::Record);
                continue;
            }
            let now = f.created;
            active.retain(|a| a.acted_at.is_none_or(|t| t > now));
            let exception = f.exception.is_some_and(|e| p.exceptions[(e - 1) as usize]);
            let pressure = if exception {
                f64::INFINITY
            } else {
                weight(f, p, now)
                    + active.iter().map(|a| weight(a, p, now)).sum::<f64>()
                    + p.w.conflict * (f.conflicts - told_c).max(0) as f64
                    + p.w.drift_commit * (f.behind - told_b).max(0) as f64
            };
            if pressure >= p.threshold {
                out.outcome.insert(f.key.clone(), Outcome::Interrupt);
                for a in active.drain(..) {
                    if weight(a, p, now) >= p.carry_min {
                        out.outcome.insert(a.key.clone(), Outcome::Late);
                    }
                }
                told_c = told_c.max(f.conflicts);
                told_b = told_b.max(f.behind);
                *out.messages.entry(session.clone()).or_default() += 1;
            } else {
                out.outcome.insert(f.key.clone(), Outcome::Digest);
                active.push(f);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// Golden traces

/// The warnings a golden trace's hook outputs show, as features (one work per workspace; no store, so no work size,
/// re-reads or moot checks).
pub fn trace_features(name: &str, trace: &Value) -> Vec<Feat> {
    let item = Regex::new(r"(?m)^- \[(high|medium|low)\] ").unwrap();
    let tag = Regex::new(r"\[([a-z_]+)\]\s*$").unwrap();
    let mut out = Vec::new();
    for e in trace["events"].as_array().into_iter().flatten() {
        let Some(stdout) = e["stdout"].as_str() else { continue };
        let Ok(v) = serde_json::from_str::<Value>(stdout) else { continue };
        let Some(ctx) = v["hookSpecificOutput"]["additionalContext"].as_str() else { continue };
        let cwd = e["cwd"].as_str().unwrap_or("?").to_string();
        let t = e["t"].as_i64().unwrap_or(0);
        let starts: Vec<(usize, String)> = item.captures_iter(ctx).map(|c| (c.get(0).unwrap().start(), c[1].to_string())).collect();
        for (i, (s, sev)) in starts.iter().enumerate() {
            let end = starts.get(i + 1).map_or(ctx.len(), |x| x.0);
            let text = &ctx[*s..end];
            let first = text.lines().next().unwrap_or("");
            let kind = tag.captures(first).map(|c| c[1].to_string()).unwrap_or_else(|| if text.contains("mascc merged main") || text.contains("couldn't merge main") { "refresh".into() } else { "?".into() });
            let landed = text.contains("Their work: landed") || first.contains("main has") || first.contains("main changed");
            let sub = match kind.as_str() {
                "refresh" if text.contains("couldn't merge") => "not_clean",
                "refresh" => "refreshed",
                _ if landed => "check",
                _ => "live",
            };
            let (signal, mut exception, breaks, mut dep) = classify(&kind, sub, if landed { "check:" } else { "live:" }, first, &Value::Null);
            if kind == "ww" || kind == "stale_read" {
                if first.contains("you changed L") || first.contains("You are also changing") || first.contains("that you also changed") || first.contains("which you are also changing") || first.contains("overlapping your change") {
                    dep = dep.max(Dep::Wrote);
                }
                if kind == "ww" && sub == "live" && (first.contains("you changed L") || first.contains("You are also changing")) {
                    exception = Some(1);
                }
            }
            // The landing check would reject the work for it (`landing.reads: snapshot`, a landed break): exception 3.
            if exception.is_none() && text.contains("Your landing would be rejected") {
                exception = Some(3);
            }
            out.push(Feat {
                key: format!("{name}:{}.{i}", e["seq"]),
                kind: kind.clone(),
                sub: sub.into(),
                severity: sev.clone(),
                session: cwd.clone(),
                work: cwd.clone(),
                worker: cwd.rsplit('/').next().unwrap_or("?").into(),
                created: t,
                delivered: Some(t),
                shown: true,
                signal,
                exception,
                never: vec![],
                dep,
                dep_today: dep,
                dep_near: dep,
                overlap_lines: 1,
                lines_hit: true,
                work_lines: 0,
                conflicts: 0,
                behind: 0,
                breaks,
                read_at: None,
                moot: None,
                moot_at_delivery: None,
                acted_at: None,
                main_checkout: false,
                shared: false,
                origin: "trace".into(),
                lands: true,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn feat(key: &str, at: i64, signal: &'static str, dep: Dep) -> Feat {
        Feat {
            key: key.into(),
            kind: "stale_read".into(),
            sub: "live".into(),
            severity: "medium".into(),
            session: "s".into(),
            work: "txn1".into(),
            worker: "w".into(),
            created: at,
            delivered: Some(at),
            shown: true,
            signal,
            exception: None,
            never: vec![],
            dep,
            dep_today: dep,
            dep_near: dep,
            overlap_lines: 1,
            lines_hit: true,
            work_lines: 0,
            conflicts: 0,
            behind: 0,
            breaks: 1,
            read_at: None,
            moot: None,
            moot_at_delivery: None,
            acted_at: None,
            main_checkout: false,
            shared: false,
            origin: "mascc".into(),
            lands: false,
        }
    }

    #[test]
    fn pressure_accumulates_crosses_once_and_resets() {
        let p = Params { threshold: 0.4, half_life_ms: None, ..Params::default() };
        // Three reads at 0.15 each: the third crosses (0.45) and takes the first two with it; the fourth starts again.
        let fs: Vec<Feat> = (0..4).map(|i| feat(&format!("k{i}"), i * 1000, "overlap", Dep::Read)).collect();
        let r = replay(&fs, &p);
        assert_eq!(r.outcome["k0"], Outcome::Late);
        assert_eq!(r.outcome["k1"], Outcome::Late);
        assert_eq!(r.outcome["k2"], Outcome::Interrupt);
        assert_eq!(r.outcome["k3"], Outcome::Digest);
        assert_eq!(r.messages["s"], 1);
        // Carrying only signals of 0.2 and more: the two earlier reads stay for the digest.
        let r = replay(&fs, &Params { carry_min: 0.2, ..p });
        assert_eq!((r.outcome["k0"], r.outcome["k2"]), (Outcome::Digest, Outcome::Interrupt));
    }

    #[test]
    fn exceptions_interrupt_and_nevers_record_whatever_the_threshold() {
        let p = Params { threshold: 100.0, ..Params::default() };
        let mut a = feat("a", 0, "breaks", Dep::SymWritten);
        a.exception = Some(2);
        let mut b = feat("b", 1, "access", Dep::Read);
        b.never = vec![Never::CrossWorkspace];
        let r = replay(&[a.clone(), b.clone()], &p);
        assert_eq!(r.outcome["a"], Outcome::Interrupt);
        assert_eq!(r.outcome["b"], Outcome::Record);
        // With the exception and the rule off, both are scored: neither reaches 100.
        let off = Params { threshold: 100.0, exceptions: [true, false, true, true], nevers: [false, true, true, true, true, true], ..Params::default() };
        let r = replay(&[a, b], &off);
        assert_eq!(r.outcome["a"], Outcome::Digest);
        assert_eq!(r.outcome["b"], Outcome::Digest);
    }

    #[test]
    fn reads_decay_and_acted_on_signals_stop_counting() {
        let p = Params { threshold: 0.4, half_life_ms: Some(1000.0), ..Params::default() };
        let mut fs: Vec<Feat> = (0..3).map(|i| feat(&format!("k{i}"), i * 10_000, "overlap", Dep::Read)).collect();
        // Ten half-lives apart: the old reads weigh nothing, nothing crosses.
        let r = replay(&fs, &p);
        assert!(fs.iter().all(|f| r.outcome[&f.key] == Outcome::Digest));
        // Without decay, the first re-read (acted on) before the third: two left, 0.30, no crossing.
        let p = Params { threshold: 0.4, half_life_ms: None, ..Params::default() };
        fs[0].acted_at = Some(15_000);
        let r = replay(&fs, &p);
        assert_eq!(r.outcome["k2"], Outcome::Digest);
    }

    #[test]
    fn size_discounts_overlap() {
        let mut f = feat("k", 0, "overlap", Dep::SymWritten);
        f.overlap_lines = 3;
        f.work_lines = 497;
        let small = Feat { work_lines: 7, ..f.clone() };
        let p = Params { alpha: 1.0, ..Params::default() };
        assert!(weight(&f, &p, 0) < weight(&small, &p, 0));
        assert!((weight(&small, &p, 0) - 0.3).abs() < 1e-9);
        assert!((weight(&f, &Params::default(), 0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn names_across_packages_are_far() {
        assert!(near("crates/a/src/x.rs", "crates/a/tests/y.rs"));
        assert!(!near("crates/a/src/x.rs", "crates/b/src/x.rs"));
        assert!(!near("sdk/typescript/src/a.ts", "sdk/typescript/src/a.py"));
        assert!(near("sdk/typescript/src/a.ts", "sdk/typescript/test/b.js"));
        assert!(near("README.md", "CHANGES.md"));
    }

    #[test]
    fn classify_by_kind_and_words() {
        let n = Value::Null;
        assert_eq!(classify("read_version_mismatch", "check", "check:", "x", &n).1, Some(2));
        assert_eq!(classify("write_skew", "check", "check:write_skew:", "main changed the signature of f, which your change uses", &n).1, Some(2));
        let out = classify("write_skew", "check", "check:write_skew_outgoing:", "main has 14 references to `x` that your change breaks", &n);
        assert_eq!((out.0, out.1, out.2), ("breaks", None, 14));
        assert_eq!(classify("refresh", "not_clean", "refresh:", "couldn't merge", &n).1, Some(3));
        assert_eq!(classify("ww", "check", "check:ww:", "main changed L3 of a (1) after your snapshot, overlapping your change to L3", &n).1, Some(3));
        assert_eq!(classify("refresh", "refreshed", "refresh:", "Nothing you wrote depends on what it changed.", &n).2, 0);
        assert_eq!(classify("landing", "rejected", "auto:", "Not ready", &n).1, Some(4));
    }

    #[test]
    fn trace_warnings_are_read_from_hook_output() {
        let ctx = "[mascc] Warnings about parallel work in this repository:\n- [high] pkg/geo.py: agent b changed the signature of area in their uncommitted work. You call area in pkg/report.py lines 5–9; account for it. [stale_read]\n  Their work: uncommitted.\n- [high] pkg/m1.py: agent b is also changing L4 (you changed L4) in their uncommitted work. [ww]\n- [medium] pkg/m1.py: agent b has uncommitted changes to L4, lines you just read. [stale_read]\n";
        let out = json!({"hookSpecificOutput": {"additionalContext": ctx}}).to_string();
        let t = json!({"events": [{"seq": 3, "t": 10, "cwd": "<ROOT>/wt-a", "stdout": out}]});
        let fs = trace_features("t", &t);
        assert_eq!(fs.len(), 3);
        assert_eq!((fs[0].exception, fs[0].dep), (Some(2), Dep::SymWritten));
        assert_eq!((fs[1].exception, fs[1].dep), (Some(1), Dep::Wrote));
        assert_eq!((fs[2].exception, fs[2].dep), (None, Dep::Read));
    }

    /// A store with the columns the replay reads: a worker that read lines another work then changed, re-read them
    /// at its next call (moot by the real delivery, later), and a coordinator in the main checkout told of a read of a worktree's ignored file.
    #[test]
    fn features_from_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE session (id TEXT, workspace_id TEXT, started_at INTEGER, last_seen_at INTEGER);
             CREATE TABLE workspace (id TEXT, name TEXT, origin TEXT, locator TEXT);
             CREATE TABLE txn (id INTEGER, status TEXT, ended_at INTEGER, workspace_id TEXT);
             CREATE TABLE call (id INTEGER, session_id TEXT, ts_pre INTEGER, tool_name TEXT, input_json TEXT);
             CREATE TABLE resource (id INTEGER, kind TEXT, path TEXT);
             CREATE TABLE access (id INTEGER, call_id INTEGER, resource_id INTEGER, mode TEXT, line_start INTEGER, line_end INTEGER, workspace_id TEXT);
             CREATE TABLE txn_event (txn_id INTEGER, kind TEXT, ts INTEGER, detail_json TEXT);
             CREATE TABLE notification (id INTEGER, recipient_session TEXT, recipient_txn INTEGER, source_txn INTEGER, kind TEXT, severity TEXT,
               path TEXT, message TEXT, detail_json TEXT, dedupe_key TEXT, created_at INTEGER, delivered_at INTEGER);
             INSERT INTO session VALUES ('w', 'ws-w', 0, 100), ('c', 'ws-main', 0, 100);
             INSERT INTO workspace VALUES ('ws-w', 'worker', 'mascc', '/r.worktrees/worker'), ('ws-main', NULL, 'seen', '/r');
             INSERT INTO txn VALUES (1, 'open', NULL, 'ws-w'), (2, 'open', NULL, 'ws-main'), (3, 'committed', 90, 'ws-x');
             INSERT INTO resource VALUES (1, 'file', 'a.rs'), (2, 'file', 'target/x');
             INSERT INTO call VALUES (1, 'w', 10, 'Bash', '{\"command\":\"cat a.rs\"}'), (2, 'w', 30, 'Bash', '{\"command\":\"cat a.rs\"}'),
               (3, 'c', 15, 'Bash', '{\"command\":\"cat target/x\"}'), (4, 'c', 40, 'Bash', '{\"command\":\"mascc land\"}');
             INSERT INTO access VALUES (1, 1, 1, 'read', 1, 50, 'ws-w'), (2, 2, 1, 'read', 1, 50, 'ws-w'), (3, 3, 2, 'read', NULL, NULL, 'ws-w');
             INSERT INTO txn_event VALUES (1, 'state', 5, '{\"fits\":{\"clean\":false,\"units\":[{},{}]},\"behind\":{\"count\":3}}');",
        )
        .unwrap();
        let why = json!({"mine": [1, 50], "theirs": [10, 12], "why": [{"path": "a.rs", "lines": [1, 50], "how": "read"}]}).to_string();
        let iso = json!({"violation": "cross_workspace", "callIds": [3]}).to_string();
        c.execute("INSERT INTO notification VALUES (1, 'w', 1, 3, 'stale_read', 'medium', 'a.rs', 'm', ?1, 'live:stale_read:w', 20, 35)", [&why]).unwrap();
        c.execute("INSERT INTO notification VALUES (2, 'c', 2, NULL, 'isolation_violation', 'medium', NULL, 'm', ?1, 'check:isolation_violation', 16, 40)", [&iso]).unwrap();
        drop(c);
        let s = Store::load("t", &db).unwrap();
        assert_eq!(s.candidate_paths(), vec!["a.rs".to_string(), "target/x".to_string()]);
        let ignored: HashSet<String> = ["target/x".to_string()].into();
        let fs = s.features(&ignored, Some("/r"), &|_: &str, _: &Value| None);
        let by = |k: &str| fs.iter().find(|f| f.key == k).unwrap();
        let (a, b) = (by("t:1"), by("t:2"));
        assert_eq!((a.dep, a.overlap_lines, a.conflicts, a.behind), (Dep::Read, 3, 2, 3));
        assert_eq!(a.read_at, Some(10));
        // The re-read is the next call itself (its hook delivers first): moot only for the real, later delivery.
        assert_eq!(a.moot, None);
        assert_eq!(a.moot_at_delivery.as_deref(), Some("reread"));
        assert_eq!(a.acted_at, Some(30));
        assert!(!a.main_checkout && !a.lands && a.worker == "worker");
        assert!(b.main_checkout && b.lands && b.worker == "main");
        assert!(b.never.contains(&Never::CrossWorkspace) && b.never.contains(&Never::Ignored));
        assert!(!b.never.contains(&Never::NotMine));
        assert!((s.active_hours(15 * 60_000) - (20.0 + 25.0) / 3_600_000.0).abs() < 1e-12);
    }
}
