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

use crate::context::RepoContext;
use crate::hook::{apply_forwarded, Forwarded};
use mascc_stig_core::types::{AccessRecord, PreState};
use mascc_stig_core::Workspace;
use mascc_stig_store::log::{self as slog, Entry, KIND_HOOK, KIND_STATE, KIND_TXN};
use mascc_stig_store::rusqlite::params;
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::{json, Map, Value};

/// The format of a batch's header.
pub const FORMAT: &str = "mascc-log/1";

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
}

impl Applied {
    pub fn to_json(&self) -> Value {
        json!({ "host": self.host, "applied": self.applied, "skipped": self.skipped, "last": self.last })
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
    let mut text = json!({ "format": FORMAT, "host": host, "from": from, "to": to, "hlc": hlc, "entries": n }).to_string();
    text.push('\n');
    for e in &es {
        text.push_str(&e.to_json().to_string());
        text.push('\n');
    }
    Ok((text, n))
}

/// Read a batch: its host and entries, checked (one host, in order, no gap).
pub fn parse_batch(text: &str) -> Result<(String, Vec<Entry>), String> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let header: Value = serde_json::from_str(lines.next().ok_or("the batch is empty")?).map_err(|e| format!("the header is not JSON: {e}"))?;
    if header.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return Err(format!("not a batch of mascc's log (its header's format is not {FORMAT:?})"));
    }
    let host = header.get("host").and_then(Value::as_str).filter(|h| slog::valid_host(h)).ok_or("the header names no host")?.to_string();
    let mut es = vec![];
    for (i, l) in lines.enumerate() {
        let v: Value = serde_json::from_str(l).map_err(|e| format!("entry {} is not JSON: {e}", i + 1))?;
        let e = Entry::from_json(&v).map_err(|m| format!("entry {}: {m}", i + 1))?;
        if e.host != host {
            return Err(format!("entry {} is of host {}, not of the batch's host {host}", i + 1, e.host));
        }
        if let Some(prev) = es.last().map(|p: &Entry| p.seq) {
            if e.seq != prev + 1 {
                return Err(format!("entry {} has seq {} after {prev}: a batch has no gap", i + 1, e.seq));
            }
        }
        es.push(e);
    }
    let n = header.get("entries").and_then(Value::as_i64);
    if n.is_some_and(|n| n != es.len() as i64) {
        return Err(format!("the header says {} entries and the batch has {} (cut short?)", n.unwrap_or(0), es.len()));
    }
    Ok((host, es))
}

/// Apply another host's batch to this store, entry by entry, each once and in order: an entry at or below the last
/// applied is skipped; one after a gap stops the apply (the entries missing must come first). A batch of this store's
/// own host is refused: a host writes only its own log, and has it.
pub fn apply(ctx: &RepoContext, db: &SqliteStore, text: &str) -> Result<Applied, String> {
    let (host, es) = parse_batch(text)?;
    let own = slog::store_host(db).map_err(|e| e.to_string())?;
    if host == own {
        return Err(format!("the batch is of this store's own host ({own}): a host applies only other hosts' logs"));
    }
    let mut out = Applied { host: host.clone(), ..Default::default() };
    for e in es {
        let last = slog::last_seq(db, &host).map_err(|e| e.to_string())?;
        if e.seq <= last {
            out.skipped += 1;
            continue;
        }
        if e.seq != last + 1 {
            return Err(format!("entry {} of host {host} does not follow the last applied ({last}): apply the entries before it first", e.seq));
        }
        apply_entry(ctx, db, &e).map_err(|m| format!("entry {} of host {host}: {m}", e.seq))?;
        out.applied += 1;
    }
    out.last = slog::last_seq(db, &host).map_err(|e| e.to_string())?;
    Ok(out)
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
/// tells the readers of its unlanded code (and withdraws its undelivered warnings to others), a landing tells the open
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
                    let hints = mascc_stig_git::target::TargetHints { configured: policy.target.as_deref(), branch: t.branch.as_deref(), ..Default::default() };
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
