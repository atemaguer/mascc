//! The SQLite backend: one file, WAL, a busy timeout, one writer at a time.
//!
//! Every write transaction starts with `BEGIN IMMEDIATE` (the write lock at once, so two writers never deadlock on an
//! upgrade) and then takes the tenant's next revision with `UPDATE ... RETURNING` on its `kernel_tenant` row, inside
//! the lock: revisions are gapless (a rollback undoes the increment) and in commit order (one writer at a time). A
//! reader reads in one read transaction, so the revision it reports and the rows it returns agree.
//!
//! The kernel's tables are prefixed `kernel_`, so the kernel can share a file with a component's own tables. The
//! kernel is itself a component (`kernel`, version [`KERNEL_VERSION`]) in `kernel_component`; `PRAGMA user_version`
//! is left to the file's owner.
//!
//! The pieces a store with its own schema needs are public: [`open_connection`] (pragmas), [`immediate`] (a write
//! transaction with the busy error), [`migrate_component`].

use crate::migrate::{Component, Migrated};
use crate::store::{
    check_limit, check_name, read_start, Event, Page, Record, RecordPage, Revision, Store, StoreConfig, StreamPage, Tenant,
    Transacted, Txn, TxnEnd,
};
use crate::{Error, Hint, LeaseBounds, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub use rusqlite;

/// How long a writer waits for the write lock by default.
pub const DEFAULT_BUSY: Duration = Duration::from_secs(30);

/// The kernel's own schema version (component `kernel`).
pub const KERNEL_VERSION: u32 = 1;

const KERNEL_V1: &str = "
CREATE TABLE IF NOT EXISTS kernel_tenant (
  tenant TEXT PRIMARY KEY,
  head   INTEGER NOT NULL,            -- the last committed revision
  oldest INTEGER NOT NULL DEFAULT 1   -- the oldest revision whose events are kept
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS kernel_revision (
  tenant TEXT NOT NULL,
  rev    INTEGER NOT NULL,
  at_ms  INTEGER NOT NULL,            -- the store's clock when the transaction began
  PRIMARY KEY (tenant, rev)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS kernel_record (
  tenant TEXT NOT NULL,
  tbl    TEXT NOT NULL,
  key    TEXT NOT NULL,
  value  BLOB NOT NULL,
  rev    INTEGER NOT NULL,            -- the revision that last set it
  PRIMARY KEY (tenant, tbl, key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS kernel_stream (
  tenant     TEXT NOT NULL,
  stream     TEXT NOT NULL,
  last_seq   INTEGER NOT NULL,
  oldest_seq INTEGER NOT NULL DEFAULT 1,
  PRIMARY KEY (tenant, stream)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS kernel_event (
  tenant TEXT NOT NULL,
  rev    INTEGER NOT NULL,
  idx    INTEGER NOT NULL,
  stream TEXT NOT NULL,
  seq    INTEGER NOT NULL,
  kind   TEXT NOT NULL,
  data   BLOB NOT NULL,
  at_ms  INTEGER NOT NULL,
  PRIMARY KEY (tenant, rev, idx)
) WITHOUT ROWID;
CREATE UNIQUE INDEX IF NOT EXISTS kernel_event_stream_idx ON kernel_event (tenant, stream, seq);
";

const COMPONENT_TABLE: &str = "CREATE TABLE IF NOT EXISTS kernel_component (
  component      TEXT PRIMARY KEY,
  version        INTEGER NOT NULL,
  migrated_at_ms INTEGER NOT NULL
) WITHOUT ROWID;";

fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
}

fn busy_or(e: rusqlite::Error, since: Instant) -> Error {
    if is_busy(&e) {
        Error::Busy { waited_ms: since.elapsed().as_millis() as u64 }
    } else {
        Error::Sqlite(e)
    }
}

fn to_i64(v: u64) -> Result<i64> {
    i64::try_from(v).map_err(|_| Error::Invalid(format!("{v} is out of range")))
}

fn rev_of(v: i64) -> Revision {
    v.max(0) as Revision
}

/// Open `path` (creating it) with the kernel's pragmas: the busy timeout first (switching to WAL takes a lock another
/// process may hold), WAL, `synchronous = NORMAL`.
pub fn open_connection(path: &Path, busy: Duration) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(busy)?;
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        let _: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    }
    conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
    Ok(conn)
}

/// Run `f` in a `BEGIN IMMEDIATE` transaction on `conn`: commit if it returns Ok, roll back if not. A lock not free
/// within the busy timeout is [`Error::Busy`]. A transaction left open on `conn` (a panic in a body) is dropped first.
pub fn immediate<T>(conn: &Connection, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    if !conn.is_autocommit() {
        // A transaction left open (a panic in a body): drop it rather than nest.
        let _ = conn.execute_batch("ROLLBACK");
    }
    immediate_with(conn, f, |e| e)
}

/// [`immediate`] for a caller with its own error type: `f`'s error comes out as is (after the rollback), and a failed
/// `BEGIN IMMEDIATE` or `COMMIT` comes out as `map(`[`Error::Busy`] or [`Error::Sqlite`]`)`. Unlike [`immediate`], a
/// transaction already open on `conn` is not dropped: `BEGIN` fails (SQLite does not nest transactions).
pub fn immediate_with<T, E>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> std::result::Result<T, E>,
    map: impl FnOnce(Error) -> E,
) -> std::result::Result<T, E> {
    let since = Instant::now();
    if let Err(e) = conn.execute_batch("BEGIN IMMEDIATE") {
        return Err(map(busy_or(e, since)));
    }
    match f(conn) {
        Ok(v) => match conn.execute_batch("COMMIT") {
            Ok(()) => Ok(v),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(map(busy_or(e, since)))
            }
        },
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Run `f` holding an exclusive lock on `file`, an SQLite file used only as a mutex between processes (`BEGIN
/// EXCLUSIVE` on a connection of its own), waiting up to `wait` for it: [`Error::Busy`] if another process held it
/// longer. The lock is released when `f` returns.
pub fn with_file_lock<T>(file: &Path, wait: Duration, f: impl FnOnce() -> T) -> Result<T> {
    let lock = Connection::open(file)?;
    lock.busy_timeout(wait)?;
    let since = Instant::now();
    lock.execute_batch("BEGIN EXCLUSIVE").map_err(|e| busy_or(e, since))?;
    let out = f();
    let _ = lock.execute_batch("ROLLBACK");
    Ok(out)
}

/// Where a component's version is kept in an SQLite file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSlot {
    /// Its row in `kernel_component` (created on the first migration). The default, for every component of a file
    /// the kernel owns.
    Table,
    /// `PRAGMA user_version`: for the one component that owns the file and publishes `user_version` as its schema
    /// version (mascc-stig-store's awareness schema). Nothing is written to `kernel_component`, and no kernel table is
    /// created, so a file of that component alone stays exactly as the component defines it.
    UserVersion,
}

fn component_version(conn: &Connection, name: &str) -> Result<u32> {
    match conn.query_row("SELECT version FROM kernel_component WHERE component = ?", [name], |r| r.get::<_, i64>(0)).optional() {
        Ok(v) => Ok(v.unwrap_or(0) as u32),
        Err(rusqlite::Error::SqliteFailure(_, Some(m))) if m.contains("no such table") => Ok(0),
        Err(e) => Err(e.into()),
    }
}

/// The version of `name` recorded in `slot` (0: never migrated).
pub fn component_version_in(conn: &Connection, name: &str, slot: VersionSlot) -> Result<u32> {
    match slot {
        VersionSlot::Table => component_version(conn, name),
        VersionSlot::UserVersion => {
            let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            u32::try_from(v).map_err(|_| Error::Corrupt(format!("user_version {v} is not a component version")))
        }
    }
}

/// Bring `component` to its latest version on `conn`, in one write transaction that reads the version again under
/// the lock (another process may have migrated). `now_ms` is recorded with the version.
pub fn migrate_component(conn: &Connection, component: &Component<Connection>, now_ms: i64) -> Result<Migrated> {
    migrate_component_in(conn, component, VersionSlot::Table, now_ms)
}

/// [`migrate_component`] with the version kept in `slot`. Each step runs and then records its version, in the one
/// write transaction (`BEGIN IMMEDIATE`, not dropping a transaction already open: that is an error). A store ahead of
/// the build is [`Error::NewerComponent`], before and under the lock; a busy lock is [`Error::Busy`].
pub fn migrate_component_in(conn: &Connection, component: &Component<Connection>, slot: VersionSlot, now_ms: i64) -> Result<Migrated> {
    component.validate()?;
    let seen = component_version_in(conn, &component.name, slot)?;
    component.pending(seen)?;
    if seen == component.latest() {
        return Ok(Migrated { component: component.name.clone(), from: seen, to: seen });
    }
    if slot == VersionSlot::Table && !conn.is_autocommit() {
        // As in `immediate`: a transaction left open (a panic in a body) is dropped rather than nested.
        let _ = conn.execute_batch("ROLLBACK");
    }
    immediate_with(
        conn,
        |c| {
            if slot == VersionSlot::Table {
                c.execute_batch(COMPONENT_TABLE)?;
            }
            let from = component_version_in(c, &component.name, slot)?;
            for m in component.pending(from)? {
                (m.up)(c)?;
                match slot {
                    VersionSlot::Table => {
                        c.execute(
                            "INSERT INTO kernel_component (component, version, migrated_at_ms) VALUES (?1, ?2, ?3)
                             ON CONFLICT (component) DO UPDATE SET version = excluded.version, migrated_at_ms = excluded.migrated_at_ms",
                            params![component.name, m.version, now_ms],
                        )?;
                    }
                    VersionSlot::UserVersion => c.execute_batch(&format!("PRAGMA user_version = {}", m.version))?,
                }
            }
            Ok(Migrated { component: component.name.clone(), from, to: component.latest() })
        },
        |e| e,
    )
}

impl Component<Connection> {
    /// Add the next version as a batch of SQL.
    pub fn sql(self, name: impl Into<String>, sql: &'static str) -> Component<Connection> {
        self.migration(name, move |c: &Connection| c.execute_batch(sql).map_err(Error::from))
    }
}

/// The kernel's own component.
pub fn kernel_component() -> Component<Connection> {
    Component::new("kernel").sql("records, streams, events, revisions per tenant", KERNEL_V1)
}

/// The SQLite store. One connection, used by one thread at a time; several stores (processes) may share a file.
pub struct SqliteStore {
    conn: Mutex<Connection>,
    path: PathBuf,
    config: StoreConfig,
    hint: Hint,
}

impl SqliteStore {
    /// Open (create, migrate the kernel's tables) the store at `path`, waiting up to [`DEFAULT_BUSY`] for locks.
    pub fn open(path: &Path, config: StoreConfig) -> Result<SqliteStore> {
        SqliteStore::open_with(path, config, DEFAULT_BUSY)
    }

    pub fn open_with(path: &Path, config: StoreConfig, busy: Duration) -> Result<SqliteStore> {
        let conn = open_connection(path, busy)?;
        migrate_component(&conn, &kernel_component(), config.clock.now_ms())?;
        Ok(SqliteStore { conn: Mutex::new(conn), path: path.to_path_buf(), config, hint: Hint::new() })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Bring a component's own tables to its latest version.
    pub fn migrate(&self, component: &Component<Connection>) -> Result<Migrated> {
        if component.name == "kernel" {
            return Err(Error::Invalid("the component name kernel is the kernel's".to_string()));
        }
        migrate_component(&self.conn(), component, self.config.clock.now_ms())
    }

    /// The connection, for a component's own queries. Hold it briefly: every operation of this store waits for it.
    pub fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `f` in a read transaction (one snapshot).
    fn reading<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.conn();
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        conn.execute_batch("BEGIN")?;
        let out = f(&conn);
        let _ = conn.execute_batch("COMMIT");
        out
    }
}

fn head_of(c: &Connection, tenant: &Tenant) -> Result<(Revision, Revision)> {
    let row: Option<(i64, i64)> = c
        .prepare_cached("SELECT head, oldest FROM kernel_tenant WHERE tenant = ?")?
        .query_row([tenant.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(row.map(|(h, o)| (rev_of(h), rev_of(o))).unwrap_or((0, 1)))
}

fn event_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        revision: rev_of(r.get(0)?),
        index: r.get::<_, i64>(1)? as u32,
        stream: r.get(2)?,
        seq: rev_of(r.get(3)?),
        kind: r.get(4)?,
        data: r.get(5)?,
        time_ms: r.get(6)?,
    })
}

const EVENT_COLS: &str = "rev, idx, stream, seq, kind, data, at_ms";

fn record_of(table: &str, r: &rusqlite::Row<'_>) -> rusqlite::Result<Record> {
    Ok(Record { table: table.to_string(), key: r.get(0)?, value: r.get(1)?, revision: rev_of(r.get(2)?) })
}

fn scan_sql(c: &Connection, tenant: &Tenant, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<Record>> {
    let mut st = c.prepare_cached(
        "SELECT key, value, rev FROM kernel_record
          WHERE tenant = ?1 AND tbl = ?2 AND key >= ?3 AND substr(key, 1, length(?3)) = ?3 AND (?4 IS NULL OR key > ?4)
          ORDER BY key LIMIT ?5",
    )?;
    let rows = st.query_map(params![tenant.as_str(), table, prefix, after, limit as i64], |r| record_of(table, r))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn get_sql(c: &Connection, tenant: &Tenant, table: &str, key: &str) -> Result<Option<Record>> {
    Ok(c.prepare_cached("SELECT key, value, rev FROM kernel_record WHERE tenant = ?1 AND tbl = ?2 AND key = ?3")?
        .query_row(params![tenant.as_str(), table, key], |r| record_of(table, r))
        .optional()?)
}

struct SqliteTxn<'a> {
    conn: &'a Connection,
    tenant: &'a Tenant,
    rev: Revision,
    now: i64,
    bounds: LeaseBounds,
    index: u32,
}

impl Txn for SqliteTxn<'_> {
    fn tenant(&self) -> &Tenant {
        self.tenant
    }
    fn revision(&self) -> Revision {
        self.rev
    }
    fn now_ms(&self) -> i64 {
        self.now
    }
    fn lease_bounds(&self) -> LeaseBounds {
        self.bounds
    }
    fn as_dyn(&mut self) -> &mut dyn Txn {
        self
    }

    fn get_raw(&mut self, table: &str, key: &str) -> Result<Option<Record>> {
        get_sql(self.conn, self.tenant, table, key)
    }

    fn scan_raw(&mut self, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<Record>> {
        scan_sql(self.conn, self.tenant, table, prefix, after, limit)
    }

    fn put_raw(&mut self, table: &str, key: &str, value: &[u8]) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO kernel_record (tenant, tbl, key, value, rev) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (tenant, tbl, key) DO UPDATE SET value = excluded.value, rev = excluded.rev",
            )?
            .execute(params![self.tenant.as_str(), table, key, value, to_i64(self.rev)?])?;
        Ok(())
    }

    fn delete_raw(&mut self, table: &str, key: &str) -> Result<bool> {
        let n = self
            .conn
            .prepare_cached("DELETE FROM kernel_record WHERE tenant = ?1 AND tbl = ?2 AND key = ?3")?
            .execute(params![self.tenant.as_str(), table, key])?;
        Ok(n > 0)
    }

    fn last_seq_raw(&mut self, stream: &str) -> Result<u64> {
        let v: Option<i64> = self
            .conn
            .prepare_cached("SELECT last_seq FROM kernel_stream WHERE tenant = ?1 AND stream = ?2")?
            .query_row(params![self.tenant.as_str(), stream], |r| r.get(0))
            .optional()?;
        Ok(rev_of(v.unwrap_or(0)))
    }

    fn append_raw(&mut self, stream: &str, kind: &str, data: &[u8]) -> Result<u64> {
        let seq: i64 = self
            .conn
            .prepare_cached(
                "INSERT INTO kernel_stream (tenant, stream, last_seq) VALUES (?1, ?2, 1)
                 ON CONFLICT (tenant, stream) DO UPDATE SET last_seq = last_seq + 1 RETURNING last_seq",
            )?
            .query_row(params![self.tenant.as_str(), stream], |r| r.get(0))?;
        self.conn
            .prepare_cached(&format!("INSERT INTO kernel_event (tenant, {EVENT_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"))?
            .execute(params![self.tenant.as_str(), to_i64(self.rev)?, self.index, stream, seq, kind, data, self.now])?;
        self.index += 1;
        Ok(rev_of(seq))
    }

    fn clear_stream_raw(&mut self, stream: &str) -> Result<u64> {
        let n = self
            .conn
            .prepare_cached("DELETE FROM kernel_event WHERE tenant = ?1 AND stream = ?2 AND rev < ?3")?
            .execute(params![self.tenant.as_str(), stream, to_i64(self.rev)?])?;
        Ok(n as u64)
    }
}

impl Store for SqliteStore {
    fn backend(&self) -> &'static str {
        "sqlite"
    }

    fn now_ms(&self) -> i64 {
        self.config.clock.now_ms()
    }

    fn hint(&self) -> &Hint {
        &self.hint
    }

    fn transact(&self, tenant: &Tenant, body: &mut dyn FnMut(&mut dyn Txn) -> Result<TxnEnd>) -> Result<Transacted> {
        let conn = self.conn();
        // A body's rollback travels out of `immediate` as an error (so it rolls back), its output kept aside.
        let rolled = std::cell::RefCell::new(None);
        let res = immediate(&conn, |c| {
            let now = self.config.clock.now_ms();
            let rev: i64 = c
                .prepare_cached(
                    "INSERT INTO kernel_tenant (tenant, head) VALUES (?1, 1)
                     ON CONFLICT (tenant) DO UPDATE SET head = head + 1 RETURNING head",
                )?
                .query_row([tenant.as_str()], |r| r.get(0))?;
            c.prepare_cached("INSERT INTO kernel_revision (tenant, rev, at_ms) VALUES (?1, ?2, ?3)")?.execute(params![tenant.as_str(), rev, now])?;
            let mut txn = SqliteTxn { conn: c, tenant, rev: rev_of(rev), now, bounds: self.config.lease, index: 0 };
            match body(&mut txn)? {
                TxnEnd::Commit(out) => Ok(Transacted { revision: Some(rev_of(rev)), output: out }),
                TxnEnd::Rollback(out) => {
                    *rolled.borrow_mut() = Some(out);
                    Err(Error::Invalid("rolled back".to_string()))
                }
            }
        });
        drop(conn);
        match res {
            Ok(t) => {
                self.hint.notify(tenant);
                Ok(t)
            }
            Err(e) => match rolled.into_inner() {
                Some(out) => Ok(Transacted { revision: None, output: out }),
                None => Err(e),
            },
        }
    }

    fn touch_lease(&self, tenant: &Tenant, name: &str, token: Revision, ttl: Option<Duration>) -> Result<crate::Lease> {
        let conn = self.conn();
        immediate(&conn, |c| {
            let stored = get_sql(c, tenant, crate::lease::LEASE_TABLE, name)?;
            let now = self.config.clock.now_ms();
            let (l, v) = crate::lease::touched(name, stored.as_ref().map(|r| r.value.as_slice()), token, now, &self.config.lease, ttl)?;
            // The value only: the record keeps its revision, and the tenant's head does not move.
            c.prepare_cached("UPDATE kernel_record SET value = ?4 WHERE tenant = ?1 AND tbl = ?2 AND key = ?3")?
                .execute(params![tenant.as_str(), crate::lease::LEASE_TABLE, name, v])?;
            Ok(l)
        })
    }

    fn amend(&self, tenant: &Tenant, table: &str, key: &str, f: &mut crate::Amendment<'_>) -> Result<bool> {
        crate::store::check_writable("table", table)?;
        crate::store::check_name("key", key)?;
        let conn = self.conn();
        immediate(&conn, |c| {
            let stored = get_sql(c, tenant, table, key)?;
            let Some(v) = f(stored.as_ref().map(|r| r.value.as_slice()))? else { return Ok(false) };
            let head = head_of(c, tenant)?.0;
            // The value only: an existing record keeps its revision, and the tenant's head does not move.
            c.prepare_cached(
                "INSERT INTO kernel_record (tenant, tbl, key, value, rev) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (tenant, tbl, key) DO UPDATE SET value = excluded.value",
            )?
            .execute(params![tenant.as_str(), table, key, v, to_i64(head)?])?;
            Ok(true)
        })
    }

    fn head(&self, tenant: &Tenant) -> Result<Revision> {
        Ok(head_of(&self.conn(), tenant)?.0)
    }

    fn oldest(&self, tenant: &Tenant) -> Result<Revision> {
        Ok(head_of(&self.conn(), tenant)?.1)
    }

    fn read(&self, tenant: &Tenant, from: Revision, limit: usize) -> Result<Page> {
        check_limit(limit)?;
        self.reading(|c| {
            let (head, oldest) = head_of(c, tenant)?;
            let from = read_start(from, oldest)?;
            let mut st = c.prepare_cached(&format!("SELECT {EVENT_COLS} FROM kernel_event WHERE tenant = ?1 AND rev >= ?2 ORDER BY rev, idx LIMIT ?3"))?;
            let mut events = st.query_map(params![tenant.as_str(), to_i64(from)?, limit as i64], event_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut more = false;
            if events.len() == limit {
                let last = &events[events.len() - 1];
                let (rev, idx) = (to_i64(last.revision)?, last.index);
                let mut st = c.prepare_cached(&format!("SELECT {EVENT_COLS} FROM kernel_event WHERE tenant = ?1 AND rev = ?2 AND idx > ?3 ORDER BY idx"))?;
                let rest = st.query_map(params![tenant.as_str(), rev, idx], event_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
                events.extend(rest);
                more = c
                    .prepare_cached("SELECT 1 FROM kernel_event WHERE tenant = ?1 AND rev > ?2 LIMIT 1")?
                    .query_row(params![tenant.as_str(), rev], |_| Ok(()))
                    .optional()?
                    .is_some();
            }
            let next = match events.last() {
                Some(e) if more => e.revision + 1,
                _ => from.max(head + 1),
            };
            Ok(Page { events, as_of: head, next })
        })
    }

    fn read_stream(&self, tenant: &Tenant, stream: &str, from_seq: u64, limit: usize) -> Result<StreamPage> {
        check_name("stream", stream)?;
        check_limit(limit)?;
        self.reading(|c| {
            let (head, oldest) = head_of(c, tenant)?;
            let row: Option<(i64, i64)> = c
                .prepare_cached("SELECT last_seq, oldest_seq FROM kernel_stream WHERE tenant = ?1 AND stream = ?2")?
                .query_row(params![tenant.as_str(), stream], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let (last_seq, oldest_seq) = row.map(|(l, o)| (rev_of(l), rev_of(o))).unwrap_or((0, 1));
            let from_seq = from_seq.max(1);
            if from_seq < oldest_seq {
                return Err(Error::Compacted { oldest, oldest_seq: Some(oldest_seq) });
            }
            let mut st = c.prepare_cached(&format!("SELECT {EVENT_COLS} FROM kernel_event WHERE tenant = ?1 AND stream = ?2 AND seq >= ?3 ORDER BY seq LIMIT ?4"))?;
            let events = st.query_map(params![tenant.as_str(), stream, to_i64(from_seq)?, limit as i64], event_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(StreamPage { events, last_seq, as_of: head })
        })
    }

    fn get(&self, tenant: &Tenant, table: &str, key: &str) -> Result<Option<Record>> {
        check_name("table", table)?;
        get_sql(&self.conn(), tenant, table, key)
    }

    fn scan(&self, tenant: &Tenant, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<RecordPage> {
        check_name("table", table)?;
        check_limit(limit)?;
        self.reading(|c| {
            let (head, _) = head_of(c, tenant)?;
            Ok(RecordPage { records: scan_sql(c, tenant, table, prefix, after, limit)?, as_of: head })
        })
    }

    fn compact(&self, tenant: &Tenant, before: Revision) -> Result<Revision> {
        let conn = self.conn();
        immediate(&conn, |c| {
            let (head, oldest) = head_of(c, tenant)?;
            if before > head + 1 {
                return Err(Error::Invalid(format!("compact before {before}: the head is {head}")));
            }
            if before <= oldest {
                return Ok(oldest);
            }
            let (t, b) = (tenant.as_str(), to_i64(before)?);
            c.execute(
                "UPDATE kernel_stream SET oldest_seq = MAX(oldest_seq,
                   COALESCE((SELECT MAX(e.seq) + 1 FROM kernel_event e WHERE e.tenant = ?1 AND e.stream = kernel_stream.stream AND e.rev < ?2), 0))
                 WHERE tenant = ?1",
                params![t, b],
            )?;
            c.execute("DELETE FROM kernel_event WHERE tenant = ?1 AND rev < ?2", params![t, b])?;
            c.execute("DELETE FROM kernel_revision WHERE tenant = ?1 AND rev < ?2", params![t, b])?;
            c.execute("UPDATE kernel_tenant SET oldest = ?2 WHERE tenant = ?1", params![t, b])?;
            Ok(before)
        })
    }

    fn tenants(&self) -> Result<Vec<Tenant>> {
        let conn = self.conn();
        let mut st = conn.prepare_cached("SELECT tenant FROM kernel_tenant WHERE head > 0 ORDER BY tenant")?;
        let names = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        names.into_iter().map(Tenant::new).collect()
    }

    fn component_versions(&self) -> Result<Vec<(String, u32)>> {
        let conn = self.conn();
        let mut st = conn.prepare_cached("SELECT component, version FROM kernel_component ORDER BY component")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u32)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suite::Subject;
    use crate::{ManualClock, NewEvent, StoreExt, WriteOptions};
    use std::sync::Arc;

    fn make(config: StoreConfig) -> Subject {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("kernel.db"), config).unwrap();
        Subject::new(Arc::new(store)).guard(dir)
    }

    crate::store_suite!(make);

    #[test]
    fn parallel_writers_and_cursor_readers() {
        crate::suite::parallel_writers_and_cursor_readers(&make);
    }

    fn t() -> Tenant {
        Tenant::local()
    }

    #[test]
    fn components_have_their_own_versions_and_leave_user_version_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        let s = SqliteStore::open(&path, StoreConfig::default()).unwrap();
        s.conn().execute_batch("PRAGMA user_version = 15").unwrap();
        let board = Component::new("board").sql("items", "CREATE TABLE board_item (id TEXT PRIMARY KEY)").sql("labels", "ALTER TABLE board_item ADD COLUMN labels TEXT");
        assert_eq!(s.migrate(&board).unwrap(), Migrated { component: "board".into(), from: 0, to: 2 });
        assert_eq!(s.migrate(&board).unwrap(), Migrated { component: "board".into(), from: 2, to: 2 });
        let inbox = Component::new("inbox").sql("cursors", "CREATE TABLE inbox_cursor (actor TEXT PRIMARY KEY)");
        s.migrate(&inbox).unwrap();
        assert_eq!(s.component_versions().unwrap(), vec![("board".into(), 2), ("inbox".into(), 1), ("kernel".into(), KERNEL_VERSION)]);
        let uv: i64 = s.conn().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(uv, 15);
        drop(s);

        // An older build (board at version 1) refuses the store; a failed step keeps nothing.
        let s = SqliteStore::open(&path, StoreConfig::default()).unwrap();
        let older = Component::new("board").sql("items", "CREATE TABLE board_item (id TEXT PRIMARY KEY)");
        assert!(matches!(s.migrate(&older), Err(Error::NewerComponent { version: 2, known: 1, .. })));
        let bad = Component::new("broken").sql("ok", "CREATE TABLE broken_a (x)").sql("bad", "THIS IS NOT SQL");
        assert!(s.migrate(&bad).is_err());
        let has: Option<String> = s.conn().query_row("SELECT name FROM sqlite_master WHERE name = 'broken_a'", [], |r| r.get(0)).optional().unwrap();
        assert_eq!(has, None);
        assert!(!s.component_versions().unwrap().iter().any(|(c, _)| c == "broken"));
        assert!(matches!(s.migrate(&Component::new("kernel")), Err(Error::Invalid(_))));
    }

    #[test]
    fn a_component_on_user_version_writes_only_its_own_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.db");
        let conn = open_connection(&path, DEFAULT_BUSY).unwrap();
        let v1 = Component::new("owner").sql("a", "CREATE TABLE a (x)");
        let v2 = Component::new("owner").sql("a", "CREATE TABLE a (x)").sql("b", "CREATE TABLE b (y)");
        assert_eq!(migrate_component_in(&conn, &v1, VersionSlot::UserVersion, 0).unwrap(), Migrated { component: "owner".into(), from: 0, to: 1 });
        assert_eq!(migrate_component_in(&conn, &v2, VersionSlot::UserVersion, 0).unwrap(), Migrated { component: "owner".into(), from: 1, to: 2 });
        let names: Vec<String> =
            conn.prepare("SELECT name FROM sqlite_master ORDER BY name").unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(names, vec!["a", "b"], "no kernel table");
        assert_eq!(component_version_in(&conn, "owner", VersionSlot::UserVersion).unwrap(), 2);
        assert_eq!(component_version_in(&conn, "owner", VersionSlot::Table).unwrap(), 0);
        assert!(matches!(migrate_component_in(&conn, &v1, VersionSlot::UserVersion, 0), Err(Error::NewerComponent { version: 2, known: 1, .. })));
        // A failed step keeps nothing, user_version included.
        let bad = Component::new("owner").sql("a", "CREATE TABLE a (x)").sql("b", "CREATE TABLE b (y)").sql("c", "CREATE TABLE c (z); NOT SQL");
        assert!(migrate_component_in(&conn, &bad, VersionSlot::UserVersion, 0).is_err());
        assert_eq!(component_version_in(&conn, "owner", VersionSlot::UserVersion).unwrap(), 2);
        let c: Option<String> = conn.query_row("SELECT name FROM sqlite_master WHERE name = 'c'", [], |r| r.get(0)).optional().unwrap();
        assert_eq!(c, None);
        conn.execute_batch("PRAGMA user_version = -1").unwrap();
        assert!(matches!(component_version_in(&conn, "owner", VersionSlot::UserVersion), Err(Error::Corrupt(_))));
    }

    #[test]
    fn immediate_with_keeps_the_callers_error_and_does_not_drop_an_open_transaction() {
        #[derive(Debug, PartialEq)]
        enum Mine {
            Own(&'static str),
            Kernel(String),
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let conn = open_connection(&path, DEFAULT_BUSY).unwrap();
        conn.execute_batch("CREATE TABLE t (x)").unwrap();
        let r: std::result::Result<(), Mine> = immediate_with(
            &conn,
            |c| {
                c.execute_batch("INSERT INTO t VALUES (1)").map_err(|e| Mine::Kernel(e.to_string()))?;
                Err(Mine::Own("no"))
            },
            |e| Mine::Kernel(e.to_string()),
        );
        assert_eq!(r, Err(Mine::Own("no")));
        let n: i64 = conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "rolled back");
        conn.execute_batch("BEGIN; INSERT INTO t VALUES (2)").unwrap();
        let r = immediate_with(&conn, |_| Ok::<_, Mine>(()), |e| Mine::Kernel(e.to_string()));
        assert!(matches!(r, Err(Mine::Kernel(_))), "{r:?}");
        assert!(!conn.is_autocommit(), "the open transaction is the caller's");
        conn.execute_batch("COMMIT").unwrap();

        // A writer holding the lock: Busy, mapped.
        let other = open_connection(&path, DEFAULT_BUSY).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        conn.busy_timeout(Duration::from_millis(50)).unwrap();
        let r = immediate_with(&conn, |_| Ok::<_, Error>(()), |e| e);
        assert!(matches!(r, Err(Error::Busy { .. })), "{r:?}");
    }

    #[test]
    fn a_file_lock_excludes_a_second_holder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lock");
        let r = with_file_lock(&file, Duration::from_millis(1000), || {
            with_file_lock(&file, Duration::from_millis(50), || ()).map(|_| ())
        })
        .unwrap();
        assert!(matches!(r, Err(Error::Busy { .. })), "{r:?}");
        assert_eq!(with_file_lock(&file, Duration::from_millis(50), || 7).unwrap(), 7, "released");
    }

    #[test]
    fn a_second_store_on_the_same_file_shares_revisions_and_wakes_by_polling() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        let a = Arc::new(SqliteStore::open(&path, StoreConfig::default()).unwrap());
        let b = Arc::new(SqliteStore::open(&path, StoreConfig::default()).unwrap());
        let writers: Vec<_> = [a.clone(), b.clone()]
            .into_iter()
            .enumerate()
            .map(|(w, s)| {
                std::thread::spawn(move || {
                    for i in 0..50 {
                        s.write_with(&t(), &WriteOptions::default(), |txn| {
                            txn.append("s", &[NewEvent::new("e", format!("{w}:{i}"))], crate::ExpectSeq::Any)?;
                            Ok(vec![])
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        let page = a.read(&t(), 1, 1000).unwrap();
        assert_eq!(page.as_of, 100);
        let revs: Vec<u64> = page.events.iter().map(|e| e.revision).collect();
        assert_eq!(revs, (1..=100).collect::<Vec<_>>());
        let seqs: Vec<u64> = page.events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=100).collect::<Vec<_>>());

        // b's commits do not bump a's hint: a's waiter finds them by polling.
        let waiter = {
            let a = a.clone();
            std::thread::spawn(move || {
                let opts = crate::WaitOptions { limit: 10, timeout: Duration::from_secs(60), poll: Duration::from_millis(20) };
                crate::wait_from(a.as_ref(), &t(), 101, &opts, None).unwrap()
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        b.write_with(&t(), &WriteOptions::default(), |txn| {
            txn.append("s", &[NewEvent::new("e", "late")], crate::ExpectSeq::Any)?;
            Ok(vec![])
        })
        .unwrap();
        let got = waiter.join().unwrap();
        assert_eq!(got.events.len(), 1);
        assert_eq!(got.events[0].data, b"late");
    }

    #[test]
    fn revisions_survive_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        let clock = Arc::new(ManualClock::new(1_000));
        let config = StoreConfig { clock: clock.clone(), lease: Default::default() };
        {
            let s = SqliteStore::open(&path, config.clone()).unwrap();
            s.write_with(&t(), &WriteOptions::idempotent("k"), |txn| {
                txn.put("t", "a", b"1", crate::Expect::Absent)?;
                Ok(b"first".to_vec())
            })
            .unwrap();
        }
        let s = SqliteStore::open(&path, config).unwrap();
        assert_eq!(s.head(&t()).unwrap(), 1);
        let again = s.write_with(&t(), &WriteOptions::idempotent("k"), |_| panic!("a repeat does not run")).unwrap();
        assert!(again.replayed);
        assert_eq!((again.revision, again.result), (1, b"first".to_vec()));
    }
}
