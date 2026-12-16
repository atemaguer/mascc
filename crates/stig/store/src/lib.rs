//! mascc-stig-store: the `Store` trait (the interface another backend would implement) and its SQLite implementation, with the schema
//! and migrations, every store operation, store revisions and transaction leases
//! (spec/store.md), the read queries of metrics and history, and
//! mascc-stig-core's `LiveStore`. The row shapes are mascc-stig-core's types; `FromRow` reads them.

pub mod history;
pub mod join;
pub mod land;
pub mod lease;
pub mod live;
pub mod log;
pub mod metrics;
pub mod rows;
pub mod shared;
pub mod sqlite;

pub use rows::*;
pub use sqlite::{inject_busy, SqliteStore, StoreOptions, SCHEMA_VERSION, STORE_BUSY_MS};

use mascc_stig_core::Workspace;
use rusqlite::{params, OptionalExtension};
use std::path::PathBuf;

#[derive(Debug)]
pub enum StoreError {
    /// The write lock was not free within the wait (SQLITE_BUSY): nothing of the transaction was recorded.
    /// `waited_ms`: the time actually waited; `out_of_time`: no wait at all, the deadline (the hook's) had passed.
    Busy { path: PathBuf, waited_ms: i64, out_of_time: bool },
    /// The store was written by a newer build (a higher schema version): this build must not write it.
    Newer { path: PathBuf, version: i64 },
    Sqlite(rusqlite::Error),
    Other(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Busy { path, waited_ms, out_of_time } => {
                let s = *waited_ms as f64 / 1000.0;
                let secs = if *waited_ms < 1000 { format!("{s:.1}") } else { format!("{s:.0}") };
                let how = if *out_of_time { "and this hook's time to wait for it had run out".to_string() } else { format!("for more than {secs} s") };
                write!(
                    f,
                    "the mascc store is busy: other mascc processes held its write lock {how}, so nothing was recorded; try again (store: {})",
                    path.display()
                )
            }
            StoreError::Newer { path, version } => write!(
                f,
                "the mascc store {} has schema version {version}, newer than this build's {}: it was written by a newer mascc; use that version",
                path.display(),
                SCHEMA_VERSION
            ),
            StoreError::Sqlite(e) => match e {
                rusqlite::Error::SqliteFailure(_, Some(m)) => f.write_str(m),
                e => write!(f, "{e}"),
            },
            StoreError::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(e)
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

/// The store's operations, as the hook, the commands and the SDK use them. Revisions order events; leases keep a
/// transaction's locks while its session renews them.
pub trait Store {
    /// Run `f` atomically, at one new store revision.
    fn transaction<T>(&self, f: impl FnOnce(&Self) -> StoreResult<T>) -> StoreResult<T>
    where
        Self: Sized;
    fn schema_version(&self) -> StoreResult<i64>;
    /// The revision of the last event the store recorded.
    fn current_revision(&self) -> StoreResult<i64>;
    fn get_meta(&self, key: &str) -> StoreResult<Option<String>>;
    fn set_meta(&self, key: &str, value: Option<&str>) -> StoreResult<()>;
    fn get_session(&self, id: &str) -> StoreResult<Option<SessionRow>>;
    fn get_txn(&self, id: i64) -> StoreResult<Option<TxnRow>>;
    /// Transactions by id, of one status and one workspace (its id) when given.
    fn list_txns(&self, status: Option<&str>, workspace: Option<&str>) -> StoreResult<Vec<TxnRow>>;
    /// The open transaction of (workspace, branch), opened on first use with `head` as its base. The workspace gets a
    /// row if it has none ([`Store::see_workspace`]).
    fn open_txn_for(&self, workspace: &Workspace, branch: Option<&str>, head: Option<&str>, ts: i64, task_key: Option<&str>) -> StoreResult<i64>;
    fn insert_txn_event(&self, txn_id: i64, kind: &str, ts: i64, detail: Option<&serde_json::Value>) -> StoreResult<()>;
    /// Close a transaction (committed / aborted) or move it to another status, logging the event.
    fn set_txn_status(&self, id: i64, status: &str, ts: i64, detail: Option<&serde_json::Value>) -> StoreResult<()>;
    fn insert_lifecycle(&self, session_id: Option<&str>, event: &str, ts: i64, detail: Option<&serde_json::Value>) -> StoreResult<()>;
    /// Queue a notification; false if one with the same dedupe_key exists.
    fn enqueue_notification(&self, n: &NewNotification) -> StoreResult<bool>;
    /// Renew a transaction's lease (at most once per tenth of the TTL): Some("renewed" | "reactivated"), or None.
    fn renew_lease(&self, txn_id: i64, now: i64, ttl_ms: i64) -> StoreResult<Option<&'static str>>;

    // ---- workspaces (src/store.ts recordWorkspace …)

    /// Record (or re-record) a workspace mascc created, adopted or was told about; a workspace re-created with the same
    /// id replaces the old record. `removed_at` is ignored: a recorded workspace is live.
    fn record_workspace(&self, w: &WorkspaceRow) -> StoreResult<()>;
    /// Give a workspace a row (origin 'seen') if it has none: before a transaction, a session, a call or an access
    /// names it by id.
    fn see_workspace(&self, workspace: &Workspace) -> StoreResult<()>;
    /// The live (not removed) record of a workspace (by id), if mascc created, adopted or was told about it.
    fn get_workspace(&self, id: &str) -> StoreResult<Option<WorkspaceRow>>;
    /// The row of a workspace (by id), whatever its origin, removed or not.
    fn find_workspace(&self, id: &str) -> StoreResult<Option<WorkspaceRow>>;
    /// Workspaces mascc created, adopted or was told about, by creation time; the removed ones too if
    /// `include_removed`.
    fn list_workspaces(&self, include_removed: bool) -> StoreResult<Vec<WorkspaceRow>>;
    /// Every workspace row, the ones only seen too, by id.
    fn all_workspaces(&self) -> StoreResult<Vec<WorkspaceRow>>;
    fn mark_workspace_removed(&self, id: &str, ts: i64) -> StoreResult<()>;
    /// The user who owns a workspace (None: the coordinator's own user, or no such workspace).
    fn workspace_user(&self, id: &str) -> StoreResult<Option<String>>;
    /// Set the user who owns a workspace (its row must exist).
    fn set_workspace_user(&self, id: &str, user: &str) -> StoreResult<()>;
    /// The highest forwarded event the coordinator applied for a workspace (0: none).
    fn forward_seq(&self, id: &str) -> StoreResult<i64>;
    /// Record that the forwarded event `seq` of a workspace was applied (inside the event's write transaction).
    fn set_forward_seq(&self, id: &str, seq: i64) -> StoreResult<()>;

    // ---- calls, resources, accesses (capture)

    /// Record a call at PreToolUse (pending); a second Pre for the same call_key updates ts_pre and pre_state_json.
    /// Returns the call id.
    fn insert_call_pre(&self, c: &CallPre) -> StoreResult<i64>;
    fn find_call(&self, call_key: &str) -> StoreResult<Option<FoundCall>>;
    /// End a call (PostToolUse, PostToolUseFailure, PermissionDenied).
    fn complete_call(&self, id: i64, end: &CallEnd) -> StoreResult<()>;
    /// The id of a resource, inserted on first use.
    fn upsert_resource(&self, r: &ResourceKey) -> StoreResult<i64>;
    /// Store an access of a call (its resource upserted). Returns the access id.
    fn insert_access(&self, call_id: i64, a: &AccessRecord) -> StoreResult<i64>;
    /// Store a raw hook payload.
    fn insert_raw(&self, r: &RawPayload) -> StoreResult<()>;
    fn get_call(&self, id: i64) -> StoreResult<Option<CallRow>>;
    /// The transaction of a call (`SELECT txn_id FROM call WHERE id = ?`): None if the call doesn't exist or has none.
    fn call_txn(&self, call_id: i64) -> StoreResult<Option<i64>>;
    fn get_access(&self, id: i64) -> StoreResult<Option<AccessRow>>;
    /// The accesses of a call, in order.
    fn call_accesses(&self, call_id: i64) -> StoreResult<Vec<AccessRow>>;
    /// The accesses of a transaction's calls, in order (access id).
    fn txn_accesses(&self, txn_id: i64) -> StoreResult<Vec<AccessRow>>;
    fn get_resource(&self, id: i64) -> StoreResult<Option<ResourceRow>>;
    /// The id of a resource, if it was ever recorded (no insert).
    fn find_resource(&self, r: &ResourceKey) -> StoreResult<Option<i64>>;

    // ---- transactions

    /// The newest open transaction of a workspace (by id), on any branch.
    fn open_txn_in(&self, workspace: &str) -> StoreResult<Option<TxnRow>>;
    /// The newest open transaction of (workspace, branch), without opening one (src/lease.ts openTxnOf).
    fn open_txn_on(&self, workspace: &str, branch: Option<&str>) -> StoreResult<Option<TxnRow>>;
    /// A transaction's events of the given kinds (all if empty), oldest first.
    fn txn_events(&self, txn_id: i64, kinds: &[&str]) -> StoreResult<Vec<TxnEventRow>>;
    /// A transaction's newest event of the given kinds (any if empty): `… ORDER BY id DESC LIMIT 1`.
    fn last_txn_event(&self, txn_id: i64, kinds: &[&str]) -> StoreResult<Option<TxnEventRow>>;
    /// A transaction's calls, in order.
    fn txn_calls(&self, txn_id: i64) -> StoreResult<Vec<CallRow>>;
    /// The transactions of a task (MASCC_TASK), in order (src/contention.ts txnsOfTask).
    fn txns_of_task(&self, task_key: &str) -> StoreResult<Vec<TxnRow>>;
    /// The live notices about other transactions' work delivered to a transaction (`coalesce_key LIKE 'live:%'`, with
    /// a source transaction and a path), oldest first.
    fn delivered_live_notices(&self, txn_id: i64) -> StoreResult<Vec<NotificationRow>>;

    // ---- notifications

    /// Undelivered notifications for a session, oldest first, at most `limit`; `deliverable`: without the withheld
    /// ones (detail.relevant false, src/live.ts).
    fn pending_notifications(&self, session: &str, limit: i64, deliverable: bool) -> StoreResult<Vec<NotificationRow>>;
    /// Mark notifications delivered (those not delivered yet), into `call_id`.
    fn mark_delivered(&self, ids: &[i64], ts: i64, call_id: Option<i64>) -> StoreResult<()>;
    /// Start tracking the notifications this thread delivers (a hook process: one delivery).
    fn track_deliveries(&self);
    /// Record the delivering hook's run time (ms, rounded as `Math.round`) on the notifications delivered since
    /// `track_deliveries`, and stop tracking them.
    fn record_hook_time(&self, hook_ms: f64) -> StoreResult<()>;
}

/// SQL: is the open transaction `t` (an alias of txn) expired? Its last `expire` event is newer than its last renewal.
pub fn expired_sql(t: &str) -> String {
    format!("EXISTS (SELECT 1 FROM txn_event ex WHERE ex.txn_id = {t}.id AND ex.kind = 'expire' AND ex.rev >= COALESCE({t}.lease_rev, 0))")
}

/// For display queries: `call`, `access` and `session` rows with their workspace's locator as a `workspace_root`
/// column (the directory, for the local kind). Use them as a table: `FROM {CALL_AT} call`.
pub const CALL_AT: &str = "(SELECT call.*, (SELECT w.locator FROM workspace w WHERE w.id = call.workspace_id) AS workspace_root FROM call)";
pub const ACCESS_AT: &str = "(SELECT access.*, (SELECT w.locator FROM workspace w WHERE w.id = access.workspace_id) AS workspace_root FROM access)";
pub const SESSION_AT: &str = "(SELECT session.*, (SELECT w.locator FROM workspace w WHERE w.id = session.workspace_id) AS workspace_root FROM session)";

/// The repository a store belongs to, as its workspaces name it: the name of the state directory the store is in
/// (`<project>-<id>`, spec/store.md §1.1).
pub fn repository_of(db_path: &std::path::Path) -> String {
    db_path.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Are the works `a` and `b` of one task key and of two hosts (by their global ids or their current hosts)?
fn one_task(db: &SqliteStore, a: i64, b: i64) -> StoreResult<bool> {
    let same: Option<i64> = db.one(
        "SELECT 1 FROM txn x JOIN txn y ON y.id = ? WHERE x.id = ? AND x.task_key IS NOT NULL AND x.task_key != '' AND x.task_key = y.task_key
            AND (x.host IS NOT y.host OR COALESCE(x.current_host, x.host) IS NOT COALESCE(y.current_host, y.host))",
        params![b, a],
    )?;
    Ok(same.is_some())
}

fn detail_text(d: Option<&serde_json::Value>) -> Option<String> {
    d.map(mascc_stig_core::json::stringify)
}

fn all<T: FromRow>(s: &SqliteStore, sql: &str, p: impl rusqlite::Params) -> StoreResult<Vec<T>> {
    let mut st = s.conn().prepare_cached(sql)?;
    let rows = st.query_map(p, T::from_row)?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn first<T: FromRow>(s: &SqliteStore, sql: &str, p: impl rusqlite::Params) -> StoreResult<Option<T>> {
    Ok(s.conn().prepare_cached(sql)?.query_row(p, T::from_row).optional()?)
}

thread_local! {
    /// The notifications marked delivered since `track_deliveries` (None: not tracking). Per thread, as src/store.ts
    /// keeps it per process: a hook process makes one delivery.
    static DELIVERED: std::cell::RefCell<Option<Vec<i64>>> = const { std::cell::RefCell::new(None) };
}

/// JavaScript's `Math.round` (halves round up, toward +∞).
fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

impl Store for SqliteStore {
    fn transaction<T>(&self, f: impl FnOnce(&Self) -> StoreResult<T>) -> StoreResult<T> {
        self.with_tx(f)
    }

    fn schema_version(&self) -> StoreResult<i64> {
        self.user_version()
    }

    fn current_revision(&self) -> StoreResult<i64> {
        Ok(self.one::<i64>("SELECT rev FROM revision WHERE id = 1", [])?.unwrap_or(0))
    }

    fn get_meta(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(self.one::<Option<String>>("SELECT value FROM meta WHERE key = ?", [key])?.flatten())
    }

    fn set_meta(&self, key: &str, value: Option<&str>) -> StoreResult<()> {
        match value {
            None => self.conn().execute("DELETE FROM meta WHERE key = ?", [key])?,
            Some(v) => self.conn().execute("INSERT INTO meta(key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value", [key, v])?,
        };
        Ok(())
    }

    fn get_session(&self, id: &str) -> StoreResult<Option<SessionRow>> {
        Ok(self.conn().query_row("SELECT * FROM session WHERE id = ?", [id], SessionRow::from_row).optional()?)
    }

    fn get_txn(&self, id: i64) -> StoreResult<Option<TxnRow>> {
        Ok(self.conn().query_row("SELECT * FROM txn_workspace WHERE id = ?", [id], TxnRow::from_row).optional()?)
    }

    fn list_txns(&self, status: Option<&str>, workspace: Option<&str>) -> StoreResult<Vec<TxnRow>> {
        let mut where_ = vec![];
        let mut args: Vec<&str> = vec![];
        if let Some(s) = status {
            where_.push("status = ?");
            args.push(s);
        }
        if let Some(w) = workspace {
            where_.push("workspace_id = ?");
            args.push(w);
        }
        let sql = format!("SELECT * FROM txn_workspace {} ORDER BY id", if where_.is_empty() { String::new() } else { format!("WHERE {}", where_.join(" AND ")) });
        let mut st = self.conn().prepare(&sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(args), TxnRow::from_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn open_txn_for(&self, workspace: &Workspace, branch: Option<&str>, head: Option<&str>, ts: i64, task_key: Option<&str>) -> StoreResult<i64> {
        let existing: Option<(i64, Option<String>)> = self
            .conn()
            .query_row(
                "SELECT id, task_key FROM txn WHERE workspace_id = ? AND branch IS ? AND status = 'open' ORDER BY id DESC LIMIT 1",
                params![workspace.id, branch],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, tk)) = existing {
            if let (Some(k), None) = (task_key.filter(|k| !k.is_empty()), tk) {
                self.conn().execute("UPDATE txn SET task_key = ? WHERE id = ?", params![k, id])?;
            }
            return Ok(id);
        }
        self.see_workspace(workspace)?;
        // A work made while another host's hook entry is applied is that host's (its id there comes with its work
        // entry, spec/distributed.md); else this store's host's (the trigger `txn_host_insert`).
        self.conn().execute(
            "INSERT INTO txn (workspace_id, branch, base_commit, status, began_at, task_key, host, content) VALUES (?, ?, ?, 'open', ?, ?, ?, ?)",
            params![workspace.id, branch, head, ts, task_key, log::host_for_new_work(), log::content_for_new_work(self, &workspace.id)?],
        )?;
        let id = self.conn().last_insert_rowid();
        log::number_own_work(self, id)?;
        self.insert_txn_event(id, "begin", ts, Some(&serde_json::json!({ "base_commit": head })))?;
        Ok(id)
    }

    fn insert_txn_event(&self, txn_id: i64, kind: &str, ts: i64, detail: Option<&serde_json::Value>) -> StoreResult<()> {
        let write = log::txn_write(self, txn_id)?;
        if matches!(write, log::TxnWrite::Skip) {
            return Ok(());
        }
        // The event and its entry in this host's log: one unit.
        log::atomically(self, || {
            self.conn().execute("INSERT INTO txn_event (txn_id, kind, ts, detail_json) VALUES (?, ?, ?, ?)", params![txn_id, kind, ts, detail_text(detail)])?;
            if matches!(write, log::TxnWrite::RecordAndLog) {
                log::log_txn_event(self, txn_id, kind, ts, detail)?;
            }
            Ok(())
        })
    }

    fn set_txn_status(&self, id: i64, status: &str, ts: i64, detail: Option<&serde_json::Value>) -> StoreResult<()> {
        // Another host's work: its status comes from its log.
        if matches!(log::txn_write(self, id)?, log::TxnWrite::Skip) {
            return Ok(());
        }
        let ended = (status == "committed" || status == "aborted").then_some(ts);
        self.conn().execute("UPDATE txn SET status = ?, ended_at = ? WHERE id = ?", params![status, ended, id])?;
        match status {
            "committed" => self.insert_txn_event(id, "commit", ts, detail),
            "aborted" => self.insert_txn_event(id, "abort", ts, detail),
            _ => Ok(()),
        }
    }

    fn insert_lifecycle(&self, session_id: Option<&str>, event: &str, ts: i64, detail: Option<&serde_json::Value>) -> StoreResult<()> {
        self.conn().execute("INSERT INTO lifecycle (session_id, event, ts, detail_json) VALUES (?, ?, ?, ?)", params![session_id, event, ts, detail_text(detail)])?;
        Ok(())
    }

    fn enqueue_notification(&self, n: &NewNotification) -> StoreResult<bool> {
        // Works of one task key on two hosts are that task's one attempt, seen twice: never warned against each other
        // (spec/distributed.md "A work's current host"). On one host, a retry is still told of its task's earlier
        // open work.
        if let (Some(r), Some(s)) = (n.recipient_txn, n.source_txn) {
            if r != s && one_task(self, r, s)? {
                return Ok(false);
            }
        }
        let changed = self.conn().execute(
            "INSERT INTO notification (recipient_session, recipient_txn, source_session, source_txn, source_call, kind, severity,
                                       path, message, detail_json, dedupe_key, coalesce_key, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(dedupe_key) DO NOTHING",
            params![
                n.recipient_session, n.recipient_txn, n.source_session, n.source_txn, n.source_call, n.kind, n.severity, n.path, n.message,
                n.detail_json, n.dedupe_key, n.coalesce_key, n.created_at
            ],
        )?;
        Ok(changed > 0)
    }

    fn renew_lease(&self, txn_id: i64, now: i64, ttl_ms: i64) -> StoreResult<Option<&'static str>> {
        let was: Option<i64> = self.one(&format!("SELECT {} AS expired FROM txn t WHERE t.id = ?", expired_sql("t")), [txn_id])?;
        let changed = self.conn().execute(
            "UPDATE txn SET lease_expires_at = ? WHERE id = ? AND status = 'open' AND (lease_expires_at IS NULL OR lease_expires_at < ?)",
            params![now + ttl_ms, txn_id, now + ttl_ms - ttl_ms / 10],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(Some(if was.unwrap_or(0) != 0 { "reactivated" } else { "renewed" }))
    }

    fn record_workspace(&self, w: &WorkspaceRow) -> StoreResult<()> {
        let ws = &w.workspace;
        self.conn().execute(
            "INSERT INTO workspace (id, repository, kind, machine, locator, owner, branch, base_commit, target, origin, name, task_key, created_at, removed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL)
             ON CONFLICT(id) DO UPDATE SET repository = excluded.repository, kind = excluded.kind, machine = excluded.machine, locator = excluded.locator,
               owner = excluded.owner, branch = excluded.branch, base_commit = excluded.base_commit, target = excluded.target, origin = excluded.origin,
               name = excluded.name, task_key = excluded.task_key, created_at = excluded.created_at, removed_at = NULL",
            params![ws.id, ws.repository, ws.kind, ws.machine, ws.locator, w.owner, w.branch, w.base_commit, w.target, w.origin, w.name, w.task_key, w.created_at],
        )?;
        Ok(())
    }

    fn see_workspace(&self, ws: &Workspace) -> StoreResult<()> {
        self.conn().execute(
            "INSERT INTO workspace (id, repository, kind, machine, locator, origin) VALUES (?, ?, ?, ?, ?, 'seen') ON CONFLICT(id) DO NOTHING",
            params![ws.id, ws.repository, ws.kind, ws.machine, ws.locator],
        )?;
        Ok(())
    }

    fn get_workspace(&self, id: &str) -> StoreResult<Option<WorkspaceRow>> {
        first(self, "SELECT * FROM workspace WHERE id = ? AND created_at IS NOT NULL AND removed_at IS NULL", [id])
    }

    fn find_workspace(&self, id: &str) -> StoreResult<Option<WorkspaceRow>> {
        first(self, "SELECT * FROM workspace WHERE id = ?", [id])
    }

    fn list_workspaces(&self, include_removed: bool) -> StoreResult<Vec<WorkspaceRow>> {
        let sql = format!("SELECT * FROM workspace WHERE created_at IS NOT NULL{} ORDER BY created_at", if include_removed { "" } else { " AND removed_at IS NULL" });
        all(self, &sql, [])
    }

    fn all_workspaces(&self) -> StoreResult<Vec<WorkspaceRow>> {
        all(self, "SELECT * FROM workspace ORDER BY id", [])
    }

    fn mark_workspace_removed(&self, id: &str, ts: i64) -> StoreResult<()> {
        self.conn().execute("UPDATE workspace SET removed_at = ? WHERE id = ? AND created_at IS NOT NULL AND removed_at IS NULL", params![ts, id])?;
        Ok(())
    }

    fn workspace_user(&self, id: &str) -> StoreResult<Option<String>> {
        Ok(self.one::<Option<String>>("SELECT user FROM workspace WHERE id = ?", [id])?.flatten())
    }

    fn set_workspace_user(&self, id: &str, user: &str) -> StoreResult<()> {
        self.conn().execute("UPDATE workspace SET user = ? WHERE id = ?", params![user, id])?;
        Ok(())
    }

    fn forward_seq(&self, id: &str) -> StoreResult<i64> {
        Ok(self.one::<i64>("SELECT forward_seq FROM workspace WHERE id = ?", [id])?.unwrap_or(0))
    }

    fn set_forward_seq(&self, id: &str, seq: i64) -> StoreResult<()> {
        self.conn().execute("UPDATE workspace SET forward_seq = MAX(forward_seq, ?) WHERE id = ?", params![seq, id])?;
        Ok(())
    }

    fn insert_call_pre(&self, c: &CallPre) -> StoreResult<i64> {
        self.conn().execute(
            "INSERT INTO call (call_key, tool_use_id, session_id, txn_id, tool_name, status, workspace_id, branch,
                               head_commit, cwd, ts_pre, input_json, pre_state_json, prompt_id)
             VALUES (?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(call_key) DO UPDATE SET ts_pre = excluded.ts_pre, pre_state_json = excluded.pre_state_json",
            params![
                c.call_key, c.tool_use_id, c.session_id, c.txn_id, c.tool_name, c.workspace_id, c.branch, c.head_commit, c.cwd, c.ts_pre, c.input_json,
                c.pre_state_json, c.prompt_id
            ],
        )?;
        Ok(self.one::<i64>("SELECT id FROM call WHERE call_key = ?", [&c.call_key])?.unwrap_or(0))
    }

    fn find_call(&self, call_key: &str) -> StoreResult<Option<FoundCall>> {
        first(self, "SELECT id, status, ts_pre, pre_state_json, head_commit FROM call WHERE call_key = ?", [call_key])
    }

    fn complete_call(&self, id: i64, end: &CallEnd) -> StoreResult<()> {
        self.conn()
            .execute("UPDATE call SET status = ?, ts_post = ?, duration_ms = ?, error = ? WHERE id = ?", params![end.status, end.ts_post, end.duration_ms, end.error, id])?;
        Ok(())
    }

    fn upsert_resource(&self, r: &ResourceKey) -> StoreResult<i64> {
        self.conn().execute(
            "INSERT INTO resource (kind, scope, path, symbol, facet, predicate) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
            params![r.kind, r.scope, r.path, r.symbol, r.facet, r.predicate],
        )?;
        self.find_resource(r)?.ok_or_else(|| StoreError::Other("resource not recorded".into()))
    }

    fn insert_access(&self, call_id: i64, a: &AccessRecord) -> StoreResult<i64> {
        let resource_id = a.resource.as_ref().map(|r| self.upsert_resource(r)).transpose()?;
        let detail = a.detail.as_ref().map(|d| mascc_stig_core::json::stringify(&serde_json::Value::Object(d.clone())));
        self.conn().execute(
            "INSERT INTO access (call_id, resource_id, mode, workspace_id, line_start, line_end, old_start, old_end,
                                 version_before, version_after, detail_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                call_id, resource_id, a.mode.as_str(), a.workspace_id, a.line_start, a.line_end, a.old_start, a.old_end, a.version_before, a.version_after,
                detail
            ],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    fn insert_raw(&self, r: &RawPayload) -> StoreResult<()> {
        self.conn().execute(
            "INSERT INTO raw_payload (call_id, session_id, event, tool_name, ts, json) VALUES (?, ?, ?, ?, ?, ?)",
            params![r.call_id, r.session_id, r.event, r.tool_name, r.ts, r.json],
        )?;
        Ok(())
    }

    fn get_call(&self, id: i64) -> StoreResult<Option<CallRow>> {
        first(self, "SELECT * FROM call WHERE id = ?", [id])
    }

    fn call_txn(&self, call_id: i64) -> StoreResult<Option<i64>> {
        Ok(self.one::<Option<i64>>("SELECT txn_id FROM call WHERE id = ?", [call_id])?.flatten())
    }

    fn get_access(&self, id: i64) -> StoreResult<Option<AccessRow>> {
        first(self, "SELECT * FROM access WHERE id = ?", [id])
    }

    fn call_accesses(&self, call_id: i64) -> StoreResult<Vec<AccessRow>> {
        all(self, "SELECT * FROM access WHERE call_id = ? ORDER BY id", [call_id])
    }

    fn txn_accesses(&self, txn_id: i64) -> StoreResult<Vec<AccessRow>> {
        all(self, "SELECT a.* FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ? ORDER BY a.id", [txn_id])
    }

    fn get_resource(&self, id: i64) -> StoreResult<Option<ResourceRow>> {
        first(self, "SELECT * FROM resource WHERE id = ?", [id])
    }

    fn find_resource(&self, r: &ResourceKey) -> StoreResult<Option<i64>> {
        Ok(self
            .conn()
            .prepare_cached("SELECT id FROM resource WHERE kind = ? AND scope = ? AND path = ? AND symbol = ? AND facet = ? AND predicate = ?")?
            .query_row(params![r.kind, r.scope, r.path, r.symbol, r.facet, r.predicate], |row| row.get(0))
            .optional()?)
    }

    fn open_txn_in(&self, workspace: &str) -> StoreResult<Option<TxnRow>> {
        first(self, "SELECT * FROM txn_workspace WHERE workspace_id = ? AND status = 'open' ORDER BY id DESC LIMIT 1", [workspace])
    }

    fn open_txn_on(&self, workspace: &str, branch: Option<&str>) -> StoreResult<Option<TxnRow>> {
        first(self, "SELECT * FROM txn_workspace WHERE workspace_id = ? AND branch IS ? AND status = 'open' ORDER BY id DESC LIMIT 1", params![workspace, branch])
    }

    fn txn_events(&self, txn_id: i64, kinds: &[&str]) -> StoreResult<Vec<TxnEventRow>> {
        let filter = if kinds.is_empty() { String::new() } else { format!(" AND kind IN ({})", kinds.iter().map(|_| "?").collect::<Vec<_>>().join(", ")) };
        let mut args: Vec<rusqlite::types::Value> = vec![txn_id.into()];
        args.extend(kinds.iter().map(|k| rusqlite::types::Value::Text(k.to_string())));
        all(self, &format!("SELECT * FROM txn_event WHERE txn_id = ?{filter} ORDER BY id"), rusqlite::params_from_iter(args))
    }

    fn last_txn_event(&self, txn_id: i64, kinds: &[&str]) -> StoreResult<Option<TxnEventRow>> {
        let filter = if kinds.is_empty() { String::new() } else { format!(" AND kind IN ({})", kinds.iter().map(|_| "?").collect::<Vec<_>>().join(", ")) };
        let mut args: Vec<rusqlite::types::Value> = vec![txn_id.into()];
        args.extend(kinds.iter().map(|k| rusqlite::types::Value::Text(k.to_string())));
        first(self, &format!("SELECT * FROM txn_event WHERE txn_id = ?{filter} ORDER BY id DESC LIMIT 1"), rusqlite::params_from_iter(args))
    }

    fn txn_calls(&self, txn_id: i64) -> StoreResult<Vec<CallRow>> {
        all(self, "SELECT * FROM call WHERE txn_id = ? ORDER BY id", [txn_id])
    }

    fn txns_of_task(&self, task_key: &str) -> StoreResult<Vec<TxnRow>> {
        all(self, "SELECT * FROM txn_workspace WHERE task_key = ? ORDER BY id", [task_key])
    }

    fn delivered_live_notices(&self, txn_id: i64) -> StoreResult<Vec<NotificationRow>> {
        all(
            self,
            "SELECT * FROM notification WHERE recipient_txn = ? AND delivered_at IS NOT NULL
               AND coalesce_key LIKE 'live:%' AND source_txn IS NOT NULL AND source_txn != ? AND path IS NOT NULL ORDER BY id",
            [txn_id, txn_id],
        )
    }

    fn pending_notifications(&self, session: &str, limit: i64, deliverable: bool) -> StoreResult<Vec<NotificationRow>> {
        let skip = if deliverable { " AND (detail_json IS NULL OR json_extract(detail_json, '$.relevant') IS NOT 0)" } else { "" };
        all(self, &format!("SELECT * FROM notification WHERE recipient_session = ? AND delivered_at IS NULL{skip} ORDER BY id LIMIT ?"), params![session, limit])
    }

    fn mark_delivered(&self, ids: &[i64], ts: i64, call_id: Option<i64>) -> StoreResult<()> {
        let mut st = self.conn().prepare_cached("UPDATE notification SET delivered_at = ?, delivered_call = ? WHERE id = ? AND delivered_at IS NULL")?;
        for &id in ids {
            if st.execute(params![ts, call_id, id])? > 0 {
                DELIVERED.with(|d| d.borrow_mut().as_mut().map(|v| v.push(id)));
            }
        }
        Ok(())
    }

    fn track_deliveries(&self) {
        DELIVERED.with(|d| *d.borrow_mut() = Some(Vec::new()));
    }

    fn record_hook_time(&self, hook_ms: f64) -> StoreResult<()> {
        let ids = DELIVERED.with(|d| d.borrow_mut().as_mut().map(std::mem::take).unwrap_or_default());
        if ids.is_empty() {
            return Ok(());
        }
        let mut st = self.conn().prepare_cached("UPDATE notification SET hook_ms = ? WHERE id = ?")?;
        for id in ids {
            st.execute(params![js_round(hook_ms), id])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
pub use rusqlite;
