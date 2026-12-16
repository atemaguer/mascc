//! mascc status: who is working where, what landed, what is waiting to land and why; with
//! --verbose also the store, totals, raw capture, every hook file, errors.log.

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::context::{cwd, find_repo, read_head, resolve_context, RepoContext};
use crate::format::*;
use crate::git::{commits_between, rev_parse};
use mascc_stig_core::agent::agent_label;
use mascc_stig_core::json::pretty;
use mascc_stig_core::policy::{load_policy, Policy};
use mascc_stig_core::types::{HOOK_MARKER, META_RAW_CAPTURE};
use mascc_stig_core::workspace::ATTACHED;
use mascc_stig_store::lease::{expire_leases, lease_of};
use mascc_stig_store::{SqliteStore, Store, CALL_AT, SESSION_AT};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const USAGE: &str = include_str!("../../help/status.txt");
/// A session not seen for this long, and never ended, is not working in its checkout any more (src/shared.ts).
const OPEN_MS: i64 = 2 * 60 * 60 * 1000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

struct Wt {
    root: String,
    branch: Option<String>,
    head: Option<String>,
    current: bool,
    sessions: i64,
    calls: i64,
    last_activity: Option<i64>,
}

#[derive(Clone)]
struct SessionView {
    id: String,
    name: String,
    agent: String,
    subagents: i64,
    idle: bool,
    last_seen_at: Option<i64>,
}

struct WorkingView {
    workspace_root: String,
    /// An attached workspace's labels: it is named so, not by its directory and branch.
    attached: Option<String>,
    branch: Option<String>,
    sessions: Vec<SessionView>,
    shared: bool,
}

struct HookFile {
    agent: &'static str,
    scope: &'static str,
    path: String,
    workspace_root: Option<String>,
    exists: bool,
    events: Vec<String>,
    error: Option<String>,
}

/// Events in a settings file whose hook commands start with HOOK_MARKER.
fn scan_settings_file(file: &Path) -> (bool, Vec<String>, Option<String>) {
    let Ok(text) = std::fs::read(file) else { return (false, vec![], None) };
    let text = String::from_utf8_lossy(&text);
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => return (true, vec![], Some(format!("invalid JSON: {e}"))),
    };
    let mut events = vec![];
    if let Some(Value::Object(hooks)) = v.get("hooks") {
        for (event, groups) in hooks {
            if has_marker(groups) {
                events.push(event.clone());
            }
        }
    }
    (true, events, None)
}

fn has_marker(x: &Value) -> bool {
    match x {
        Value::Array(a) => a.iter().any(has_marker),
        Value::Object(o) => {
            if let Some(Value::String(c)) = o.get("command") {
                if c.trim_start().starts_with(HOOK_MARKER) {
                    return true;
                }
            }
            o.values().any(|v| (v.is_object() || v.is_array()) && has_marker(v))
        }
        _ => false,
    }
}

fn file_size(p: &Path) -> Option<i64> {
    std::fs::metadata(p).ok().map(|m| m.len() as i64)
}

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn alive(pid: i64) -> bool {
    // SAFETY: kill(2) with signal 0 only checks whether the process exists; no signal is sent.
    let r = unsafe { kill(pid as i32, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
}

/// Is a background runner working on this transaction (its lock file names a live pid)?
fn runner_running(ctx: &RepoContext, txn: i64) -> bool {
    let Ok(text) = std::fs::read_to_string(ctx.data_dir.join("auto").join(format!("txn-{txn}.lock"))) else { return false };
    match js_to_number(&text) {
        Some(n) if n.fract() == 0.0 && n > 0.0 && n < i32::MAX as f64 => alive(n as i64),
        _ => false,
    }
}

/// The last probe or background landing of a transaction (`ready` / `auto` events), its detail with kind and ts. An
/// event whose detail can't be read is skipped (the one before it counts) and logged to errors.log when `log` names
/// the state directory: one bad row must not turn the whole report into `db.error` (as src/autoland-event.ts).
fn last_auto(db: &SqliteStore, txn: i64, log: Option<&Path>) -> crate::Result<Option<Map<String, Value>>> {
    let mut st = db.conn().prepare("SELECT id, kind, ts, detail_json FROM txn_event WHERE txn_id = ? AND kind IN ('ready', 'auto') ORDER BY id DESC")?;
    let rows = st.query_map([txn], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?)))?;
    for row in rows {
        let (id, kind, ts, d) = row?;
        let mut m = match serde_json::from_str::<Value>(d.as_deref().unwrap_or("")) {
            Ok(Value::Object(o)) => o,
            Ok(_) => Map::new(),
            Err(e) => {
                if let Some(dir) = log {
                    crate::context::log_error(Some(dir), &format!("txn_event {id} ({kind}) of txn #{txn}: its detail is not JSON ({e}); skipped"));
                }
                continue;
            }
        };
        m.insert("kind".into(), json!(kind));
        m.insert("ts".into(), json!(ts));
        return Ok(Some(m));
    }
    Ok(None)
}

fn target_of(db: &SqliteStore, ctx: &RepoContext, policy: &Policy, workspace: &str, branch: Option<&str>) -> crate::Result<Option<String>> {
    Ok(mascc_stig_check::autoland::target_of(db, ctx, policy, workspace, branch)?)
}

fn describe_boundary(d: Option<&str>) -> String {
    crate::cmd::log::describe_boundary(d)
}

fn s(m: &Map<String, Value>, k: &str) -> Option<String> {
    m.get(k).and_then(|v| v.as_str()).map(String::from)
}
fn n(m: &Map<String, Value>, k: &str) -> i64 {
    m.get(k).and_then(|v| v.as_i64()).unwrap_or(0)
}
fn truthy(m: &Map<String, Value>, k: &str) -> bool {
    match m.get(k) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(x)) => x.as_f64() != Some(0.0),
        Some(Value::String(x)) => !x.is_empty(),
        _ => true,
    }
}

/// One line of "Waiting to land".
struct WaitRow {
    workspace_root: String,
    branch: Option<String>,
    /// An attached work's name (its agent and labels): it is named so, not by its directory and branch.
    attached: Option<String>,
    target: String,
    commits: i64,
    /// An attached work's changed files (its host commits and lands it; uncommitted files are its normal state).
    files: i64,
    state: String,
    why: String,
    findings: Vec<String>,
}

struct Gathered {
    working: Vec<WorkingView>,
    landed: Vec<Value>,
    waiting: Vec<Value>,
    waiting_text: Vec<WaitRow>,
    /// The repository's open attachments on this machine: their hosts pass the hooks.
    attached: usize,
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let p = match parse_cli("status", args, &[flag("json"), flag("verbose"), flag("warnings"), string("task"), flag("all"), string("repo")], USAGE, false) {
        Cli::Exit(c) => return Ok(c),
        Cli::Run(p) => p,
    };
    if p.str("task").is_some() && p.flag("all") {
        eprint!("mascc status: --task and --all don't go together\n\n{USAGE}");
        return Ok(1);
    }
    // The warnings of one workspace: this directory's, MASCC_WORKSPACE's, or the task's (an attached one included).
    if p.flag("warnings") {
        if p.flag("all") {
            eprint!("mascc status: --warnings is for one workspace, not with --all\n\n{USAGE}");
            return Ok(1);
        }
        return match warnings_target(p.str("task"), p.str("repo")) {
            Err(why) => {
                eprintln!("mascc status: {why}");
                Ok(1)
            }
            Ok(None) => {
                out(if p.flag("json") { "{\n  \"warnings\": []\n}\n" } else { "No warnings held for this workspace.\n" });
                Ok(0)
            }
            Ok(Some((ctx, db, ws))) => held_warnings(&ctx, &db, &ws, p.flag("json"), p.flag("verbose")),
        };
    }
    // One work, or every open work, as a host or an operator reads them (from any directory of the repository).
    if p.str("task").is_some() || p.flag("all") {
        return crate::cmd::presence::run(p.str("task"), p.str("repo"), p.flag("json"));
    }
    if p.str("repo").is_some() {
        eprint!("mascc status: --repo goes with --task, --all or --warnings\n\n{USAGE}");
        return Ok(1);
    }
    let Some(ctx) = resolve_context(&cwd()) else {
        eprintln!("mascc: not inside a git repository");
        return Ok(1);
    };
    let enabled = ctx.is_enabled();
    let home = PathBuf::from(std::env::var("HOME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "/".into()));
    let mut workspaces: Vec<Wt> = ctx
        .workspaces
        .iter()
        .map(|root| {
            let ws = ctx.workspace_at(root);
            let (branch, head) = if ws.kind == mascc_stig_core::workspace::GIT_WORKTREE || root == ctx.here_root() {
                let h = find_repo(root).map(|r| read_head(&r.git_dir, &r.common_dir)).unwrap_or_default();
                (h.branch, h.commit)
            } else {
                // Another workspace that isn't a worktree (a clone): what it published.
                mascc_stig_git::kinds::content(&ws).map(|c| (c.branch(), c.head())).unwrap_or_default()
            };
            Wt { root: root.to_string_lossy().into_owned(), branch, head, current: root == ctx.here_root(), sessions: 0, calls: 0, last_activity: None }
        })
        .collect();
    let policy = load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir).ok();
    let now = mascc_stig_core::clock::now_ms();
    let mut schema_version: Option<i64> = None;
    let mut revision: Option<i64> = None;
    let mut leases: Vec<Value> = vec![];
    let mut totals: Option<[i64; 4]> = None;
    let mut raw_meta = false;
    let mut begun_by_harness = false;
    let mut db_error: Option<String> = None;
    let mut newer_logs: Vec<mascc_stig_hooks::log::Newer> = vec![];
    let mut transactions: Vec<Value> = vec![];
    let mut tx_text: Vec<(i64, Option<String>, bool, Option<Map<String, Value>>, Option<(i64, String)>)> = vec![];
    let mut gathered = Gathered { working: vec![], landed: vec![], waiting: vec![], waiting_text: vec![], attached: ctx.attached.len() };
    let mut target: Option<Value> = None;
    if enabled && ctx.db_path.exists() {
        let res = (|| -> crate::Result<()> {
            let db = crate::context::open_store(&ctx.db_path)?;
            schema_version = Some(db.user_version()?);
            target = Some(repository_target(&ctx, &db, policy.as_ref())?);
            // The hosts whose logs the sync stopped at a newer log format than this build reads (spec/distributed.md
            // §3 "Versions"); a build that reads it now applies it at its next sync.
            let reads = mascc_stig_hooks::log::log_format();
            newer_logs = mascc_stig_hooks::sync::stopped_logs(&db).into_iter().filter(|n| n.format > reads).map(|n| mascc_stig_hooks::log::Newer { reads, ..n }).collect();
            expire_leases(&db, now)?;
            revision = Some(db.current_revision()?);
            for t in db.list_txns(Some("open"), None)? {
                let l = lease_of(&db, &t)?;
                // Held by its host (spec/store.md §5.2 "Held"): named as paused, with why.
                let paused = match mascc_stig_store::lease::held(&db, t.id, now)? {
                    Some(h) => {
                        let mut v = h.to_json();
                        v["text"] = json!(format!("{} {}", mascc_stig_store::lease::work_name(&db, t.id)?, h.words()));
                        v
                    }
                    None => Value::Null,
                };
                // Idle or dormant for others' warnings (spec/store.md §5.4): since when nothing was heard of it.
                let (idle_after, dormant_after) = policy.as_ref().map_or((Some(mascc_stig_core::policy::DEFAULT_IDLE_AFTER_MS), Some(mascc_stig_core::policy::DEFAULT_DORMANT_AFTER_MS)), |p| (p.warn.idle_after_ms, p.warn.dormant_after_ms));
                let live = mascc_stig_store::lease::liveness(&db, &t, now, idle_after, dormant_after)?;
                let idle = match live.since() {
                    Some(since) => json!({"state": live.word(), "since": since, "text": format!("{} {}", mascc_stig_store::lease::work_name(&db, t.id)?, idle_words(live, now))}),
                    None => Value::Null,
                };
                leases.push(json!({"txnId": t.id, "branch": t.branch, "workspace": t.workspace.locator, "state": l.state, "expiresAt": l.expires_at, "renewedAt": l.renewed_at, "paused": paused, "idle": idle}));
            }
            let count = |sql: &str| -> crate::Result<i64> { Ok(db.one::<i64>(sql, [])?.unwrap_or(0)) };
            totals = Some([
                count("SELECT COUNT(*) AS n FROM (SELECT id FROM session UNION SELECT session_id FROM call WHERE session_id IS NOT NULL)")?,
                count("SELECT COUNT(*) AS n FROM call")?,
                count("SELECT COUNT(*) AS n FROM access")?,
                count("SELECT COUNT(*) AS n FROM raw_payload")?,
            ]);
            raw_meta = db.get_meta(META_RAW_CAPTURE)?.as_deref() == Some("1");
            begun_by_harness = mascc_stig_store::shared::begun_by_harness(&db)?;
            let mut per_wt: Vec<(Option<String>, i64, i64, Option<i64>)> = vec![];
            {
                let mut st = db.conn().prepare(
                    &format!(
                        "SELECT workspace_root, COUNT(DISTINCT session_id) AS sessions, COUNT(*) AS calls,
                                MAX(MAX(COALESCE(ts_pre, 0), COALESCE(ts_post, 0))) AS last
                           FROM {CALL_AT} call GROUP BY workspace_root"
                    ),
                )?;
                for r in st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
                    per_wt.push(r?);
                }
            }
            let mut sess_wt: Vec<(Option<String>, i64, Option<i64>)> = vec![];
            {
                let mut st = db.conn().prepare(&format!("SELECT workspace_root, COUNT(*) AS n, MAX(last_seen_at) AS last FROM {SESSION_AT} session GROUP BY workspace_root"))?;
                for r in st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
                    sess_wt.push(r?);
                }
            }
            for w in &mut workspaces {
                let c = per_wt.iter().find(|r| r.0.as_deref() == Some(&w.root));
                let s = sess_wt.iter().find(|r| r.0.as_deref() == Some(&w.root));
                w.sessions = c.map(|c| c.1).unwrap_or(0).max(s.map(|s| s.1).unwrap_or(0));
                w.calls = c.map(|c| c.2).unwrap_or(0);
                let last = c.and_then(|c| c.3).unwrap_or(0).max(s.and_then(|s| s.2).unwrap_or(0));
                w.last_activity = (last != 0).then_some(last);
            }
            let open: Vec<(i64, Option<String>, String)> = {
                let mut st = db.conn().prepare("SELECT id, branch, locator FROM txn_workspace WHERE status = 'open' AND policy = 'branch' ORDER BY id")?;
                let r = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
                r
            };
            for (id, branch, wt) in &open {
                let last = last_auto(&db, *id, Some(&ctx.data_dir))?;
                let running = runner_running(&ctx, *id);
                let b: Option<(i64, Option<String>)> = db
                    .conn()
                    .query_row("SELECT ts, detail_json FROM txn_event WHERE txn_id = ? AND kind = 'boundary' ORDER BY id DESC LIMIT 1", [id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map(Some)
                    .or_else(|e| if matches!(e, mascc_stig_store::rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })?;
                let boundary = b.map(|(ts, d)| {
                    let reason = d.as_deref().and_then(|d| serde_json::from_str::<Value>(d).ok()).and_then(|v| v.get("reason").and_then(|r| r.as_str()).map(String::from));
                    (ts, reason, describe_boundary(d.as_deref()))
                });
                if last.is_some() || running || boundary.is_some() {
                    transactions.push(json!({
                        "id": id, "branch": branch, "workspace_root": wt, "running": running, "last": last.clone().map(Value::Object),
                        "boundary": boundary.as_ref().map(|(ts, reason, trigger)| json!({"ts": ts, "reason": reason, "trigger": trigger})),
                    }));
                    tx_text.push((*id, branch.clone(), running, last, boundary.map(|(ts, _, t)| (ts, t))));
                }
            }
            gathered = gather(&db, &ctx, policy.as_ref(), &open, now)?;
            Ok(())
        })();
        if let Err(e) = res {
            db_error = Some(e.to_string());
        }
    }
    let raw_env = mascc_stig_core::env::env_var("MASCC_DEBUG_CAPTURE").as_deref() == Some("1");

    let mut hooks: Vec<HookFile> = vec![];
    let mut add = |agent: &'static str, scope: &'static str, path: PathBuf, wt: Option<String>| {
        let (exists, events, error) = scan_settings_file(&path);
        hooks.push(HookFile { agent, scope, path: path.to_string_lossy().into_owned(), workspace_root: wt, exists, events, error });
    };
    add("claude-code", "user", home.join(".claude").join("settings.json"), None);
    for w in &workspaces {
        add("claude-code", "project", Path::new(&w.root).join(".claude").join("settings.json"), Some(w.root.clone()));
        add("claude-code", "local", Path::new(&w.root).join(".claude").join("settings.local.json"), Some(w.root.clone()));
    }
    let codex_home = std::env::var("CODEX_HOME").ok().filter(|h| !h.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".codex"));
    add("codex", "user", codex_home.join("hooks.json"), None);
    for w in &workspaces {
        add("codex", "project", Path::new(&w.root).join(".codex").join("hooks.json"), Some(w.root.clone()));
    }

    // GAPS 19: a harness that passes the hooks itself (the SDK's `hook()`, or its own observations) installs none.
    let hooks_by_harness = hooks_by_harness(policy.as_ref(), begun_by_harness);

    let errors_path = ctx.data_dir.join("errors.log");
    let errors: Option<(String, i64, Option<String>)> = std::fs::read(&errors_path).ok().map(|b| {
        let text = String::from_utf8_lossy(&b).into_owned();
        let lines: Vec<&str> = text.split('\n').filter(|l| !l.is_empty()).collect();
        (errors_path.to_string_lossy().into_owned(), lines.len() as i64, lines.last().map(|l| l.to_string()))
    });

    let mut report = json!({
        "common_dir": ctx.repo.common_dir.to_string_lossy(),
        "data_dir": ctx.data_dir.to_string_lossy(),
        "enabled": enabled,
        "not_enabled": if enabled { Value::Null } else { json!(mascc_stig_core::home::not_set_up_cause(&ctx.repo.common_dir)) },
        "db": if enabled {
            json!({"path": ctx.db_path.to_string_lossy(), "size": file_size(&ctx.db_path), "wal_size": file_size(Path::new(&format!("{}-wal", ctx.db_path.display()))),
                   "schema_version": schema_version, "revision": revision, "error": db_error})
        } else { Value::Null },
        "workspaces": workspaces.iter().map(|w| json!({"root": w.root, "branch": w.branch, "head": w.head, "current": w.current, "sessions": w.sessions, "calls": w.calls, "last_activity": w.last_activity})).collect::<Vec<_>>(),
        "totals": totals.map(|t| json!({"sessions": t[0], "calls": t[1], "accesses": t[2], "raw_payloads": t[3]})),
        "raw_capture": {"enabled": raw_meta || raw_env, "meta": raw_meta, "env": raw_env},
        "hooks": hooks.iter().map(|h| json!({"agent": h.agent, "scope": h.scope, "path": h.path, "workspace_root": h.workspace_root, "exists": h.exists, "events": h.events, "error": h.error})).collect::<Vec<_>>(),
        "errors": errors.as_ref().map(|(p, n, l)| json!({"path": p, "lines": n, "last": l})),
        "automation": policy.as_ref().map(|p| json!({"boundaries": p.automation.boundaries, "landing": p.automation.landing, "ready_check": p.automation.ready_check})),
        "shared": policy.as_ref().map(|p| p.workspaces.shared),
        "transactions": transactions,
        "leases": leases,
        "working": gathered.working.iter().map(|w| json!({
            "workspace_root": w.workspace_root, "branch": w.branch, "attached": w.attached,
            "sessions": w.sessions.iter().map(|s| json!({"id": s.id, "name": s.name, "agent": s.agent, "subagents": s.subagents, "idle": s.idle, "last_seen_at": s.last_seen_at})).collect::<Vec<_>>(),
            "shared": w.shared,
        })).collect::<Vec<_>>(),
        "landed": gathered.landed,
        "waiting": gathered.waiting,
    });
    // The detached mascc processes that run for this repository (mascc-stig-hooks `detached`): publishers, runners, fetches.
    report["background"] = json!(mascc_stig_hooks::detached::list(&ctx.data_dir));
    if let Some(t) = target {
        report["target"] = t;
    }
    // Only when a harness passes the hooks: unset otherwise, so status --json is unchanged for everyone else.
    if let Some(why) = hooks_by_harness {
        report["hooks_by_harness"] = json!(why);
    }
    // Only when a host's log waits for an upgrade: unset otherwise, as above.
    if !newer_logs.is_empty() {
        report["newerLogs"] = json!(newer_logs.iter().map(|n| n.to_json()).collect::<Vec<_>>());
    }

    // The outer level: the other branches' news from the last `mascc branch fetch` (only once there was one).
    if let Some(b) = super::branch::status_section(&ctx.data_dir) {
        report["otherBranches"] = json!({
            "fetchedAt": b["fetchedAt"], "remote": b["remote"], "target": b["target"], "here": b["here"],
            "branches": b["branches"], "notShown": b.get("notShown").cloned().unwrap_or(json!([])), "intents": b.get("intents").cloned().unwrap_or(json!([])),
            "news": b["news"], "error": b["error"],
        });
    }
    if p.flag("json") {
        out(&format!("{}\n", pretty(&report)));
        return Ok(0);
    }
    let c = Colors::auto();
    if enabled { out(&super::policy::repository_summary(&ctx)); }
    if !p.flag("verbose") {
        out(&brief(&report, &gathered, &hooks, hooks_by_harness, errors.as_ref(), &c, now, &workspaces));
        return Ok(0);
    }
    let mut o: Vec<String> = vec![];
    let kv = |o: &mut Vec<String>, k: &str, v: String| o.push(format!("{} {v}", c.bold(&pad_end(k, 12))));
    kv(&mut o, "common dir", ctx.repo.common_dir.to_string_lossy().into_owned());
    kv(&mut o, "enabled", if enabled { c.green("yes") } else { format!("{} — not enabled (run `mascc setup`): {}", c.yellow("no"), report["not_enabled"].as_str().unwrap_or_default()) });
    if enabled {
        let size = match file_size(&ctx.db_path) {
            None => "missing".to_string(),
            Some(sz) => {
                let wal = file_size(Path::new(&format!("{}-wal", ctx.db_path.display()))).filter(|w| *w != 0);
                format!("{}{}", fmt_bytes(sz), wal.map(|w| format!(" (+{} wal)", fmt_bytes(w))).unwrap_or_default())
            }
        };
        kv(&mut o, "db", format!("{}  {}", ctx.db_path.display(), c.dim(&size)));
        kv(&mut o, "schema", schema_version.map(|v| format!("v{v}")).unwrap_or_else(|| "-".into()));
        kv(&mut o, "log format", format!("{} (reads up to {})", mascc_stig_hooks::log::format_name(mascc_stig_hooks::log::log_format()), mascc_stig_hooks::log::log_format()));
        for n in &newer_logs {
            kv(&mut o, "sync", c.yellow(&n.to_string()));
        }
        if let Some(e) = &db_error {
            kv(&mut o, "db error", c.red(e));
        }
    }
    if let Some(b) = report["target"]["branch"].as_str() {
        let from = match report["target"]["from"].as_str() {
            Some("policy") => "the policy's target",
            Some("setup") => "recorded by mascc setup",
            _ => "the repository's default branch",
        };
        let off = match report["target"]["mainCheckout"].as_str() {
            Some(m) => c.yellow(&format!("; the main checkout is on {m}, not {b}: work lands into {b}")),
            None => String::new(),
        };
        kv(&mut o, "target", format!("{b} ({from}){off}"));
    }
    if let Some(t) = totals {
        kv(&mut o, "totals", [plural(t[0], "session"), plural(t[1], "call"), plural_with(t[2], "access", "accesses"), plural(t[3], "raw payload")].join(", "));
    }
    let raw_on = raw_meta || raw_env;
    kv(
        &mut o,
        "raw capture",
        if raw_on {
            c.yellow(&format!("on{}", if raw_meta && raw_env { " (meta + MASCC_DEBUG_CAPTURE=1)" } else if raw_env { " (MASCC_DEBUG_CAPTURE=1)" } else { "" }))
        } else {
            "off".into()
        },
    );
    o.push(String::new());
    o.push(c.bold("workspaces"));
    let rows: Vec<Vec<String>> = workspaces
        .iter()
        .map(|w| {
            vec![
                format!("{}{}", if w.current { "* " } else { "  " }, w.root),
                c.cyan(w.branch.as_deref().unwrap_or("(detached)")),
                if enabled { plural(w.sessions, "session") } else { String::new() },
                if enabled { plural(w.calls, "call") } else { String::new() },
                if enabled {
                    match w.last_activity {
                        Some(l) => format!("last {} ({})", fmt_date_time(Some(l), now), fmt_age(Some(l), now)),
                        None => "no activity".into(),
                    }
                } else {
                    String::new()
                },
            ]
        })
        .collect();
    o.push(table(&rows, &TableOpts { indent: "  ", ..Default::default() }));
    if let Some(p) = &policy {
        let a = &p.automation;
        kv(
            &mut o,
            "automation",
            format!("boundaries {}, landing {}{}", a.boundaries, a.landing, if a.landing == "manual" { format!(", ready check {}", a.ready_check) } else { String::new() }),
        );
    }
    if !tx_text.is_empty() {
        let cut = |s: Option<String>| -> String {
            match s {
                None => String::new(),
                Some(s) if s.is_empty() => String::new(),
                Some(s) if js_len(&s) > 90 => format!("{}…", js_slice(&s, 89)),
                Some(s) => s,
            }
        };
        o.push(String::new());
        o.push(c.bold("landing"));
        let rows: Vec<Vec<String>> = tx_text
            .iter()
            .map(|(id, branch, running, last, boundary)| {
                let state = match last {
                    None => c.dim(if *running { "checking…" } else { "not checked yet" }),
                    Some(l) => {
                        let result = s(l, "result").unwrap_or_default();
                        let reason = || cut(s(l, "reason"));
                        let target = s(l, "target").unwrap_or_default();
                        if s(l, "kind").as_deref() == Some("ready") {
                            if result == "would-land" {
                                format!(
                                    "{}{}",
                                    if truthy(l, "held") { c.yellow(&format!("{} ready, {} held", n(l, "landed"), n(l, "held"))) } else { c.green(&format!("ready to land into {target}")) },
                                    if truthy(l, "checksSkipped") { c.dim(" (checks not run)") } else { String::new() }
                                )
                            } else if result == "deferred" {
                                c.yellow(&format!("waiting: {}", reason()))
                            } else {
                                c.red(&format!("not ready: {}", reason()))
                            }
                        } else if result == "landed" {
                            c.green(&format!("landed into {target}"))
                        } else if result == "partial" {
                            c.yellow(&format!("landed {}, held {}", n(l, "landed"), n(l, "held")))
                        } else {
                            c.red(&format!("{result}: {}", reason()))
                        }
                    }
                };
                vec![
                    format!("  txn #{id}"),
                    c.cyan(branch.as_deref().unwrap_or("(detached)")),
                    last.as_ref().map(|l| format!("at {}", js_slice(&s(l, "tip").unwrap_or_default(), 7))).unwrap_or_default(),
                    state,
                    if *running { c.dim("(running)") } else { last.as_ref().map(|l| c.dim(&fmt_age(Some(n(l, "ts")), now))).unwrap_or_default() },
                    boundary.as_ref().map(|(ts, t)| c.dim(&format!("last boundary: {} ({})", cut(Some(t.clone())), fmt_age(Some(*ts), now)))).unwrap_or_default(),
                ]
            })
            .collect();
        o.push(table(&rows, &TableOpts::default()));
    }
    o.push(String::new());
    o.push(c.bold("hooks"));
    let rows: Vec<Vec<String>> = hooks
        .iter()
        .map(|h| {
            vec![
                if h.agent == "codex" { format!("codex {}", h.scope) } else { h.scope.to_string() },
                h.path.clone(),
                match (&h.error, h.exists, h.events.len()) {
                    (Some(e), _, _) => c.red(e),
                    (None, false, _) => c.dim("absent"),
                    (None, true, 0) => c.dim("no mascc hooks"),
                    (None, true, n) => c.green(&format!("installed ({n} events)")),
                },
            ]
        })
        .collect();
    o.push(table(&rows, &TableOpts { indent: "  ", ..Default::default() }));
    if let Some(why) = hooks_by_harness {
        o.push(format!("  {}", harness_hooks_text(why)));
    }
    if gathered.attached > 0 {
        o.push(format!("  {}", attached_hooks_text(gathered.attached)));
    }
    if hooks_by_harness.is_none() && !hooks.iter().any(|h| !h.events.is_empty()) && (gathered.attached == 0 || !needing_hooks(&workspaces, &hooks).is_empty()) {
        o.push(format!("  {}", c.yellow("no mascc hooks installed (run `mascc setup`)")));
    }
    o.push(String::new());
    match &errors {
        Some((path, lines, last)) => {
            kv(&mut o, "errors.log", format!("{}  {}", plural(*lines, "line"), c.dim(path)));
            if let Some(l) = last {
                o.push(format!("  {} {}", c.red("last:"), js_slice(l, 200)));
            }
        }
        None => kv(&mut o, "errors.log", c.dim("none")),
    }
    o.extend(other_branches(&report, &c, now));
    o.extend(background_lines(&report, &c, now));
    out(&format!("{}\n", o.join("\n")));
    Ok(0)
}

/// Who works where, what landed, what waits: from the store, git for the waiting work.
fn gather(db: &SqliteStore, ctx: &RepoContext, policy: Option<&Policy>, open: &[(i64, Option<String>, String)], now: i64) -> crate::Result<Gathered> {
    struct R {
        id: String,
        parent_id: Option<String>,
        label: Option<String>,
        agent_kind: String,
        harness: Option<String>,
        workspace_root: String,
        branch: Option<String>,
        last_seen_at: Option<i64>,
        idle: bool,
        workspace_id: Option<String>,
        attached: bool,
    }
    let rows: Vec<R> = {
        let mut st = db.conn().prepare(&format!(
            "SELECT s.id, s.parent_id, s.label, s.agent_kind, s.workspace_root, s.branch, s.last_seen_at,
                    EXISTS (SELECT 1 FROM lifecycle l WHERE l.session_id = s.id AND l.event = 'Stop' AND l.rev >= s.last_seen_rev) AS idle,
                    s.workspace_id, EXISTS (SELECT 1 FROM workspace w WHERE w.id = s.workspace_id AND w.kind = 'attached') AS attached, s.harness
               FROM {SESSION_AT} s WHERE s.ended_at IS NULL AND s.last_seen_at > ? AND s.workspace_root IS NOT NULL ORDER BY s.started_at"
        ))?;
        let r = st
            .query_map([now - OPEN_MS], |r| {
                Ok(R {
                    id: r.get(0)?,
                    parent_id: r.get(1)?,
                    label: r.get(2)?,
                    agent_kind: r.get(3)?,
                    workspace_root: r.get(4)?,
                    branch: r.get(5)?,
                    last_seen_at: r.get(6)?,
                    idle: r.get::<_, i64>(7)? == 1,
                    workspace_id: r.get(8)?,
                    attached: r.get::<_, i64>(9)? == 1,
                    harness: r.get(10)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        r
    };
    let agent_name = |r: &R| mascc_stig_core::agent::harness_name(&r.agent_kind, r.harness.as_deref()).to_string();
    let place = |r: &R| -> crate::Result<Option<String>> {
        Ok(match (&r.workspace_id, r.attached) {
            (Some(id), true) => Some(mascc_stig_check::attached::place_name(db, id)?),
            _ => None,
        })
    };
    let mut by_wt: Vec<WorkingView> = vec![];
    for r in rows.iter().filter(|x| x.parent_id.as_deref().is_none_or(|p| p.is_empty())) {
        let view = SessionView {
            id: r.id.clone(),
            name: agent_label(r.label.as_deref(), &r.id),
            agent: agent_name(r),
            subagents: rows.iter().filter(|x| x.parent_id.as_deref() == Some(&r.id)).count() as i64,
            idle: r.idle,
            last_seen_at: r.last_seen_at,
        };
        match by_wt.iter_mut().find(|w| w.workspace_root == r.workspace_root) {
            Some(w) => w.sessions.push(view),
            None => by_wt.push(WorkingView { workspace_root: r.workspace_root.clone(), attached: place(r)?, branch: r.branch.clone(), sessions: vec![view], shared: false }),
        }
    }
    // Subagents working in a workspace of their own: they are who works there.
    for r in rows.iter().filter(|x| x.parent_id.as_deref().is_some_and(|p| !p.is_empty())) {
        if by_wt.iter().any(|w| w.workspace_root == r.workspace_root) {
            continue;
        }
        let view = SessionView {
            id: r.id.clone(),
            name: format!("subagent of {}", agent_label(None, r.parent_id.as_deref().unwrap_or(""))),
            agent: agent_name(r),
            subagents: 0,
            idle: false,
            last_seen_at: r.last_seen_at,
        };
        by_wt.push(WorkingView { workspace_root: r.workspace_root.clone(), attached: place(r)?, branch: r.branch.clone(), sessions: vec![view], shared: false });
    }
    for w in &mut by_wt {
        w.shared = w.sessions.iter().filter(|x| !x.idle && !x.name.starts_with("subagent of")).count() > 1;
    }

    let mut landed = vec![];
    {
        let mut st = db.conn().prepare(
            "SELECT c.txn_id AS txn, t.branch, c.target, c.candidate, c.result, COALESCE(c.finished_at, c.started_at) AS at, t.workspace_id, w.kind
               FROM commit_rec c JOIN txn t ON t.id = c.txn_id LEFT JOIN workspace w ON w.id = t.workspace_id
              WHERE c.result IN ('landed', 'partial') AND COALESCE(c.finished_at, c.started_at) > ? ORDER BY at DESC LIMIT 20",
        )?;
        type LandedRow = (i64, Option<String>, String, Option<String>, String, i64, String, Option<String>);
        let rows: Vec<LandedRow> =
            st.query_map([now - DAY_MS], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?.collect::<Result<_, _>>()?;
        for (txn, branch, target, candidate, result, at, ws_id, kind) in rows {
            // An attached work: landed by its host (`land --record`), named by its agent and labels.
            if kind.as_deref() == Some(ATTACHED) {
                let name = mascc_stig_check::attached::display_name(db, &ws_id)?;
                landed.push(json!({"txn": txn, "branch": branch, "target": target, "candidate": candidate, "result": result, "at": at, "automatic": false, "host": true, "name": name}));
                continue;
            }
            let mut st = db.conn().prepare("SELECT detail_json FROM txn_event WHERE txn_id = ? AND kind = 'auto'")?;
            let details: Vec<Option<String>> = st.query_map([txn], |r| r.get(0))?.collect::<Result<_, _>>()?;
            let automatic = details.iter().any(|d| {
                let c = d.as_deref().and_then(|d| serde_json::from_str::<Value>(d).ok()).and_then(|v| v.get("candidate").cloned());
                match (&c, &candidate) {
                    (Some(Value::String(a)), Some(b)) => a == b,
                    (None, None) => true,
                    _ => false,
                }
            });
            landed.push(json!({"txn": txn, "branch": branch, "target": target, "candidate": candidate, "result": result, "at": at, "automatic": automatic}));
        }
    }

    let mut waiting = vec![];
    let mut waiting_text = vec![];
    for (id, branch, wt) in open {
        // An attached work: its host commits and lands it, so its uncommitted files are its work, not a reason it waits.
        if let Some(t) = db.get_txn(*id)?.filter(|t| t.workspace.kind == ATTACHED) {
            let a = mascc_stig_git::attached::get(&ctx.data_dir, &t.workspace.id);
            let target = match (a.as_ref().and_then(|a| a.target.clone()), policy) {
                (Some(t), _) => Some(t),
                (None, Some(p)) => target_of(db, ctx, p, wt, None)?,
                (None, None) => None,
            };
            let Some(target) = target else { continue };
            let base = a.as_ref().map(|a| a.base.clone()).or_else(|| t.base_commit.clone());
            let files = match (base, mascc_stig_git::kinds::content(&t.workspace)) {
                (Some(b), Some(content)) => content.changed_since(&b).len() as i64,
                _ => 0,
            };
            if files == 0 {
                continue;
            }
            let name = mascc_stig_check::attached::display_name(db, &t.workspace.id)?;
            let why = "landed by its host".to_string();
            waiting.push(json!({"txn": id, "workspace_root": wt, "branch": branch, "target": target, "commits": 0, "files": files, "state": "host", "why": why, "findings": [], "attached": true, "name": name, "task": t.task_key}));
            waiting_text.push(WaitRow { workspace_root: wt.clone(), branch: None, attached: Some(name), target, commits: 0, files, state: "host".into(), why, findings: vec![] });
            continue;
        }
        if !Path::new(wt).exists() {
            continue;
        }
        let target = match policy {
            Some(p) => target_of(db, ctx, p, wt, branch.as_deref())?,
            None => None,
        };
        let Some(target) = target else { continue };
        if branch.as_deref() == Some(target.as_str()) {
            continue;
        }
        let tip = rev_parse(Path::new(wt), "HEAD");
        let target_tip = rev_parse(&ctx.repo.workspace_root, &format!("refs/heads/{target}"));
        let commits = match (&tip, &target_tip) {
            (Some(t), Some(tt)) => commits_between(&ctx.repo.workspace_root, tt, t).len() as i64,
            _ => 0,
        };
        let dirty = mascc_stig_git::kinds::local_status(wt).filter(|d| !d.is_empty());
        if commits == 0 && dirty.is_none() {
            continue;
        }
        let last = last_auto(db, *id, None)?; // (an unreadable one was logged above)
        let fresh = last.filter(|l| s(l, "tip") == tip && s(l, "targetTip") == target_tip);
        let others: Vec<SessionView> = by_wt.iter().find(|w| w.workspace_root == *wt).map(|w| w.sessions.iter().filter(|x| !x.idle).cloned().collect()).unwrap_or_default();
        // automation.owners: the settings of this work's owner.
        let owned = policy.map(|p| p.automation.for_owner(mascc_stig_store::shared::work_owner(db, Some(&mascc_stig_git::kinds::local_id(wt.as_str())), None).as_deref()));
        let mode = owned.as_ref().map(|a| a.landing).unwrap_or("on-done");
        let harness = owned.as_ref().is_some_and(|a| a.lander == "harness");
        let when = match mode {
            "on-done" => "mascc lands it when the session in it ends",
            "on-turn" => "mascc lands it when the agent's turn ends",
            "auto" => "mascc lands it at the next boundary",
            _ if harness => "the harness lands it",
            _ => "run `mascc land` to land it",
        };
        let fresh_result = fresh.as_ref().and_then(|f| s(f, "result"));
        let fresh_kind = fresh.as_ref().and_then(|f| s(f, "kind"));
        let mut findings: Vec<String> = vec![];
        let (state, why) = if dirty.is_some() {
            ("uncommitted", format!("uncommitted changes: mascc lands only committed work{}", if commits > 0 { format!(" ({} committed so far)", plural(commits, "commit")) } else { String::new() }))
        } else if runner_running(ctx, *id) {
            ("checking", "mascc is checking or landing it now".to_string())
        } else if fresh_result.as_deref() == Some("rejected") || (fresh_kind.as_deref() == Some("auto") && fresh_result.as_deref() == Some("partial")) {
            let f = fresh.as_ref().unwrap();
            findings = f.get("findings").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            (
                "rejected",
                format!(
                    "{}: {}",
                    if fresh_kind.as_deref() == Some("auto") { "the automatic landing was rejected" } else { "not ready" },
                    s(f, "reason").unwrap_or_else(|| "see `mascc land --dry-run`".into())
                ),
            )
        } else if fresh_result.as_deref() == Some("deferred") {
            ("deferred", format!("waiting: {}", fresh.as_ref().and_then(|f| s(f, "reason")).unwrap_or_else(|| "for other work".into())))
        } else if !others.is_empty() {
            let who = if others.len() == 1 { format!("{} is", others[0].name) } else { format!("{} sessions are", others.len()) };
            ("working", format!("{who} still working in it; {when}"))
        } else if fresh_result.as_deref() == Some("would-land") {
            ("ready", format!("ready to land{}; {when}", if fresh.as_ref().is_some_and(|f| truthy(f, "checksSkipped")) { " (checks not run yet)" } else { "" }))
        } else {
            ("not-checked", if mode == "on-done" { "committed; mascc lands it when a session in it ends (or run `mascc land`)".to_string() } else { when.to_string() })
        };
        let mut row = json!({"txn": id, "workspace_root": wt, "branch": branch, "target": target, "commits": commits, "state": state, "why": why, "findings": findings});
        if state == "rejected" {
            if let Some(blocking) = fresh.as_ref().and_then(|f| f.get("blocking")) {
                row["blocking"] = blocking.clone();
            }
        }
        waiting.push(row);
        waiting_text.push(WaitRow { workspace_root: wt.clone(), branch: branch.clone(), attached: None, target, commits, files: 0, state: state.to_string(), why, findings });
    }
    Ok(Gathered { working: by_wt, landed, waiting, waiting_text, attached: ctx.attached.len() })
}

/// Why the hooks come from a harness rather than from settings files (None: they don't, as far as mascc knows):
/// `automation.lander: harness` in the policy (for the repository or for an owner), or work begun with a harness
/// (a session the SDK began, or one a harness named an owner for).
fn hooks_by_harness(policy: Option<&Policy>, begun_by_harness: bool) -> Option<&'static str> {
    let lander = policy.is_some_and(|p| p.automation.lander == "harness" || p.automation.owners.iter().any(|(_, l)| l.lander == Some("harness")));
    if lander {
        Some("lander")
    } else if begun_by_harness {
        Some("begun")
    } else {
        None
    }
}

/// The repository's integration branch, where work lands when its workspace names no other (spec/cli.md `mascc status`):
/// `{branch, from, mainCheckout}`. `from`: `policy` (its `target`), `setup` (recorded by `mascc setup`) or `default`
/// (origin/HEAD, main, master). `mainCheckout`: the main checkout's branch when it is not that branch (null otherwise,
/// and when it is detached or the repository is bare).
fn repository_target(ctx: &RepoContext, db: &SqliteStore, policy: Option<&Policy>) -> crate::Result<Value> {
    let setup = db.get_meta("target")?;
    let (branch, from) = match (policy.and_then(|p| p.target.clone()), setup) {
        (Some(p), _) => (Some(p), "policy"),
        (None, Some(s)) => (Some(s), "setup"),
        (None, None) => (mascc_stig_git::target::integration_target(&ctx.repo, &Default::default()), "default"),
    };
    let main = mascc_stig_git::target::main_workspace_branch(&ctx.repo).filter(|m| branch.as_deref().is_some_and(|b| b != m));
    Ok(json!({"branch": branch, "from": branch.as_ref().map(|_| from), "mainCheckout": main}))
}

/// The hooks line's words for [`hooks_by_harness`].
fn harness_hooks_text(why: &str) -> String {
    match why {
        "lander" => "through the SDK (harness; the policy's automation.lander is harness)".to_string(),
        _ => "through the SDK (harness; the work was begun with a harness)".to_string(),
    }
}

/// The hooks line's words for the attached workspaces: their hosts pass the hooks (`MASCC_REPO`), none are installed.
fn attached_hooks_text(n: usize) -> String {
    format!("passed by the host for {}", plural(n as i64, "attached workspace"))
}

/// The repository's own workspaces that an agent worked in (sessions recorded) and that no settings file gives mascc's
/// hooks: once a host passes the hooks for attached workspaces, only these need `mascc setup` (the operator's own
/// checkout, where no agent works, does not).
fn needing_hooks<'a>(workspaces: &'a [Wt], hooks: &[HookFile]) -> Vec<&'a Wt> {
    if hooks.iter().any(|h| h.scope == "user" && !h.events.is_empty()) {
        return vec![];
    }
    workspaces.iter().filter(|w| w.sessions > 0 && !hooks.iter().any(|h| h.workspace_root.as_deref() == Some(w.root.as_str()) && !h.events.is_empty())).collect()
}

/// The default view: who works where, what landed, what waits, and whether the hooks are in place.
/// `is idle (nothing since 5 h ago): others' warnings about it say so` / `is dormant (nothing since 3 d ago): others are
/// not told about it until it is active again; land or abort it`.
fn idle_words(l: mascc_stig_store::lease::Liveness, now: i64) -> String {
    let since = mascc_stig_live::peek::ago(l.since().map(|t| t as f64), now);
    if l.is_dormant() {
        format!("is dormant (nothing since {since}): others are not told about it until it is active again; land or abort it")
    } else {
        format!("is idle (nothing since {since}): others' warnings about it say so")
    }
}

#[allow(clippy::too_many_arguments)]
fn brief(report: &Value, g: &Gathered, hooks: &[HookFile], hooks_by_harness: Option<&str>, errors: Option<&(String, i64, Option<String>)>, c: &Colors, now: i64, workspaces: &[Wt]) -> String {
    let n_workspaces = workspaces.len();
    if report["enabled"] != json!(true) {
        return format!("mascc is not enabled for this repository: run `mascc setup`.\n{}\n", report["not_enabled"].as_str().unwrap_or_default());
    }
    let mut o: Vec<String> = vec![];
    let a = &report["automation"];
    o.push(c.dim(&if a.is_null() {
        "policy: invalid (run `mascc policy validate`)".to_string()
    } else {
        format!("landing {}, boundaries {}, shared checkouts {}", a["landing"].as_str().unwrap_or(""), a["boundaries"].as_str().unwrap_or(""), report["shared"].as_str().unwrap_or("null"))
    }));
    let t = &report["target"];
    if let (Some(target), Some(main)) = (t["branch"].as_str(), t["mainCheckout"].as_str()) {
        o.push(c.yellow(&format!("the main checkout is on {main}, not the integration branch {target}: work lands into {target}")));
    }
    for n in report["newerLogs"].as_array().into_iter().flatten() {
        o.push(c.yellow(&format!(
            "host {} writes log format {}; this mascc reads up to {}: upgrade",
            n["host"].as_str().unwrap_or_default(),
            n["format"].as_i64().unwrap_or(0),
            n["reads"].as_i64().unwrap_or(0)
        )));
    }
    o.push(String::new());
    o.push(c.bold("Working now"));
    if g.working.is_empty() {
        o.push(format!("  {}", c.dim("no agent session is working")));
    }
    for w in &g.working {
        let who: Vec<String> = w
            .sessions
            .iter()
            .map(|x| {
                format!(
                    "{} ({}{}{}, {})",
                    x.name,
                    x.agent,
                    if x.subagents > 0 { format!(", {}", plural(x.subagents, "subagent")) } else { String::new() },
                    if x.idle { ", idle" } else { "" },
                    fmt_age(x.last_seen_at, now)
                )
            })
            .collect();
        // An attached work: by its labels (its agent is who works in it), never its directory or branch.
        let place = match &w.attached {
            Some(labels) => labels.clone(),
            None => format!("{} {}", basename(&w.workspace_root), c.cyan(w.branch.as_deref().unwrap_or("(detached)"))),
        };
        o.push(format!(
            "  {place}  {}{}",
            who.join("; "),
            if w.shared { format!("  {}", c.yellow("shared checkout: they work on the same files")) } else { String::new() }
        ));
    }
    // Works their hosts hold (waiting on a person): they keep what they hold until they resume.
    for l in report["leases"].as_array().into_iter().flatten().filter(|l| l["paused"].is_object()) {
        let p = &l["paused"];
        o.push(format!("  {} {}", p["text"].as_str().unwrap_or_default(), c.dim(&format!("(held {})", fmt_age(p["since"].as_i64(), now)))));
    }
    // Works nothing was heard of for a while (spec/store.md §5.4): others' warnings say so, or no longer name them.
    let idle: Vec<&Value> = report["leases"].as_array().into_iter().flatten().filter(|l| l["idle"].is_object()).collect();
    if !idle.is_empty() {
        o.push(String::new());
        o.push(c.bold("Idle"));
        for l in idle {
            o.push(format!("  {}", c.dim(l["idle"]["text"].as_str().unwrap_or_default())));
        }
    }
    o.push(String::new());
    o.push(c.bold("Waiting to land"));
    if g.waiting_text.is_empty() {
        o.push(format!("  {}", c.dim("nothing")));
    }
    for w in &g.waiting_text {
        let why = &w.why;
        let colored = match w.state.as_str() {
            "rejected" => c.red(why),
            "ready" => c.green(why),
            "uncommitted" | "deferred" => c.yellow(why),
            _ => why.clone(),
        };
        let target = &w.target;
        match &w.attached {
            Some(name) => o.push(format!("  {name} → {target}  {} changed; {colored}", plural(w.files, "file"))),
            None => o.push(format!(
                "  {} {} → {target}  {}  {colored}",
                basename(&w.workspace_root),
                c.cyan(w.branch.as_deref().unwrap_or("(detached)")),
                plural(w.commits, "commit")
            )),
        }
        for f in &w.findings {
            o.push(format!("      {}", if js_len(f) > 140 { format!("{}…", js_slice(f, 139)) } else { f.clone() }));
        }
    }
    o.push(String::new());
    o.push(c.bold("Landed in the last day"));
    let landed = report["landed"].as_array().cloned().unwrap_or_default();
    if landed.is_empty() {
        o.push(format!("  {}", c.dim("nothing")));
    }
    for l in &landed {
        let branch = l["name"].as_str().or(l["branch"].as_str()).map(String::from).unwrap_or_else(|| format!("txn #{}", l["txn"]));
        o.push(format!(
            "  {}  {} → {}  {}  {}{}",
            fmt_date_time(l["at"].as_i64(), now),
            c.cyan(&branch),
            l["target"].as_str().unwrap_or(""),
            l["candidate"].as_str().map(|s| js_slice(s, 7)).unwrap_or_default(),
            if l["result"] == "partial" { "partly, " } else { "" },
            if l["host"] == json!(true) {
                "by its host"
            } else if l["automatic"] == json!(true) {
                "by mascc, automatically"
            } else {
                "by `mascc land`"
            }
        ));
    }
    o.extend(other_branches(report, c, now));
    let parts: Vec<String> = ["claude-code", "codex"]
        .iter()
        .filter_map(|agent| {
            let files: Vec<&HookFile> = hooks.iter().filter(|h| h.agent == *agent && !h.events.is_empty()).collect();
            if files.is_empty() {
                return None;
            }
            let name = if *agent == "codex" { "Codex" } else { "Claude Code" };
            Some(if files.iter().any(|f| f.scope == "user") {
                format!("{name} (user settings)")
            } else {
                format!("{name} in {} of {n_workspaces}", plural(files.len() as i64, "workspace"))
            })
        })
        .collect();
    o.push(String::new());
    let mut parts = parts;
    if let Some(why) = hooks_by_harness {
        parts.push(harness_hooks_text(why));
    }
    let installed = !parts.is_empty();
    if g.attached > 0 {
        parts.push(attached_hooks_text(g.attached));
    }
    // The setup advice: when nothing passes the hooks, or when attached workspaces' hosts do but agents work in other
    // workspaces that have none (installing them for the operator's own checkout, where no agent works, is wrong).
    let need = needing_hooks(workspaces, hooks);
    if !installed && (g.attached == 0 || !need.is_empty()) {
        parts.push(c.yellow(&if g.attached == 0 {
            "none installed: run `mascc setup`".to_string()
        } else {
            format!("none installed for {}: run `mascc setup` there", plural(need.len() as i64, "other workspace"))
        }));
    }
    o.push(format!("{}  {}", c.bold("Hooks"), parts.join(", ")));
    if let Some((path, lines, last)) = errors {
        if *lines > 0 {
            o.push(format!("{} {} in {path}; last: {}", c.bold("Errors"), plural(*lines, "line"), js_slice(last.as_deref().unwrap_or(""), 160)));
        }
    }
    o.extend(background_lines(report, c, now));
    o.push(c.dim("More: mascc status --verbose, mascc log, mascc check --all."));
    format!("{}\n", o.join("\n"))
}

/// The detached mascc processes (`background` in the report): one line each, under a heading; none: no lines.
fn background_lines(report: &Value, c: &Colors, now: i64) -> Vec<String> {
    let procs = report["background"].as_array().cloned().unwrap_or_default();
    if procs.is_empty() {
        return vec![];
    }
    let what = |k: &str| match k {
        "publish" => "publishes a clone's state",
        "forward" => "forwards a clone's events to its coordinator",
        "runner" => "checks or lands work (automation)",
        "branches" => "fetches the other branches' news",
        _ => "runs",
    };
    let mut o = vec![String::new(), c.bold("Running in the background")];
    for p in &procs {
        let started = p["started"].as_i64();
        o.push(format!(
            "  pid {}  {}  in {}  since {}",
            p["pid"],
            what(p["kind"].as_str().unwrap_or("")),
            p["cwd"].as_str().map(basename).unwrap_or_default(),
            fmt_age(started, now)
        ));
    }
    o
}

/// The repository, its store and the workspace whose warnings `status --warnings` reads, found as the hook finds the
/// workspace of an event (spec/hooks.md "Which workspace"): the repository of `--repo`, else of `MASCC_REPO`, else of
/// the current directory, else (a directory that is no repository where mascc is set up: an attached one, whose `.git`
/// is its host's) the repository of the attachment the task, `MASCC_WORKSPACE` or the directory names; the workspace
/// of `--task` (its work, else its attachment), else the one `MASCC_WORKSPACE` names, else the one containing the
/// current directory. Ok(None): mascc is not set up there (no warnings). Err: why there is no such workspace.
fn warnings_target(task: Option<&str>, repo: Option<&str>) -> Result<Option<(RepoContext, SqliteStore, mascc_stig_core::Workspace)>, String> {
    let nonempty = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let given = repo.map(str::to_string).or_else(|| nonempty("MASCC_REPO"));
    let ws_env = nonempty("MASCC_WORKSPACE");
    let here = cwd();
    let ctx = match &given {
        Some(r) => Some(resolve_context(Path::new(r)).ok_or_else(|| format!("{r} is not inside a git repository"))?),
        None => match resolve_context(&here) {
            // An attached directory is found by its attachment, not by its own `.git` (its host's; under MASCC_STORE
            // that one too reads as set up).
            Some(c) if c.is_enabled() && (task.is_some() || ws_env.is_some() || c.workspace_of(&here).is_none_or(|w| w.kind != ATTACHED)) => Some(c),
            found => attached_repository(task, ws_env.as_deref(), &here)?.or(found),
        },
    };
    let Some(ctx) = ctx else { return Err("not inside a git repository".into()) };
    if !ctx.is_enabled() || !ctx.db_path.exists() {
        return Ok(None);
    }
    let db = crate::context::open_store(&ctx.db_path).map_err(|e| e.to_string())?;
    let ws = if let Some(key) = task {
        let work = crate::cmd::presence::txn_of_task(&db, key).map_err(|e| e.to_string())?;
        match (mascc_stig_check::attached::attachment_of_task(&ctx, key), work) {
            (Some(a), _) => a.workspace(),
            (None, Some(t)) => t.workspace,
            (None, None) => return Err(format!("task {key}: no work recorded and not attached in this repository")),
        }
    } else if let Some(id) = ws_env {
        match db.find_workspace(&id).map_err(|e| e.to_string())? {
            Some(row) => row.workspace,
            None => return Err(format!("MASCC_WORKSPACE={id} is not a workspace of this repository")),
        }
    } else {
        match ctx.workspace_of(&here) {
            Some(ws) => ws,
            // MASCC_REPO (or --repo) with a directory in none of its workspaces: none (never the main checkout's).
            None if given.is_some() => return Err(format!("{} is in no workspace of the repository {}", here.display(), ctx.repo.workspace_root.display())),
            None => ctx.here(),
        }
    };
    Ok(Some((ctx, db, ws)))
}

/// The repository of the attachment on this machine that `task`, else `ws_id`, else the directory `dir` (in its root)
/// names, among the stores mascc knows here: `MASCC_STORE`'s, else every repository's under `<home>/repos`. None: no
/// attachment names it. Err: attachments of two repositories do (`--repo` says which).
fn attached_repository(task: Option<&str>, ws_id: Option<&str>, dir: &Path) -> Result<Option<RepoContext>, String> {
    let stores: Vec<PathBuf> = match mascc_stig_core::home::shared_store() {
        Some(s) => vec![s],
        None => std::fs::read_dir(mascc_stig_core::home::mascc_home().join("repos")).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default(),
    };
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut found: Vec<RepoContext> = vec![];
    for store in stores {
        for a in mascc_stig_git::attached::list(&store) {
            let names = match (task, ws_id) {
                (Some(t), _) => a.task == t,
                (None, Some(id)) => a.id == id,
                (None, None) => !a.no_dir && dir.starts_with(&a.root),
            };
            if !names || a.machine != mascc_stig_core::this_machine() {
                continue;
            }
            let Some(ctx) = resolve_context(Path::new(&a.coordinator)).or_else(|| resolve_context(Path::new(&a.common_dir))) else { continue };
            if !found.iter().any(|c| c.repo.common_dir == ctx.repo.common_dir) {
                found.push(ctx);
            }
        }
    }
    match found.len() {
        0 | 1 => Ok(found.pop()),
        _ => Err(format!(
            "attachments of {} repositories match ({}): say which with --repo or MASCC_REPO",
            found.len(),
            found.iter().map(|c| c.repo.workspace_root.display().to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// `mascc status --warnings`: the warnings queued for the sessions of this workspace and not delivered, with their
/// delivery level (spec/policy.md "signals"): `digest` ones (held for a natural break), those held by the session's
/// ceiling on interruptions, and `silent` ones (moot ones are left out). Asking for them is a request: the `digest` and budget-held ones are delivered by it (they are
/// not shown again); `silent` ones stay recorded.
fn held_warnings(ctx: &RepoContext, db: &SqliteStore, ws: &mascc_stig_core::Workspace, json_out: bool, verbose: bool) -> crate::Result<i32> {
    // The policy of the workspace's directory, as the hook reads it (a directory not here: the repository's).
    let root = Path::new(&ws.locator);
    let root = if ws.is_here() && root.is_dir() { root } else { ctx.here_root() };
    let policy = load_policy(Some(root), &ctx.repo.common_dir).unwrap_or_else(|_| mascc_stig_core::policy::default_policy());
    let now = mascc_stig_core::clock::now_ms();
    let rows: Vec<mascc_stig_core::NotificationRow> = {
        let mut st = db.conn().prepare(
            "SELECT DISTINCT n.recipient_session FROM notification n JOIN txn t ON t.id = n.recipient_txn WHERE t.workspace_id = ? AND n.delivered_at IS NULL",
        )?;
        let sessions: Vec<String> = st.query_map([&ws.id], |r| r.get(0))?.collect::<Result<_, _>>()?;
        let mut v = vec![];
        for s in sessions {
            v.extend(db.pending_notifications(&s, 10_000, true)?.into_iter().filter(|n| n.recipient_txn.is_some_and(|t| db.get_txn(t).ok().flatten().is_some_and(|t| t.workspace.id == ws.id))));
        }
        v
    };
    let rows = mascc_stig_live::privacy::screen(db, ctx, &ws.id, rows)?;
    let mut memo = mascc_stig_live::envelope::Memo::default();
    let mut list = vec![];
    let mut delivered = vec![];
    for n in &rows {
        let (task, agent) = mascc_stig_live::signals::recipient_of(db, n)?;
        let (level, tier) = mascc_stig_live::signals::level_of(db, &policy, n, task.as_deref(), agent.as_deref())?;
        if tier.moot.is_some() && level == "silent" {
            continue; // moot now: recorded only (the next delivery marks it so)
        }
        let mut w = mascc_stig_live::txn::to_warning(db, Some(ctx), n, &mut memo, now)?;
        w.delivery = level.to_string();
        w.tier = tier.effective().to_string();
        mascc_stig_live::txn::no_peek(&mut w, &policy);
        if level != "silent" {
            delivered.push(n.id);
        }
        list.push(w);
    }
    db.with_tx(|db| db.mark_delivered(&delivered, now, None))?;
    if json_out {
        out(&format!("{}\n", pretty(&json!({ "warnings": list.iter().map(|w| w.to_json()).collect::<Vec<_>>() }))));
        return Ok(0);
    }
    if list.is_empty() {
        out("No warnings held for this workspace.\n");
        return Ok(0);
    }
    if verbose {
        let notices: Vec<mascc_stig_live::live::Notice> = list.iter().map(mascc_stig_live::txn::Warning::notice).collect();
        let mut text = String::new();
        for (w, n) in list.iter().zip(&notices) {
            text.push_str(&format!("({}) {}\n", w.delivery, mascc_stig_live::live::notice_line(n)));
        }
        out(&text);
        return Ok(0);
    }
    out(&compact_warnings(&list));
    Ok(0)
}

/// `status --warnings` as an agent reads it: a verdict first, then the warnings grouped by the other work, one line
/// each (`[severity] path: what [kind]`); silent ones (recorded, never delivered) only with --verbose, which also has
/// each warning's lines in full.
fn compact_warnings(all: &[mascc_stig_live::txn::Warning]) -> String {
    let list: Vec<&mascc_stig_live::txn::Warning> = all.iter().filter(|w| w.delivery != "silent").collect();
    let silent = all.len() - list.len();
    let quiet = if silent > 0 { format!(" ({silent} silent, recorded only: --verbose)") } else { String::new() };
    if list.is_empty() {
        return format!("No warnings held for this workspace{quiet}.\n");
    }
    let mut groups: Vec<(String, Option<String>, Vec<&mascc_stig_live::txn::Warning>)> = Vec::new();
    for w in &list {
        let ws = w.envelope.as_ref().and_then(|e| e.workspace.clone()).or_else(|| w.from_workspace.as_deref().map(|l| basename(l).to_string()));
        let branch = w.envelope.as_ref().and_then(|e| e.branch.clone());
        let name = match (&ws, &branch, &w.from_agent) {
            (Some(ws), Some(b), _) => format!("{ws} (branch {b})"),
            (Some(ws), None, _) => ws.clone(),
            (None, _, Some(a)) => a.clone(),
            (None, _, None) => "your work".to_string(),
        };
        let from = branch.or(ws).filter(|_| w.envelope.as_ref().is_some_and(|e| e.state.is_some_and(|s| s == "uncommitted" || s == "committed")));
        match groups.iter_mut().find(|g| g.0 == name) {
            Some(g) => g.2.push(w),
            None => groups.push((name, from, vec![w])),
        }
    }
    let blocking: Vec<&&mascc_stig_live::txn::Warning> = list.iter().filter(|w| w.envelope.as_ref().and_then(|e| e.blocks_landing) == Some(true)).collect();
    let first = |w: &mascc_stig_live::txn::Warning| w.text.split('\n').next().unwrap_or("").to_string();
    let n = list.len();
    let warnings = if n == 1 { "1 warning".to_string() } else { format!("{n} warnings") };
    let works = groups.iter().filter(|g| g.0 != "your work").count();
    let from_works = match works {
        0 => String::new(),
        1 => " from 1 other work".to_string(),
        k => format!(" from {k} other works"),
    };
    // A high warning about another work's unlanded change doesn't block now; the two meet when the second one lands.
    let unlanded = |w: &mascc_stig_live::txn::Warning| w.envelope.as_ref().is_some_and(|e| e.state.is_some_and(|s| s == "uncommitted" || s == "committed"));
    let high = list.iter().filter(|w| w.severity == "high" && unlanded(w)).count();
    let mut out: Vec<String> = vec![match blocking.len() {
        0 if high > 0 => format!(
            "Nothing blocks your landing yet; {}{quiet}: {}.",
            crate::cmd::check::high_count(high, n, &warnings, &from_works),
            crate::cmd::check::SECOND_LANDS[usize::from(high > 1)]
        ),
        0 => format!("Nothing blocks your landing; {warnings}{from_works}{quiet}."),
        b => format!("{} your landing: {}", if b == 1 { "1 thing blocks".to_string() } else { format!("{b} things block") }, first(blocking[0])),
    }];
    for (name, _, ws) in &groups {
        out.push(String::new());
        out.push(format!("{name}:"));
        for w in ws {
            let kind = if w.kind.is_empty() || w.plain { String::new() } else { format!(" [{}]", w.kind) };
            let sev = if w.plain { String::new() } else { format!("[{}] ", w.severity) };
            out.push(format!("  {sev}{}{kind}", first(w)));
        }
    }
    let sees: Vec<String> = groups.iter().filter_map(|g| g.1.as_ref()).map(|w| format!("`mascc diff --from {w}`")).collect();
    if !sees.is_empty() {
        out.push(String::new());
        out.push(format!("Their changes: {}.", sees.join(", ")));
    }
    format!("{}\n", out.join("\n"))
}

/// The "Other branches" section (the outer level): what the last `mascc branch fetch` found on the
/// other branches of the shared remote, and which of it concerns this machine's branch or agents.
fn other_branches(report: &Value, c: &Colors, now: i64) -> Vec<String> {
    let Some(b) = report.get("otherBranches").filter(|b| b.is_object()) else { return vec![] };
    let mut o = vec![String::new()];
    o.push(format!(
        "{}  {}",
        c.bold("Other branches"),
        c.dim(&format!("fetched {} from {}, landing into {}", fmt_date_time(b["fetchedAt"].as_i64(), now), b["remote"].as_str().unwrap_or("?"), b["target"].as_str().unwrap_or("?")))
    ));
    // This machine's branches: whether they are sources (others are told what they change) or only listen.
    for i in b["intents"].as_array().into_iter().flatten() {
        o.push(format!("  {} {}  {}", c.dim("this branch"), c.cyan(i["branch"].as_str().unwrap_or("")), c.dim(i["why"].as_str().unwrap_or(""))));
    }
    let branches = b["branches"].as_array().cloned().unwrap_or_default();
    if branches.is_empty() {
        o.push(format!("  {}", c.dim("no other branch has published a summary")));
    }
    let news = b["news"].as_array().cloned().unwrap_or_default();
    for br in &branches {
        let name = br["branch"].as_str().unwrap_or("");
        let author = br["author"].as_str().filter(|a| !a.is_empty()).map(|a| format!(" ({a})")).unwrap_or_default();
        let landed = if br["landed"] == json!(true) { format!("landed on {}", b["target"].as_str().unwrap_or("")) } else { "committed, not landed".into() };
        // Active: its news reaches you. Dormant: its summary has not moved for branches.dormant_after: no news until it moves.
        let state = if br["state"] == json!("dormant") { format!("dormant since {} (no news until it moves), {landed}", fmt_date_time(br["movedAt"].as_i64(), now)) } else { format!("active, {landed}") };
        let files = br["files"].as_array().map(Vec::len).unwrap_or(0);
        let mine = news.iter().filter(|n| n["branch"].as_str() == Some(name)).count();
        o.push(format!(
            "  {}{author}  {}  {}, {}{}",
            c.cyan(name),
            br["tip"].as_str().map(|s| js_slice(s, 7)).unwrap_or_default(),
            state,
            plural(files as i64, "file"),
            if mine > 0 { c.yellow(&format!(", {} for you", plural(mine as i64, "change"))) } else { String::new() }
        ));
        for n in news.iter().filter(|n| n["branch"].as_str() == Some(name)) {
            let who = n["for"].as_str().unwrap_or("");
            let told = n["recipients"].as_array().map(Vec::len).unwrap_or(0);
            o.push(format!(
                "      {} {} — concerns {who}{}",
                n["path"].as_str().unwrap_or(""),
                n["what"].as_str().unwrap_or(""),
                if told > 0 { format!(" (told {})", plural(told as i64, "agent")) } else { String::new() }
            ));
        }
    }
    let hidden: Vec<&str> = b["notShown"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !hidden.is_empty() {
        o.push(format!("  {} {}", c.dim("not shown (listen-only or private: no summary):"), hidden.join(", ")));
    }
    if let Some(e) = b["error"].as_str() {
        o.push(format!("  {} {e}", c.yellow("last fetch:")));
    }
    o
}
