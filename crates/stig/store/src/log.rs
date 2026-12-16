//! The host's event log (spec/distributed.md, spec/store.md §9): every host owns an append-only log of the events its
//! store records, and every store is the merge of all logs. This module keeps the store's side of it:
//!
//! - the store's **host** (`meta.host`, `$MASCC_MACHINE` of the process that made or migrated the store) and a work's
//!   **global id** `<host>:<id there>` (`txn.host`, `txn.host_id`);
//! - the **hybrid logical clock** (`revision.hlc`): `(wall ms << 16) + counter`, never less than any event recorded
//!   or applied ([`tick`]);
//! - the log itself (`event_log`): this host's entries, appended in the store transaction that records the event
//!   ([`append`]), and the entries applied from other hosts' logs, with their host's sequence number and clock
//!   ([`record_applied`]);
//! - the **work entries** (`txn`): every event of a work of this host (`txn_event`) is logged with the work as it is
//!   then ([`log_txn_event`]), and applied on another host by [`import_txn`]. A work of another host changes only
//!   through its host's log: this store derives none of its events ([`Mode`]).
//!
//! - a work's **current host** (`txn.current_host`, v19): the host that continues it now. One task key is one work
//!   across hosts: another host's attach of the task continues the work ([`take_over`]), which keeps its global id; its
//!   earlier host learns it from that host's log ([`import_txn`]) and stops treating the work as its own. A store
//!   records and logs the events of a work whose current host is its own host, and of no other.
//!
//! The hook entries (`hook`: the forwarded-event format, spec/grpc.md "The forwarding process") are made and applied
//! by mascc-stig-hooks (`log`), which knows the hook.

use crate::{SqliteStore, Store, StoreError, StoreResult};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::cell::RefCell;

/// The bits of a hybrid logical clock below its wall time (ms): the counter.
pub const HLC_SHIFT: u32 = 16;

/// An entry's kinds: a hook event (the forwarded-event format) and an event of a work (`txn_event`).
pub const KIND_HOOK: &str = "hook";
pub const KIND_TXN: &str = "txn";
/// A work's files as its host reports them under `sync.content: metadata` (paths, blob ids, hunks and the symbol lists
/// its host computed, never text): what other hosts judge it by instead of its work-in-progress commit.
pub const KIND_STATE: &str = "state";

/// One entry of a host's log.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub host: String,
    /// Its host's sequence number: 1, 2, 3, … with no gap.
    pub seq: i64,
    /// Its hybrid logical clock on its host.
    pub hlc: i64,
    /// Its wall time on its host (ms).
    pub ts: i64,
    /// [`KIND_HOOK`], [`KIND_TXN`], [`KIND_STATE`], or a kind this build doesn't know (skipped).
    pub kind: String,
    /// The global id of the work it is about, when known.
    pub work: Option<String>,
    pub body: Value,
}

impl Entry {
    /// As a line of a batch (`events.jsonl`, spec/distributed.md "The log format").
    pub fn to_json(&self) -> Value {
        json!({ "host": self.host, "seq": self.seq, "hlc": self.hlc, "ts": self.ts, "kind": self.kind, "work": self.work, "body": self.body })
    }

    /// From a line of a batch; the error names what is wrong.
    pub fn from_json(v: &Value) -> Result<Entry, String> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let i = |k: &str| v.get(k).and_then(Value::as_i64);
        let host = s("host").filter(|h| valid_host(h)).ok_or("`host` is missing or not a host name")?;
        let seq = i("seq").filter(|n| *n > 0).ok_or("`seq` is missing or not a positive integer")?;
        let hlc = i("hlc").filter(|n| *n >= 0).ok_or("`hlc` is missing or not an integer")?;
        let ts = i("ts").ok_or("`ts` is missing")?;
        // A kind this build doesn't know is read (a newer host's, under a format this build reads: spec/distributed.md
        // §3 "Versions"); applying skips it.
        let kind = s("kind").filter(|k| valid_kind(k)).ok_or("`kind` is missing or not a kind's name")?;
        let body = v.get("body").filter(|b| b.is_object()).cloned().ok_or("`body` is not an object")?;
        Ok(Entry { host, seq, hlc, ts, kind, work: s("work"), body })
    }
}

/// The kinds this build applies; an entry of another kind is skipped, and counted (spec/distributed.md §3 "Versions").
pub const KNOWN_KINDS: [&str; 3] = [KIND_HOOK, KIND_TXN, KIND_STATE];

/// Is `k` an entry kind's name: 1–32 of `[a-z0-9_-]`, starting with a letter (the known ones and any a later format adds).
pub fn valid_kind(k: &str) -> bool {
    (1..=32).contains(&k.len()) && k.starts_with(|c: char| c.is_ascii_lowercase()) && k.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Is `h` a host name: 1–64 of `[A-Za-z0-9._-]`, starting with a letter or digit, not ending in `.lock`, without `..`
/// (one safe git ref component, spec/distributed.md "Layout").
pub fn valid_host(h: &str) -> bool {
    let mut chars = h.chars();
    let Some(first) = chars.next() else { return false };
    h.len() <= 64 && first.is_ascii_alphanumeric() && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-') && !h.ends_with(".lock") && !h.contains("..")
}

/// What this thread is doing to the store, as the log sees it.
#[derive(Debug, Clone, Default)]
enum Mode {
    /// Recording its own events: a work of this host is logged; a work of another host is not changed.
    #[default]
    Own,
    /// Applying another host's hook entry: as [`Mode::Own`], and a work made now is that host's.
    Applying(Entry),
    /// Applying another host's work entry: its event is recorded as its host logged it, and not logged again.
    Importing,
}

thread_local! {
    static MODE: RefCell<Mode> = const { RefCell::new(Mode::Own) };
}

fn with_mode<T>(m: Mode, f: impl FnOnce() -> T) -> T {
    let before = MODE.with(|c| c.replace(m));
    let out = f();
    MODE.with(|c| c.replace(before));
    out
}

/// Run `f` recording a work's events without logging them (an event every host derives alike, crate::join).
pub(crate) fn recording_only<T>(f: impl FnOnce() -> T) -> T {
    with_mode(Mode::Importing, f)
}

/// Run `f` while applying another host's hook entry `e` (see [`applying`]).
pub fn with_applying<T>(e: Entry, f: impl FnOnce() -> T) -> T {
    with_mode(Mode::Applying(e), f)
}

/// The other host's hook entry this thread is applying, if any.
pub fn applying() -> Option<Entry> {
    MODE.with(|c| match &*c.borrow() {
        Mode::Applying(e) => Some(e.clone()),
        _ => None,
    })
}

fn importing() -> bool {
    MODE.with(|c| matches!(&*c.borrow(), Mode::Importing))
}

/// The store's host (`meta.host`); a store of an older version (not migrated yet): this machine.
pub fn store_host(db: &SqliteStore) -> StoreResult<String> {
    Ok(db.get_meta("host")?.filter(|h| !h.is_empty()).unwrap_or_else(|| mascc_stig_core::this_machine().to_string()))
}

/// Tick the store's hybrid logical clock for an event at wall time `wall_ms` (and, for an event applied from another
/// host, past its clock `seen`): the new value is more than the last one, than `seen`, and at least the wall time.
pub fn tick(db: &SqliteStore, wall_ms: i64, seen: Option<i64>) -> StoreResult<i64> {
    let last: i64 = db.one("SELECT hlc FROM revision WHERE id = 1", [])?.unwrap_or(0);
    let next = (last + 1).max(wall_ms.max(0) << HLC_SHIFT).max(seen.map_or(0, |s| s + 1));
    db.conn().execute("UPDATE revision SET hlc = ? WHERE id = 1", [next])?;
    Ok(next)
}

/// The store's clock now, without ticking it.
pub fn clock(db: &SqliteStore) -> StoreResult<i64> {
    Ok(db.one("SELECT hlc FROM revision WHERE id = 1", [])?.unwrap_or(0))
}

/// The highest sequence number of `host` in this store: for this host, its last entry; for another, the last applied.
pub fn last_seq(db: &SqliteStore, host: &str) -> StoreResult<i64> {
    Ok(db.one::<Option<i64>>("SELECT MAX(seq) FROM event_log WHERE host = ?", [host])?.flatten().unwrap_or(0))
}

/// Append an entry to this host's log, in the caller's store transaction: the next sequence number, and the clock
/// ticked for it.
pub fn append(db: &SqliteStore, kind: &str, work: Option<&str>, ts: i64, body: &Value) -> StoreResult<Entry> {
    // One unit also when the caller holds no store transaction (an event recorded by an autocommit statement): two
    // processes never take one sequence number, and the clock follows the sequence.
    atomically(db, || {
        let host = store_host(db)?;
        let seq = last_seq(db, &host)? + 1;
        let hlc = tick(db, ts, None)?;
        let e = Entry { host, seq, hlc, ts, kind: kind.to_string(), work: work.map(str::to_string), body: body.clone() };
        insert(db, &e)?;
        Ok(e)
    })
}

/// Run `f` as one unit: inside the caller's store transaction, as part of it; else in a store transaction of its own
/// (one revision, spec/store.md §5.1).
pub(crate) fn atomically<T>(db: &SqliteStore, f: impl FnOnce() -> StoreResult<T>) -> StoreResult<T> {
    if !db.conn().is_autocommit() {
        return f();
    }
    db.with_tx(|_| f())
}

/// Record an entry of another host's log as applied, in the store transaction that applied it: the clock moves past
/// its clock. An entry at or below the last applied is refused (it was applied already).
pub fn record_applied(db: &SqliteStore, e: &Entry) -> StoreResult<()> {
    let last = last_seq(db, &e.host)?;
    if e.seq != last + 1 {
        return Err(StoreError::Other(format!("entry {} of host {} does not follow the last applied ({last})", e.seq, e.host)));
    }
    tick(db, mascc_stig_core::clock::now_ms(), Some(e.hlc))?;
    insert(db, e)
}

fn insert(db: &SqliteStore, e: &Entry) -> StoreResult<()> {
    db.conn().execute(
        "INSERT INTO event_log (host, seq, hlc, ts, kind, work, body_json) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![e.host, e.seq, e.hlc, e.ts, e.kind, e.work, mascc_stig_core::json::stringify(&e.body)],
    )?;
    Ok(())
}

/// The entries of `host` after `since`, in order, at most `limit`.
pub fn entries(db: &SqliteStore, host: &str, since: i64, limit: i64) -> StoreResult<Vec<Entry>> {
    let mut st = db.conn().prepare("SELECT host, seq, hlc, ts, kind, work, body_json, body_zlib FROM event_log WHERE host = ? AND seq > ? ORDER BY seq LIMIT ?")?;
    let rows = st
        .query_map(params![host, since, limit], |r| {
            let body = read_body(r, 6)?;
            Ok(Entry { host: r.get(0)?, seq: r.get(1)?, hlc: r.get(2)?, ts: r.get(3)?, kind: r.get(4)?, work: r.get(5)?, body: serde_json::from_str(&body).unwrap_or(Value::Null) })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Is the work `txn_id` this host's to record (or unknown): is this host its current host? A work another host
/// continues changes only through that host's log.
pub fn is_own_txn(db: &SqliteStore, txn_id: i64) -> StoreResult<bool> {
    let host: Option<Option<String>> = db.one("SELECT COALESCE(current_host, host) FROM txn WHERE id = ?", [txn_id])?;
    match host.flatten() {
        None => Ok(true),
        Some(h) => Ok(h == store_host(db)?),
    }
}

/// The current host of a work no host continues: its host released it (`workspace release --task`), and the next
/// host that attaches its task continues it.
pub const RELEASED: &str = "";

/// The SQL of a work's current host, for the `txn` alias `t` (or none: `txn`'s own columns).
pub const CURRENT_SQL: &str = "COALESCE(current_host, host)";

/// The host that continues the work `txn_id` now ([`RELEASED`]: none), and the clock of the entry that made it so
/// (0: it never moved). None: no such work.
pub fn current_of(db: &SqliteStore, txn_id: i64) -> StoreResult<Option<(String, i64)>> {
    Ok(db
        .conn()
        .query_row("SELECT COALESCE(current_host, host, ''), COALESCE(current_hlc, 0) FROM txn WHERE id = ?", [txn_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .optional()?)
}

/// This host's attach of a task continues its open work `txn_id`, whichever host continued it before (spec/distributed.md
/// "A work's current host"): this host becomes its current host, so its events are recorded and logged here from now
/// on (the caller records the `attach` event, with `handoff: {from}`, which [`log_txn_event`] stamps with its clock).
/// Returns the host it was taken from (Some(`""`): released), or None when it was this host's already.
pub fn take_over(db: &SqliteStore, txn_id: i64) -> StoreResult<Option<String>> {
    let me = store_host(db)?;
    let Some((cur, _)) = current_of(db, txn_id)? else { return Ok(None) };
    if cur == me {
        return Ok(None);
    }
    db.conn().execute("UPDATE txn SET current_host = ? WHERE id = ?", params![me, txn_id])?;
    Ok(Some(cur))
}

/// This host releases its work `txn_id` (`workspace release --task`): no host continues it until one attaches its task
/// (this one too). Its `release` event is recorded and logged, with the work as it is then (current host none), and
/// stamped with that entry's clock. The caller makes sure the work is this host's.
pub fn release(db: &SqliteStore, txn_id: i64, ts: i64, detail: Option<&Value>) -> StoreResult<()> {
    atomically(db, || {
        db.conn().execute("UPDATE txn SET current_host = ? WHERE id = ?", params![RELEASED, txn_id])?;
        db.conn().execute("INSERT INTO txn_event (txn_id, kind, ts, detail_json) VALUES (?, 'release', ?, ?)", params![txn_id, ts, detail.map(mascc_stig_core::json::stringify)])?;
        log_txn_event(db, txn_id, "release", ts, detail)
    })
}

/// Is `e` (an entry of another host about a work) stale here: its work is continued by another host now, and the entry
/// came after that (by its clock)? Such an entry is the earlier host's, made before it learnt of the handoff: it is
/// recorded as applied and changes nothing (the work's earlier lines, from before the handoff, are applied as ever).
pub fn stale(db: &SqliteStore, e: &Entry) -> StoreResult<bool> {
    // A work joined into another (two hosts attached its task before either knew of the other's work): its host's
    // later entries are its log's, and change nothing here (crate::join).
    if crate::join::of_joined(db, e)? {
        return Ok(true);
    }
    let Some(t) = e.work.as_deref().map(|w| txn_of_global(db, w)).transpose()?.flatten() else { return Ok(false) };
    let Some((cur, hlc)) = current_of(db, t)? else { return Ok(false) };
    Ok(cur != e.host && e.hlc > hlc)
}

/// The global id of the work `txn_id` (`<host>:<id there>`), if it has one.
pub fn global_id(db: &SqliteStore, txn_id: i64) -> StoreResult<Option<String>> {
    let r: Option<(Option<String>, Option<i64>)> = db.conn().query_row("SELECT host, host_id FROM txn WHERE id = ?", [txn_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    Ok(match r {
        Some((Some(h), Some(i))) => Some(format!("{h}:{i}")),
        _ => None,
    })
}

/// Split a global id `<host>:<id>` (the host may contain no `:`).
pub fn parse_global(id: &str) -> Option<(&str, i64)> {
    let (h, n) = id.rsplit_once(':')?;
    let n = n.parse::<i64>().ok().filter(|n| *n > 0)?;
    valid_host(h).then_some((h, n))
}

/// This store's work of global id `id` (`<host>:<id there>`; a plain number: this store's own id).
pub fn txn_of_global(db: &SqliteStore, id: &str) -> StoreResult<Option<i64>> {
    if let Ok(n) = id.parse::<i64>() {
        return db.one("SELECT id FROM txn WHERE id = ?", [n]);
    }
    let Some((h, n)) = parse_global(id) else { return Ok(None) };
    db.one("SELECT id FROM txn WHERE host = ? AND host_id = ?", params![h, n])
}

/// A work as its host logs it with each of its events: its global id, its workspace, and its state then.
pub fn work_snapshot(db: &SqliteStore, txn_id: i64) -> StoreResult<Option<Value>> {
    let w: Option<String> = db.one(
        "SELECT json_object('id', t.host || ':' || t.host_id, 'branch', t.branch, 'baseCommit', t.base_commit, 'status', t.status,
                'beganAt', t.began_at, 'endedAt', t.ended_at, 'policy', t.policy, 'taskKey', t.task_key, 'content', COALESCE(t.content, 'full'),
                'currentHost', COALESCE(t.current_host, t.host),
                'workspace', json_object('id', w.id, 'kind', w.kind, 'machine', w.machine, 'locator', w.locator, 'branch', w.branch,
                  'baseCommit', w.base_commit, 'target', w.target, 'origin', w.origin, 'name', w.name, 'taskKey', w.task_key,
                  'createdAt', w.created_at, 'removedAt', w.removed_at, 'user', w.user))
           FROM txn t LEFT JOIN workspace w ON w.id = t.workspace_id WHERE t.id = ?",
        [txn_id],
    )?;
    Ok(w.and_then(|t| serde_json::from_str(&t).ok()))
}

/// What `insert_txn_event` does for the work `txn_id` (spec/distributed.md "The log"): record the event and log it
/// (a work of this host), record it only (an entry of another host being applied), or nothing (another host's work:
/// its events come from its log).
pub(crate) enum TxnWrite {
    RecordAndLog,
    Record,
    Skip,
}

pub(crate) fn txn_write(db: &SqliteStore, txn_id: i64) -> StoreResult<TxnWrite> {
    if importing() {
        return Ok(TxnWrite::Record);
    }
    Ok(if is_own_txn(db, txn_id)? { TxnWrite::RecordAndLog } else { TxnWrite::Skip })
}

/// Log the event `kind` of this host's work `txn_id`, with the work as it is now. An event that moved the work to
/// another current host (a takeover's `attach` with `handoff`, a `release`) stamps the work with the entry's clock.
pub(crate) fn log_txn_event(db: &SqliteStore, txn_id: i64, kind: &str, ts: i64, detail: Option<&Value>) -> StoreResult<()> {
    let Some(work) = work_snapshot(db, txn_id)? else { return Ok(()) };
    let id = work.get("id").and_then(Value::as_str).map(str::to_string);
    let e = append(db, KIND_TXN, id.as_deref(), ts, &json!({ "event": kind, "detail": detail, "work": work }))?;
    if kind == "release" || is_handoff(kind, detail) {
        db.conn().execute("UPDATE txn SET current_hlc = ? WHERE id = ?", params![e.hlc, txn_id])?;
    }
    Ok(())
}

/// Is a work's event `kind` (with `detail`) a host's takeover of it: an `attach` that continues the work of another
/// host (`handoff`)?
fn is_handoff(kind: &str, detail: Option<&Value>) -> bool {
    kind == "attach" && detail.and_then(|d| d.get("handoff")).is_some_and(|h| h.is_object())
}

/// The content policy this process gives the works it makes (`--content` of a command; spec/distributed.md §7).
static PROCESS_CONTENT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// This process's content policy (`--content`): beats `MASCC_SYNC_CONTENT` for the works it makes. Set once.
pub fn set_process_content(content: &'static str) {
    let _ = PROCESS_CONTENT.set(content);
}

/// The content policy this process asks for (`--content`, else `MASCC_SYNC_CONTENT`; an unreadable value: none, the
/// commands that take it report it), if any.
pub fn process_content() -> Option<&'static str> {
    PROCESS_CONTENT.get().copied().or_else(|| mascc_stig_core::policy::env_content().ok().flatten())
}

/// The content column of a work made now in `workspace`: `metadata` when this process asks for it or its workspace's
/// attach did; None (full) else, and for a work made for another host's entry (its host's log says).
pub(crate) fn content_for_new_work(db: &SqliteStore, workspace: &str) -> StoreResult<Option<&'static str>> {
    if applying().is_some() {
        return Ok(None);
    }
    let m = mascc_stig_core::policy::CONTENT_METADATA;
    Ok((process_content() == Some(m) || workspace_content(db, workspace)? == m).then_some(m))
}

/// The meta key of a workspace's content policy, as its attach set it (`workspace attach --content`,
/// `MASCC_SYNC_CONTENT`): the works it makes later (at their first hook event) take it.
pub fn workspace_content_key(workspace: &str) -> String {
    format!("content:{workspace}")
}

/// The content policy an attach recorded for `workspace` (`full` when none).
pub fn workspace_content(db: &SqliteStore, workspace: &str) -> StoreResult<&'static str> {
    Ok(if db.get_meta(&workspace_content_key(workspace))?.as_deref() == Some(mascc_stig_core::policy::CONTENT_METADATA) {
        mascc_stig_core::policy::CONTENT_METADATA
    } else {
        mascc_stig_core::policy::CONTENT_FULL
    })
}

/// Record `content` for `workspace` and its open works, only ever tightening (an attach with `full` leaves an
/// earlier `metadata`).
pub fn tighten_workspace_content(db: &SqliteStore, workspace: &str, content: &str) -> StoreResult<()> {
    if content != mascc_stig_core::policy::CONTENT_METADATA {
        return Ok(());
    }
    db.set_meta(&workspace_content_key(workspace), Some(mascc_stig_core::policy::CONTENT_METADATA))?;
    db.conn().execute("UPDATE txn SET content = 'metadata' WHERE workspace_id = ? AND status = 'open' AND content IS NOT 'metadata' AND COALESCE(current_host, host) IS (SELECT value FROM meta WHERE key = 'host')", [workspace])?;
    Ok(())
}

/// The content policy recorded for the work `txn_id` (`full` when none).
pub fn work_content(db: &SqliteStore, txn_id: i64) -> StoreResult<&'static str> {
    let c: Option<Option<String>> = db.one("SELECT content FROM txn WHERE id = ?", [txn_id])?;
    Ok(if c.flatten().as_deref() == Some(mascc_stig_core::policy::CONTENT_METADATA) { mascc_stig_core::policy::CONTENT_METADATA } else { mascc_stig_core::policy::CONTENT_FULL })
}

/// Record the content policy `content` for the work `txn_id`, only ever tightening it (`full` never undoes a
/// `metadata`). True when it changed.
pub fn tighten_content(db: &SqliteStore, txn_id: i64, content: &str) -> StoreResult<bool> {
    if content != mascc_stig_core::policy::CONTENT_METADATA {
        return Ok(false);
    }
    Ok(db.conn().execute("UPDATE txn SET content = 'metadata' WHERE id = ? AND content IS NOT 'metadata'", [txn_id])? > 0)
}

/// The meta key of the store's work-number floor: after `mascc sync adopt` continued its host's log, which another
/// store wrote, this store's works are numbered after that store's (`<host>:<id + floor>`), so no global id names two
/// works.
pub const HOST_ID_FLOOR: &str = "host_id_floor";

/// A work this store just made for itself (`id`) takes its global number: its own id, after the floor when the store
/// adopted a log ([`HOST_ID_FLOOR`]). A work made for another host's entry keeps that host's.
pub(crate) fn number_own_work(db: &SqliteStore, id: i64) -> StoreResult<()> {
    if host_for_new_work().is_some() {
        return Ok(());
    }
    let floor = db.get_meta(HOST_ID_FLOOR)?.and_then(|f| f.parse::<i64>().ok()).unwrap_or(0);
    if floor > 0 {
        db.conn().execute("UPDATE txn SET host_id = id + ?1 WHERE id = ?2 AND host = (SELECT value FROM meta WHERE key = 'host')", params![floor, id])?;
    }
    Ok(())
}

/// The host a work made now belongs to: while another host's hook entry is applied, that host (its id there comes with
/// its work entry); else none (this store's, by the `txn_host_insert` trigger).
pub(crate) fn host_for_new_work() -> Option<String> {
    applying().map(|e| e.host)
}

/// What applying another host's work entry did ([`import`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    /// This store's id of the work.
    pub id: i64,
    /// The entry is stale ([`stale`]: its host no longer continues the work): nothing changed.
    pub stale: bool,
    /// The entry moved the work to another current host (a takeover, a release): the host that continued it before
    /// here (this store's own host: it stops treating the work as its own).
    pub moved_from: Option<String>,
}

/// Apply another host's work entry `e` (in the caller's store transaction); this store's id of the work.
pub fn import_txn(db: &SqliteStore, e: &Entry) -> StoreResult<i64> {
    Ok(import(db, e)?.id)
}

/// Apply another host's work entry `e` (in the caller's store transaction): the work, found by its global id (or a
/// work this store made for it from that host's hook entry before its id came), made if new, brought to its state
/// then; then its event, recorded as its host recorded it. Does not record the entry as applied ([`record_applied`])
/// nor derive what the event means for other works (the caller does).
///
/// The entry's host must be the work's current host here, or take it over: an `attach` with `handoff` whose clock is
/// later than the entry that made the current host current (ties: the greater host id), so two hosts' takeovers end
/// the same on every host. A takeover (or a release: the current host's entry naming no current host) makes the
/// work's open sessions here superseded and moves its workspace to the host that continues it. An entry of a host
/// that no longer continues the work is stale: nothing changes.
pub fn import(db: &SqliteStore, e: &Entry) -> StoreResult<Imported> {
    let bad = |what: &str| StoreError::Other(format!("entry {} of host {}: {what}", e.seq, e.host));
    let work = e.body.get("work").filter(|w| w.is_object()).ok_or_else(|| bad("no `work`"))?;
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let i = |v: &Value, k: &str| v.get(k).and_then(Value::as_i64);
    let gid = s(work, "id").ok_or_else(|| bad("the work has no id"))?;
    let (host, host_id) = parse_global(&gid).ok_or_else(|| bad("the work's id is not <host>:<id>"))?;
    // The host the entry says continues the work (an older entry: its own host).
    let current = s(work, "currentHost").unwrap_or_else(|| host.to_string());
    let kind = s(&e.body, "event").ok_or_else(|| bad("no `event`"))?;
    // A host logs only the works it continues (and its release of one).
    if host != e.host && current != e.host && kind != "release" {
        return Err(bad("the work is another host's"));
    }
    let ws = work.get("workspace").filter(|w| w.is_object()).ok_or_else(|| bad("the work has no workspace"))?;
    let ws_id = s(ws, "id").ok_or_else(|| bad("the workspace has no id"))?;
    let detail = e.body.get("detail").filter(|d| !d.is_null());
    let (branch, status) = (s(work, "branch"), s(work, "status").unwrap_or_else(|| "open".to_string()));
    let found: Option<i64> = db.one("SELECT id FROM txn WHERE host = ? AND host_id = ?", params![host, host_id])?;
    let found = match found {
        Some(id) => Some(id),
        None if host == e.host => {
            // Made here from the host's hook entry, before its id came.
            let made: Option<i64> = db.one("SELECT id FROM txn WHERE host = ? AND host_id IS NULL AND workspace_id = ? AND branch IS ? ORDER BY id DESC LIMIT 1", params![host, ws_id, branch])?;
            if let Some(id) = made {
                db.conn().execute("UPDATE txn SET host_id = ? WHERE id = ?", params![host_id, id])?;
            }
            made
        }
        None => None,
    };
    // Who continues it here, and whether this entry may say what becomes of it.
    let mut moved_from = None;
    if let Some(id) = found {
        let (cur, cur_hlc) = current_of(db, id)?.unwrap_or_default();
        if cur != e.host {
            let later = (e.hlc, e.host.as_str()) > (cur_hlc, cur.as_str());
            if !(is_handoff(&kind, detail) && later) {
                return Ok(Imported { id, stale: true, moved_from: None });
            }
        }
        if cur != current {
            let (cur_ws,): (String,) = db.conn().query_row("SELECT workspace_id FROM txn WHERE id = ?", [id], |r| Ok((r.get(0)?,)))?;
            let set = if current == host { None } else { Some(current.as_str()) };
            db.conn().execute("UPDATE txn SET current_host = ?, current_hlc = ? WHERE id = ?", params![set, e.hlc, id])?;
            // Its sessions here are over: the host that continues it runs its next ones.
            db.conn().execute("UPDATE session SET ended_at = ?, end_reason = 'superseded' WHERE workspace_id = ? AND ended_at IS NULL", params![e.ts, cur_ws])?;
            moved_from = Some(cur);
        }
    }
    // The workspace, as the host that continues the work knows it: this store's repository; where it is now.
    db.conn().execute(
        "INSERT INTO workspace (id, repository, kind, machine, locator, branch, base_commit, target, origin, name, task_key, created_at, user)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO NOTHING",
        params![
            ws_id,
            crate::repository_of(db.path()),
            s(ws, "kind").unwrap_or_else(|| mascc_stig_core::workspace::GIT_WORKTREE.to_string()),
            s(ws, "machine").unwrap_or_else(|| e.host.clone()),
            s(ws, "locator").unwrap_or_default(),
            s(ws, "branch"),
            s(ws, "baseCommit"),
            s(ws, "target"),
            s(ws, "origin").unwrap_or_else(|| "seen".to_string()),
            s(ws, "name"),
            s(ws, "taskKey"),
            i(ws, "createdAt"),
            s(ws, "user"),
        ],
    )?;
    if host != e.host || moved_from.is_some() {
        // Where it is now: its machine, and its directory there when the entry says (an export never does: a locator
        // is machine-local, spec/distributed.md §7 "Machine-local identifiers"; a directory on another machine is none
        // of this one's).
        if let Some(m) = s(ws, "machine") {
            let l = s(ws, "locator").unwrap_or_default();
            db.conn().execute("UPDATE workspace SET machine = ?1, locator = ?2 WHERE id = ?3 AND (machine IS NOT ?1 OR locator IS NOT ?2)", params![m, l, ws_id])?;
        }
    }
    if let Some(removed) = i(ws, "removedAt") {
        db.conn().execute("UPDATE workspace SET removed_at = ? WHERE id = ? AND removed_at IS NULL", params![removed, ws_id])?;
    }
    let id = match found {
        Some(id) => id,
        None => {
            let set = if current == host { None } else { Some(current.as_str()) };
            let hlc = set.map(|_| e.hlc);
            db.conn().execute(
                "INSERT INTO txn (workspace_id, branch, base_commit, status, began_at, policy, task_key, host, host_id, current_host, current_hlc) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![ws_id, branch, s(work, "baseCommit"), status, i(work, "beganAt").unwrap_or(e.ts), s(work, "policy").unwrap_or_else(|| "branch".to_string()), s(work, "taskKey"), host, host_id, set, hlc],
            )?;
            db.conn().last_insert_rowid()
        }
    };
    // Its state then: only what changed is written (a time column written again would take a new revision).
    let (cur_ws, cur_branch, cur_status, cur_task): (String, Option<String>, String, Option<String>) =
        db.conn().query_row("SELECT workspace_id, branch, status, task_key FROM txn WHERE id = ?", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    if cur_ws != ws_id {
        db.conn().execute("UPDATE txn SET workspace_id = ? WHERE id = ?", params![ws_id, id])?;
    }
    if cur_branch != branch {
        db.conn().execute("UPDATE txn SET branch = ? WHERE id = ?", params![branch, id])?;
    }
    let task = s(work, "taskKey");
    if cur_task != task && task.is_some() {
        db.conn().execute("UPDATE txn SET task_key = ? WHERE id = ?", params![task, id])?;
    }
    // A work joined into another (crate::join) is never reopened by its host's entries made before it learnt of it.
    if cur_status != status && !(status == "open" && crate::join::joined_into(db, id)?.is_some()) {
        db.conn().execute("UPDATE txn SET status = ?, ended_at = ? WHERE id = ?", params![status, i(work, "endedAt"), id])?;
    }
    // Its content policy, as its host recorded it (only ever tightened).
    if let Some(c) = s(work, "content") {
        tighten_content(db, id, &c)?;
    }
    with_mode(Mode::Importing, || db.insert_txn_event(id, &kind, e.ts, detail))?;
    Ok(Imported { id, stale: false, moved_from })
}

const MAX_BODY: usize = 4 * 1024 * 1024;

/// Read the paired body_json and body_zlib columns, including during adoption.
pub fn read_body(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<String> {
    let Some(bytes) = row.get::<_, Option<Vec<u8>>>(index + 1)? else { return row.get(index) };
    unpack(&bytes).map_err(|e| rusqlite::Error::FromSqlConversionFailure(index + 1, rusqlite::types::Type::Blob, e.into()))
}

fn unpack(bytes: &[u8]) -> std::io::Result<String> {
    use std::io::Read;
    let mut text = String::new();
    flate2::read::GzDecoder::new(bytes).take(MAX_BODY as u64 + 1).read_to_string(&mut text)?;
    if text.len() > MAX_BODY {
        return Err(std::io::Error::other("oversized packed log body"));
    }
    Ok(text)
}

/// Lossless local packing. Compress off the write path, then replace only unchanged
/// rows in short transactions. Imported hooks stay queryable for delivery replay.
pub fn compact(db: &SqliteStore, host: &str) -> StoreResult<(usize, usize)> {
    use std::io::Write;
    if host != store_host(db)? {
        return Err(StoreError::Other("only the local log can be packed".into()));
    }
    let end = last_seq(db, host)?;
    let (mut since, mut count, mut saved) = (0i64, 0usize, 0usize);
    loop {
        let mut page = Vec::new();
        {
            let mut st = db.conn().prepare("SELECT seq, body_json FROM event_log WHERE host=?1 AND seq>?2 AND seq<=?3
                AND body_zlib IS NULL AND length(CAST(body_json AS BLOB)) BETWEEN 256 AND ?4 ORDER BY seq LIMIT 128")?;
            let mut rows = st.query(params![host, since, end, MAX_BODY as i64])?;
            let mut bytes = 0;
            while let Some(row) = rows.next()? {
                since = row.get(0)?;
                let text: String = row.get(1)?;
                bytes += text.len();
                page.push((since, text));
                if bytes >= MAX_BODY { break; }
            }
        }
        if page.is_empty() { break; }
        let mut packed = vec![];
        for (seq, text) in page {
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            let bytes = encoder.write_all(text.as_bytes()).and_then(|_| encoder.finish()).map_err(|e| StoreError::Other(e.to_string()))?;
            if bytes.len() + 32 >= text.len() { continue; }
            if unpack(&bytes).as_ref().ok() != Some(&text) {
                return Err(StoreError::Other(format!("log verification failed at {host}:{seq}")));
            }
            packed.push((seq, text, bytes));
        }
        if packed.is_empty() { continue; }
        let tx = db.conn().unchecked_transaction()?;
        for (seq, text, bytes) in packed {
            let n = tx.execute("UPDATE event_log SET body_json='null', body_zlib=?1 WHERE host=?2 AND seq=?3 AND body_json=?4 AND body_zlib IS NULL",
                params![bytes, host, seq, text])?;
            count += n;
            saved += n * (text.len() - bytes.len() - 4);
        }
        tx.commit()?;
    }
    Ok((count, saved))
}
