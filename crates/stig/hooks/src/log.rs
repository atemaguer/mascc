//! The hook's side of the host's event log (spec/distributed.md "The log format"): a hook event recorded here is logged
//! as a `hook` entry, in the forwarded-event format (spec/grpc.md "The forwarding process": the payload, the
//! workspace's HEAD and branch, and `capture`: what only this machine could work out), in the store transaction that
//! records it; and a batch of another host's entries is applied here: its `hook` entries through
//! [`crate::hook::apply_forwarded`], as a coordinator applies a clone's forwarded events, its `txn` entries as the work's
//! events (mascc-stig-store `log::import_txn`), each with what it means for the works of this store (the same
//! notification pass as on one machine).
//!
//! A batch (`events.jsonl`) is a header line, `{"format": "mascc-log/1", "host", "from", "to", "hlc", "entries"}`,
//! then one entry per line, in order (mascc-stig-store `log::Entry`).
//!
//! **Versions** (spec/distributed.md §3 "Versions"): the `1` of `mascc-log/1` is the log format, a number apart from
//! the store's schema version. A batch of a format newer than this build reads is not applied, not even in part, nor
//! skipped: the host's log stops at it ([`ApplyError::Newer`]) until this build is upgraded, and the next apply starts
//! with it. An entry of a kind this build doesn't know, in a format it reads, is skipped and counted
//! ([`Applied::unknown`]): new kinds a reader may skip keep the format.

use crate::context::RepoContext;
use crate::hook::{apply_forwarded, Forwarded};
use mascc_stig_core::types::{AccessRecord, PreState};
use mascc_stig_core::Workspace;
use mascc_stig_store::log::{self as slog, Entry, KIND_HOOK, KIND_STATE, KIND_TXN};
use mascc_stig_store::rusqlite::params;
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::{json, Map, Value};

/// The log format this build writes, and the newest it reads (spec/distributed.md §3 "Versions"). Additive changes
/// (a new optional field, a new entry kind a reader may skip) keep it; anything an older reader would misread bumps it.
pub const LOG_FORMAT: i64 = 1;

/// The format of a batch's header: `mascc-log/<LOG_FORMAT>` (`mascc version`'s `log_format`).
pub const FORMAT: &str = "mascc-log/1";

const FORMAT_PREFIX: &str = "mascc-log/";

/// The log format of this process: [`LOG_FORMAT`], or `MASCC_TEST_LOG_FORMAT` (tests only: a positive number; the
/// process writes its batches and `state` entries as that format and reads up to it, as a build of that format would).
pub fn log_format() -> i64 {
    mascc_stig_core::env::env_var("MASCC_TEST_LOG_FORMAT").and_then(|v| v.trim().parse::<i64>().ok()).filter(|n| *n > 0).unwrap_or(LOG_FORMAT)
}

/// A batch header's `format` for log format `n`.
pub fn format_name(n: i64) -> String {
    format!("{FORMAT_PREFIX}{n}")
}

/// The log format a batch header's `format` names (`mascc-log/<n>`); None: not a batch of mascc's log.
pub fn format_of(name: &str) -> Option<i64> {
    name.strip_prefix(FORMAT_PREFIX)?.parse::<i64>().ok().filter(|n| *n > 0)
}

/// A host's log written in a format newer than this build reads: its apply stops at the batch (`from`, its first
/// entry), until this mascc is upgraded.
#[derive(Debug, Clone, PartialEq)]
pub struct Newer {
    pub host: String,
    /// The batch's format.
    pub format: i64,
    /// The newest format this build reads.
    pub reads: i64,
    /// The first entry of the batch the apply stopped at.
    pub from: i64,
}

impl Newer {
    pub fn to_json(&self) -> Value {
        json!({ "host": self.host, "format": self.format, "reads": self.reads, "from": self.from })
    }
}

impl std::fmt::Display for Newer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "host {} writes log format {}; this mascc reads up to {}: upgrade", self.host, self.format, self.reads)
    }
}

/// Why a batch was not applied (whole or in part).
#[derive(Debug, Clone, PartialEq)]
pub enum ApplyError {
    /// Its format is newer than this build reads: nothing of it applied.
    Newer(Newer),
    Msg(String),
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyError::Newer(n) => n.fmt(f),
            ApplyError::Msg(m) => f.write_str(m),
        }
    }
}

impl From<String> for ApplyError {
    fn from(m: String) -> Self {
        ApplyError::Msg(m)
    }
}

impl From<&str> for ApplyError {
    fn from(m: &str) -> Self {
        ApplyError::Msg(m.to_string())
    }
}

/// A string of a logged payload's `tool_response` longer than this is cut: the log carries what the apply needs (the
/// outcome, short outputs), not a file's whole text.
const MAX_RESPONSE_STRING: usize = 2048;

/// A hook event as this host recorded it, for its log.
pub(crate) struct HookEvent<'a> {
    pub agent: &'a str,
    pub payload: &'a Value,
    pub workspace: &'a Workspace,
    pub head: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub pre_state: Option<Value>,
    pub accesses: Option<&'a [AccessRecord]>,
    pub denied: Option<&'a str>,
    pub label: Option<&'a str>,
    pub task: Option<&'a str>,
    pub call: Option<i64>,
    pub ts: i64,
}

/// An SDK observation is already a completed call. Reuse the forwarded post format and
/// content filters. Omit source text, command inputs and responses from the payload.
pub fn record_observation(work: &mascc_stig_live::Work<'_>, at: &mascc_stig_live::Where, call: i64, tool: &str, accesses: &[AccessRecord], ts: i64) -> StoreResult<()> {
    let payload = json!({
        "session_id": work.session, "hook_event_name": "PostToolUse", "tool_name": tool,
        "tool_use_id": format!("sdk:{call}"), "tool_input": {}
    });
    record_hook(work.db, &HookEvent {
        agent: "sdk", payload: &payload, workspace: &work.workspace, head: at.head.as_deref(),
        branch: at.branch.as_deref(), pre_state: None, accesses: Some(accesses), denied: None,
        label: work.agent.as_deref(), task: work.task.as_deref(), call: Some(call), ts,
    })
}

/// Log a hook event, in the store transaction that recorded it: this host's entry; or, while another host's entry is
/// applied, that entry, as applied (its sequence number and clock).
pub(crate) fn record_hook(db: &SqliteStore, ev: &HookEvent) -> StoreResult<()> {
    if let Some(e) = slog::applying() {
        return slog::record_applied(db, &e);
    }
    let mut capture = Map::new();
    if let Some(p) = &ev.pre_state {
        capture.insert("preState".into(), p.clone());
    }
    if let Some(a) = ev.accesses {
        capture.insert("accesses".into(), serde_json::to_value(a).unwrap_or(Value::Null));
    }
    if let Some(d) = ev.denied {
        capture.insert("denied".into(), json!(d));
    }
    let work = match ev.call {
        Some(c) => match db.call_txn(c)? {
            Some(t) => slog::global_id(db, t)?,
            None => None,
        },
        None => None,
    };
    let w = ev.workspace;
    let body = json!({
        "args": ["--agent", ev.agent],
        "input": mascc_stig_core::json::stringify(&slim(ev.payload)),
        "head": ev.head,
        "branch": ev.branch,
        "capture": Value::Object(capture),
        "shown": shown_keys(db)?,
        "agentLabel": ev.label,
        "task": ev.task,
        "workspace": { "id": w.id, "kind": w.kind, "machine": w.machine, "locator": w.locator },
    });
    slog::append(db, KIND_HOOK, work.as_deref(), ev.ts, &body)?;
    Ok(())
}

/// The payload as logged: a long string of its `tool_response` cut (with `…`).
fn slim(p: &Value) -> Value {
    let mut p = p.clone();
    if let Some(Value::Object(r)) = p.get_mut("tool_response") {
        for v in r.values_mut() {
            if let Value::String(s) = v {
                if s.len() > MAX_RESPONSE_STRING {
                    let mut end = MAX_RESPONSE_STRING;
                    while !s.is_char_boundary(end) {
                        end -= 1;
                    }
                    *s = format!("{}…", &s[..end]);
                }
            }
        }
    }
    p
}

/// The warnings this event delivered (in this store transaction), as every host can find them: the session told,
/// the kind, the path, and the two works by global id.
fn shown_keys(db: &SqliteStore) -> StoreResult<Vec<Value>> {
    let mut st = db.conn().prepare(
        "SELECT n.recipient_session, n.kind, n.path, r.host || ':' || r.host_id, s.host || ':' || s.host_id
           FROM notification n LEFT JOIN txn r ON r.id = n.recipient_txn LEFT JOIN txn s ON s.id = n.source_txn
          WHERE n.delivered_rev = (SELECT rev FROM revision WHERE id = 1) ORDER BY n.id",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok(json!({ "session": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "path": r.get::<_, Option<String>>(2)?, "work": r.get::<_, Option<String>>(3)?, "other": r.get::<_, Option<String>>(4)? }))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// This store's undelivered notifications that another host's entry says its hook showed (see [`shown_keys`]).
pub(crate) fn shown_here(db: &SqliteStore, keys: &[Value]) -> StoreResult<Vec<i64>> {
    let mut out = vec![];
    for k in keys {
        let s = |f: &str| k.get(f).and_then(Value::as_str).map(str::to_string);
        let id: Option<i64> = db.one(
            "SELECT n.id FROM notification n LEFT JOIN txn r ON r.id = n.recipient_txn LEFT JOIN txn s ON s.id = n.source_txn
              WHERE n.recipient_session = ? AND n.kind = ? AND n.path IS ? AND n.delivered_at IS NULL
                AND (r.host || ':' || r.host_id) IS ? AND (s.host || ':' || s.host_id) IS ?
              ORDER BY n.id LIMIT 1",
            params![s("session"), s("kind"), s("path"), s("work"), s("other")],
        )?;
        if let Some(id) = id.filter(|i| !out.contains(i)) {
            out.push(id);
        }
    }
    Ok(out)
}

/// What applying a batch did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Applied {
    pub host: String,
    /// Entries applied now.
    pub applied: i64,
    /// Entries applied before (skipped).
    pub skipped: i64,
    /// The highest entry of the host applied in this store.
    pub last: i64,
    /// Entries of a kind this build doesn't know (a newer host's, under a format it reads): skipped, counted as applied
    /// in the host's order.
    pub unknown: i64,
}

impl Applied {
    pub fn to_json(&self) -> Value {
        json!({ "host": self.host, "applied": self.applied, "skipped": self.skipped, "last": self.last, "unknown": self.unknown })
    }
}

/// This store's log of `host` (this store's own when None) after `since`, as a batch: the header and the entries
/// (`events.jsonl`), each as its content policy lets it leave the host, at least `floor` (crate::content: under
/// `metadata`, no file content), never with this host's machine-local identifiers (crate::local_ids). None: nothing
/// after `since`.
pub fn export(ctx: &RepoContext, db: &SqliteStore, host: Option<&str>, since: i64, floor: &'static str) -> Result<(String, i64), String> {
    let host = match host {
        Some(h) => h.to_string(),
        None => slog::store_host(db).map_err(|e| e.to_string())?,
    };
    let locals = crate::local_ids::Locals::of(ctx, db);
    let es: Vec<Entry> = slog::entries(db, &host, since, i64::MAX).map_err(|e| e.to_string())?.into_iter().map(|e| crate::content::for_export(db, e, floor, &locals)).collect();
    let n = es.len() as i64;
    let (from, to) = (es.first().map_or(since, |e| e.seq), es.last().map_or(since, |e| e.seq));
    let hlc = es.iter().map(|e| e.hlc).max().unwrap_or(0);
    let mut text = json!({ "format": format_name(log_format()), "host": host, "from": from, "to": to, "hlc": hlc, "entries": n }).to_string();
    text.push('\n');
    for e in &es {
        text.push_str(&e.to_json().to_string());
        text.push('\n');
    }
    Ok((text, n))
}

/// Read a batch: its host and entries, checked (one host, in order, no gap). A batch of a newer format than this
/// process reads ([`log_format`]) is [`ApplyError::Newer`], its entries not read: its header's, or a `state` entry's
/// own `format` (a state is kept, and read, apart from the log).
pub fn parse_batch(text: &str) -> Result<(String, Vec<Entry>), ApplyError> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let header: Value = serde_json::from_str(lines.next().ok_or("the batch is empty")?).map_err(|e| format!("the header is not JSON: {e}"))?;
    let Some(format) = header.get("format").and_then(Value::as_str).and_then(format_of) else {
        return Err(format!("not a batch of mascc's log (its header's format is not {FORMAT_PREFIX}<n>)").into());
    };
    let host = header.get("host").and_then(Value::as_str).filter(|h| slog::valid_host(h)).ok_or("the header names no host")?.to_string();
    let reads = log_format();
    let newer = |format: i64| ApplyError::Newer(Newer { host: host.clone(), format, reads, from: header.get("from").and_then(Value::as_i64).unwrap_or(0) });
    if format > reads {
        return Err(newer(format));
    }
    let mut es = vec![];
    for (i, l) in lines.enumerate() {
        let v: Value = serde_json::from_str(l).map_err(|e| format!("entry {} is not JSON: {e}", i + 1))?;
        let e = Entry::from_json(&v).map_err(|m| format!("entry {}: {m}", i + 1))?;
        if e.host != host {
            return Err(format!("entry {} is of host {}, not of the batch's host {host}", i + 1, e.host).into());
        }
        if let Some(prev) = es.last().map(|p: &Entry| p.seq) {
            if e.seq != prev + 1 {
                return Err(format!("entry {} has seq {} after {prev}: a batch has no gap", i + 1, e.seq).into());
            }
        }
        es.push(e);
    }
    let n = header.get("entries").and_then(Value::as_i64);
    if n.is_some_and(|n| n != es.len() as i64) {
        return Err(format!("the header says {} entries and the batch has {} (cut short?)", n.unwrap_or(0), es.len()).into());
    }
    if let Some(f) = es.iter().filter(|e| e.kind == KIND_STATE).filter_map(|e| e.body.get("format").and_then(Value::as_i64)).max().filter(|f| *f > reads) {
        return Err(newer(f));
    }
    Ok((host, es))
}

/// Apply another host's batch to this store, entry by entry, each once and in order: an entry at or below the last
/// applied is skipped; one after a gap stops the apply (the entries missing must come first). A batch of this store's
/// own host is refused: a host writes only its own log, and has it. A batch of a newer format is not applied at all
/// ([`ApplyError::Newer`]); an entry of a kind this build doesn't know is skipped and counted.
pub fn apply(ctx: &RepoContext, db: &SqliteStore, text: &str) -> Result<Applied, ApplyError> {
    let (host, es) = parse_batch(text)?;
    let own = slog::store_host(db).map_err(|e| e.to_string())?;
    if host == own {
        return Err(format!("the batch is of this store's own host ({own}): a host applies only other hosts' logs").into());
    }
    let mut out = Applied { host: host.clone(), ..Default::default() };
    for e in es {
        let last = slog::last_seq(db, &host).map_err(|e| e.to_string())?;
        if e.seq <= last {
            out.skipped += 1;
            continue;
        }
        if e.seq != last + 1 {
            return Err(format!("entry {} of host {host} does not follow the last applied ({last}): apply the entries before it first", e.seq).into());
        }
        if !slog::KNOWN_KINDS.contains(&e.kind.as_str()) {
            // A kind a newer host added, which a reader may skip (else the format would be newer): kept in the log, so
            // the host's order goes on past it, and counted.
            db.with_tx(|db| slog::record_applied(db, &e)).map_err(|m| format!("entry {} of host {host}: {m}", e.seq))?;
            out.unknown += 1;
            continue;
        }
        apply_entry(ctx, db, &e).map_err(|m| format!("entry {} of host {host}: {m}", e.seq))?;
        out.applied += 1;
    }
    out.last = slog::last_seq(db, &host).map_err(|e| e.to_string())?;
    // Applied in full up to the batch's end: the host's clock then, which any later entry of it passes (two works of
    // one task, mascc_stig_store::join).
    let header: Option<Value> = text.lines().find(|l| !l.trim().is_empty()).and_then(|l| serde_json::from_str(l).ok());
    if let Some(h) = header.filter(|h| h.get("to").and_then(Value::as_i64).is_some_and(|to| to <= out.last)) {
        if let Some(hlc) = h.get("hlc").and_then(Value::as_i64) {
            db.with_tx(|db| mascc_stig_store::join::saw_clock(db, &host, hlc)).map_err(|e| e.to_string())?;
        }
    }
    Ok(out)
}

/// Two hosts attached one task before either knew of the other's work: the later work joins the earlier, as every
/// host decides it from the logs it applied (mascc_stig_store::join, spec/distributed.md "Two works of one task"). A
/// joined work this host continued: its session was superseded (its agent is told at its next event, and nothing more
/// of it is recorded), and its attachment closes once its work in progress is on the remote (crate::sync). After the
/// other hosts' logs were applied (a sync exchange, `sync apply`). The works joined.
pub fn join_works(db: &SqliteStore) -> Result<Vec<mascc_stig_store::join::Joined>, String> {
    let now = mascc_stig_core::clock::now_ms();
    db.with_tx(|db| mascc_stig_store::join::join_concurrent(db, now)).map_err(|e| e.to_string())
}

/// Apply one entry of another host.
pub fn apply_entry(ctx: &RepoContext, db: &SqliteStore, e: &Entry) -> Result<(), String> {
    match e.kind.as_str() {
        KIND_TXN => apply_txn(ctx, db, e),
        KIND_HOOK => apply_hook(ctx, db, e),
        KIND_STATE => crate::content::apply_state(ctx, db, e),
        k => Err(format!("unknown kind {k:?}")),
    }
}

/// A work's event: recorded as its host recorded it, then what it means here, as on one machine: an abort or expiry
/// tells the readers of its unlanded changes (and withdraws its undelivered warnings to others), a landing tells the open
/// works of this store what the new target means for them.
fn apply_txn(ctx: &RepoContext, db: &SqliteStore, e: &Entry) -> Result<(), String> {
    let kind = e.body.get("event").and_then(Value::as_str).unwrap_or_default().to_string();
    let imported = db
        .with_tx(|db| {
            let imp = slog::import(db, e)?;
            let id = imp.id;
            if imp.stale {
                slog::record_applied(db, e)?;
                return Ok(imp);
            }
            match kind.as_str() {
                "abort" => {
                    mascc_stig_store::lease::reader_notices(db, id, e.ts, true)?;
                }
                "expire" => {
                    mascc_stig_store::lease::reader_notices(db, id, e.ts, false)?;
                }
                _ => {}
            }
            slog::record_applied(db, e)?;
            Ok(imp)
        })
        .map_err(|e| e.to_string())?;
    if imported.stale {
        return Ok(());
    }
    let id = imported.id;
    // Another host continues this host's work now: its attachment here closes (the workspace is that host's now, so
    // the row stays), and this host's sessions of it were superseded with the entry.
    if let Some(from) = &imported.moved_from {
        if slog::store_host(db).is_ok_and(|me| &me == from) {
            if let Some(t) = db.get_txn(id).map_err(|e| e.to_string())? {
                if mascc_stig_git::attached::get(&ctx.data_dir, &t.workspace.id).is_some_and(|a| a.machine == mascc_stig_core::this_machine()) {
                    mascc_stig_git::attached::detach(&ctx.data_dir, &t.workspace.id);
                }
            }
        }
    }
    if kind == "commit" {
        if let Some(t) = db.get_txn(id).map_err(|e| e.to_string())? {
            let policy = mascc_stig_check::check::policy_for(ctx, None).unwrap_or_else(|_| mascc_stig_core::policy::default_policy());
            let detail = e.body.get("detail");
            let target = detail
                .and_then(|d| d.get("target"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| e.body.get("work").and_then(|w| w.get("workspace")).and_then(|w| w.get("target")).and_then(Value::as_str).map(str::to_string))
                .or_else(|| {
                    let setup = db.get_meta("target").ok().flatten();
                    let hints = mascc_stig_git::target::TargetHints { configured: policy.target.as_deref(), setup: setup.as_deref(), branch: t.branch.as_deref(), ..Default::default() };
                    mascc_stig_git::target::integration_target(&ctx.repo, &hints)
                });
            let Some(target) = target else { return Ok(()) };
            // Judged with the store's objects and haves too: the host may have landed it on the remote, and only a
            // `--refs-in` brought the commit here; not here yet, it waits for it (spec/distributed.md §5).
            let landed = detail.and_then(|d| d.get("landed")).and_then(Value::as_str);
            let (_, err) = mascc_stig_check::attached::landed_elsewhere(db, ctx, &t, landed, &target, &policy);
            if let Some(err) = err {
                crate::context::log_error(Some(&ctx.data_dir), &format!("applying host {}'s landing of {}: {err}", e.host, t.global_id()));
            }
        }
    }
    Ok(())
}

/// A hook event: applied as a coordinator applies a clone's forwarded event, from what its host worked out (the
/// payload, the HEAD and branch, the pre-state, the accesses), never reading its workspace.
fn apply_hook(ctx: &RepoContext, db: &SqliteStore, e: &Entry) -> Result<(), String> {
    // An event of a work another host continues now, made after the handoff by the host that gave it up: nothing here.
    if slog::stale(db, e).map_err(|e| e.to_string())? {
        return db.with_tx(|db| slog::record_applied(db, e)).map_err(|e| e.to_string());
    }
    let b = &e.body;
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let w = b.get("workspace").filter(|w| w.is_object()).ok_or("no `workspace`")?;
    let ws = Workspace {
        id: s(w, "id").ok_or("the workspace has no id")?,
        repository: mascc_stig_store::repository_of(db.path()),
        kind: s(w, "kind").unwrap_or_else(|| mascc_stig_core::workspace::GIT_WORKTREE.to_string()),
        machine: s(w, "machine").unwrap_or_else(|| e.host.clone()),
        locator: s(w, "locator").unwrap_or_default(),
    };
    let capture = b.get("capture").cloned().unwrap_or(Value::Null);
    let pre_state: Option<PreState> = match capture.get("preState") {
        None | Some(Value::Null) => None,
        Some(p) => Some(serde_json::from_value(p.clone()).map_err(|e| format!("`capture.preState`: {e}"))?),
    };
    let accesses: Option<Vec<AccessRecord>> = match capture.get("accesses") {
        None | Some(Value::Null) => None,
        Some(a) => Some(serde_json::from_value(a.clone()).map_err(|e| format!("`capture.accesses`: {e}"))?),
    };
    let shown_keys = b.get("shown").and_then(Value::as_array).cloned().unwrap_or_default();
    let f = Forwarded {
        seq: e.seq,
        args: b.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default(),
        input: s(b, "input").unwrap_or_default(),
        head: s(b, "head"),
        branch: s(b, "branch"),
        pre_state,
        accesses,
        denied: s(&capture, "denied"),
        sync: None,
        shown: vec![],
        shown_keys,
        shown_sizes: None,
        label: s(b, "agentLabel"),
        task: s(b, "task"),
        at: Some(e.ts),
    };
    slog::with_applying(e.clone(), || apply_forwarded(ctx, db, &ws, &f)).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(format: &str, entries: &[Value]) -> String {
        let mut t = json!({ "format": format, "host": "ha", "from": 1, "to": entries.len(), "hlc": 1, "entries": entries.len() }).to_string();
        t.push('\n');
        for e in entries {
            t.push_str(&e.to_string());
            t.push('\n');
        }
        t
    }

    fn entry(seq: i64, kind: &str, body: Value) -> Value {
        json!({ "host": "ha", "seq": seq, "hlc": seq, "ts": 1, "kind": kind, "work": null, "body": body })
    }

    #[test]
    fn the_format_is_the_number_of_the_header_s_name() {
        assert_eq!(format_name(LOG_FORMAT), FORMAT);
        assert_eq!(format_of(FORMAT), Some(LOG_FORMAT));
        assert_eq!(format_of("mascc-log/12"), Some(12));
        assert_eq!(format_of("mascc-log/0"), None);
        assert_eq!(format_of("mascc-log/x"), None);
        assert_eq!(format_of("other/1"), None);
    }

    #[test]
    fn a_batch_of_a_newer_format_is_not_read() {
        let es = [entry(1, KIND_TXN, json!({}))];
        assert!(parse_batch(&batch(FORMAT, &es)).is_ok());
        match parse_batch(&batch(&format_name(LOG_FORMAT + 1), &es)) {
            Err(ApplyError::Newer(n)) => {
                assert_eq!((n.host.as_str(), n.format, n.reads, n.from), ("ha", LOG_FORMAT + 1, LOG_FORMAT, 1));
                assert_eq!(n.to_string(), format!("host ha writes log format {}; this mascc reads up to {LOG_FORMAT}: upgrade", LOG_FORMAT + 1));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse_batch(&batch("not-mascc", &es)), Err(ApplyError::Msg(_))));
    }

    #[test]
    fn a_state_entry_of_a_newer_format_stops_its_batch_and_an_unknown_kind_is_read() {
        let newer = [entry(1, KIND_TXN, json!({})), entry(2, KIND_STATE, json!({ "format": LOG_FORMAT + 1 }))];
        assert!(matches!(parse_batch(&batch(FORMAT, &newer)), Err(ApplyError::Newer(n)) if n.format == LOG_FORMAT + 1));
        let current = [entry(1, KIND_STATE, json!({ "format": LOG_FORMAT })), entry(2, "later-kind", json!({}))];
        let (_, es) = parse_batch(&batch(FORMAT, &current)).unwrap();
        assert_eq!(es[1].kind, "later-kind");
        assert!(parse_batch(&batch(FORMAT, &[entry(1, "Not A Kind", json!({}))])).is_err());
    }
}
