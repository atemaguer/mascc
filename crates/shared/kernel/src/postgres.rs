//! The Postgres backend (feature `postgres`): one database (and one schema in it) shared by every process that opens
//! it, many tenants, writers of different tenants in parallel.
//!
//! - **Client.** rust-postgres's synchronous client (`postgres`): the [`Store`] trait is synchronous (a write's body is
//!   a callback that runs inside the transaction), so a blocking client fits it without an async runtime in the
//!   caller; it is pure Rust (no libpq to install), speaks LISTEN/NOTIFY, and is the established Rust driver
//!   (tokio-postgres underneath). TLS is rustls, configured by libpq's `sslmode` and `sslrootcert` parameters, which
//!   mascc reads itself (see [`SslMode`]): `verify-full` against the Mozilla roots built in unless the URL says
//!   otherwise (`prefer` when every host is this machine). A small pool of connections ([`PostgresOptions::pool`]) lets reads and writes of several threads run at once.
//!   The blocking calls must not run on an async runtime's worker thread (they would block it, and the client refuses
//!   to start its own runtime there): call the store from a blocking thread (`spawn_blocking`), as a server does.
//! - **Revisions.** A write transaction (READ COMMITTED) starts by taking its tenant's row in `kernel_tenant` with
//!   `INSERT ... ON CONFLICT (tenant) DO UPDATE SET head = head + 1 RETURNING head`. That row lock is held to commit,
//!   so the writers of one tenant are serialised: each sees the last one's commit (its body's reads come after the
//!   lock), they commit in revision order, and a rollback gives its number back. Revisions stay gapless and a reader
//!   that has seen `r` never later finds a new event at or below `r`. (A sequence would not do: `nextval` hands out
//!   numbers at insert, not commit, and keeps none back on rollback, so a cursor reader could skip a row that commits
//!   late.) Writers of other tenants take other rows and run in parallel. The two writes that take no revision
//!   ([`Store::touch_lease`], [`Store::compact`]) take the same row lock with `SELECT ... FOR UPDATE`, so they too
//!   are ordered with the tenant's writers.
//! - **Reads** run in one REPEATABLE READ, READ ONLY transaction (one snapshot): the head a read reports and the rows
//!   it returns agree.
//! - **Notify.** Every write transaction runs `pg_notify(<channel>, <tenant>)`; Postgres delivers it only when the
//!   transaction commits, and drops it on a rollback. The payload names the tenant and nothing else (no revision, no
//!   data): a listener thread per store (its own connection, `LISTEN`) bumps the tenant's [`Hint`], and waiters
//!   re-read the log. A commit in this process also bumps the hint directly. Notifications can be lost (the listening
//!   connection drops), so [`crate::wait_from`] still polls; when the listener reconnects it bumps every tenant.
//! - **Time** is [`StoreConfig::clock`] (the process's clock) by default; [`PgClock::Database`] takes it from the
//!   database's clock instead, in the statement that takes the revision, so several processes writing one database
//!   agree on lease expiry.
//! - **Busy.** Each session has a `lock_timeout` ([`PostgresOptions::lock_timeout`]); a writer that waits longer for
//!   its tenant's row fails with [`Error::Busy`].
//! - **Schema.** The kernel's tables (`kernel_*`, keys in the `"C"` collation so keys sort bytewise as in the other
//!   backends; a record's index entry is a digest of tenant and table plus the key, so names of the longest length
//!   the trait accepts fit Postgres's index entry limit) live in one schema: [`PostgresOptions::schema`], or `schema=<name>` in the URL (mascc's own parameter,
//!   removed before connecting), else the connection's current schema (`public`). Several boards' stores can share a
//!   database in separate schemas. Components migrate with [`PostgresStore::migrate`] and their versions are rows of
//!   `kernel_component`; a migration holds an advisory lock, so processes opening one database at once migrate once.

use crate::migrate::{Component, Migrated};
use crate::store::{
    check_limit, check_name, read_start, Event, Page, Record, RecordPage, Revision, Store, StoreConfig, StreamPage, Tenant, Transacted,
    Txn, TxnEnd,
};
use crate::pg_tls::Tls;
pub use crate::pg_tls::SslMode;
use crate::{Clock, Error, Hint, LeaseBounds, Result};
use postgres::error::SqlState;
use postgres::fallible_iterator::FallibleIterator;
use postgres::types::ToSql;
use postgres::{Client, GenericClient, IsolationLevel, Row, Statement};
use std::cell::{RefCell, RefMut};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub use postgres;

/// The kernel's own schema version on Postgres (component `kernel`).
pub const KERNEL_VERSION: u32 = 2;

/// How long a writer waits for its tenant's row by default.
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// The URL parameter that names the schema (mascc's own; removed before connecting).
pub const SCHEMA_PARAM: &str = "schema";

const KERNEL_V1: &str = r#"
CREATE TABLE IF NOT EXISTS kernel_tenant (
  tenant TEXT COLLATE "C" PRIMARY KEY,
  head   BIGINT NOT NULL,            -- the last committed revision
  oldest BIGINT NOT NULL DEFAULT 1   -- the oldest revision whose events are kept
);
CREATE TABLE IF NOT EXISTS kernel_record (
  tenant TEXT COLLATE "C" NOT NULL,
  tbl    TEXT COLLATE "C" NOT NULL,
  key    TEXT COLLATE "C" NOT NULL,
  value  BYTEA NOT NULL,
  rev    BIGINT NOT NULL,            -- the revision that last set it
  PRIMARY KEY (tenant, tbl, key)
);
CREATE TABLE IF NOT EXISTS kernel_stream (
  tenant     TEXT COLLATE "C" NOT NULL,
  stream     TEXT COLLATE "C" NOT NULL,
  last_seq   BIGINT NOT NULL,
  oldest_seq BIGINT NOT NULL DEFAULT 1,
  PRIMARY KEY (tenant, stream)
);
CREATE TABLE IF NOT EXISTS kernel_event (
  tenant TEXT COLLATE "C" NOT NULL,
  rev    BIGINT NOT NULL,
  idx    INTEGER NOT NULL,
  stream TEXT COLLATE "C" NOT NULL,
  seq    BIGINT NOT NULL,
  kind   TEXT NOT NULL,
  data   BYTEA NOT NULL,
  at_ms  BIGINT NOT NULL,
  PRIMARY KEY (tenant, rev, idx)
);
CREATE UNIQUE INDEX IF NOT EXISTS kernel_event_stream_idx ON kernel_event (tenant, stream, seq);
"#;

/// A record's primary key is `(scope, key)`, `scope` the SHA-256 of `tenant NUL table`, not `(tenant, tbl, key)`: a
/// btree entry holds at most about 2.7 KB, and a tenant, table and key of up to [`MAX_NAME`](crate::MAX_NAME) bytes each would
/// not fit. Tenant and table are only ever matched for equality, so their digest serves every query; the key stays a
/// column of the index, so scans still run in key order. (The tenant and table columns stay, for reading the table.)
const KERNEL_V2: &str = r#"
ALTER TABLE kernel_record ADD COLUMN scope BYTEA;
UPDATE kernel_record SET scope = sha256(convert_to(tenant, 'UTF8') || '\x00'::bytea || convert_to(tbl, 'UTF8'));
ALTER TABLE kernel_record ALTER COLUMN scope SET NOT NULL;
ALTER TABLE kernel_record DROP CONSTRAINT kernel_record_pkey;
ALTER TABLE kernel_record ADD CONSTRAINT kernel_record_pkey PRIMARY KEY (scope, key);
"#;

/// A record's scope (see [`KERNEL_V2`]): SHA-256 of the tenant, a NUL, and the table (neither holds a NUL, so the
/// pair is recovered from the bytes hashed).
fn scope(tenant: &Tenant, table: &str) -> Vec<u8> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(tenant.as_str().as_bytes());
    ctx.update(&[0]);
    ctx.update(table.as_bytes());
    ctx.finish().as_ref().to_vec()
}

const COMPONENT_TABLE: &str = "CREATE TABLE IF NOT EXISTS kernel_component (
  component      TEXT PRIMARY KEY,
  version        INTEGER NOT NULL,
  migrated_at_ms BIGINT NOT NULL
)";

/// The database's clock, epoch ms.
const DB_NOW: &str = "(extract(epoch from clock_timestamp()) * 1000)::bigint";

impl From<postgres::Error> for Error {
    fn from(e: postgres::Error) -> Error {
        if e.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) {
            return Error::Busy { waited_ms: 0 };
        }
        Error::Postgres(e)
    }
}

/// Where the store's time comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PgClock {
    /// [`StoreConfig::clock`]: the process's clock (or a test's). Right when one process writes the database.
    #[default]
    Config,
    /// The database server's clock (`clock_timestamp()`), read in the statement that takes the revision: one clock
    /// for every process that writes the database. [`Store::now_ms`] asks the database too.
    Database,
}

/// How a [`PostgresStore`] is opened.
#[derive(Debug, Clone)]
pub struct PostgresOptions {
    /// The schema of the kernel's tables (`[a-z_][a-z0-9_]*`, at most 48 bytes), made if missing. None: the URL's
    /// `schema=` parameter, else the connection's current schema.
    pub schema: Option<String>,
    /// At most this many connections for reads and writes (the listener has one more of its own). At least 1.
    pub pool: usize,
    /// A writer waits this long for its tenant's row before [`Error::Busy`].
    pub lock_timeout: Duration,
    pub clock: PgClock,
    /// Listen for other processes' commits (LISTEN/NOTIFY). Off: other processes' commits are seen by polling only.
    pub listen: bool,
    /// When the listener's connection drops, try again this often (waiters fall back to polling meanwhile).
    pub reconnect: Duration,
}

impl Default for PostgresOptions {
    fn default() -> PostgresOptions {
        PostgresOptions { schema: None, pool: 8, lock_timeout: DEFAULT_LOCK_TIMEOUT, clock: PgClock::Config, listen: true, reconnect: Duration::from_millis(500) }
    }
}

/// A connection string taken apart: the string the client connects with, and the parameters mascc reads itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnParams {
    /// The connection string without mascc's parameters.
    pub conn: String,
    /// `schema=`: the schema of the kernel's tables.
    pub schema: Option<String>,
    /// `sslmode=` (libpq's: `disable`, `prefer`, `require`, `verify-ca`, `verify-full`).
    pub sslmode: Option<String>,
    /// `sslrootcert=`: a PEM file of the roots to trust, or `system`.
    pub sslrootcert: Option<String>,
}

/// Percent-decode a URL query value (`%2F` -> `/`); a malformed escape is kept as it is.
fn percent_decode(v: &str) -> String {
    let b = v.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Take mascc's parameters (`schema`, `sslmode`, `sslrootcert`) off a connection string: a URL
/// (`postgres://...?schema=x&sslmode=verify-full`) or key-value (`host=... schema=x`).
pub fn split_params(url: &str) -> ConnParams {
    let url = url.trim();
    let mut out = ConnParams::default();
    let mut take = |k: &str, v: String| -> bool {
        let slot = match k {
            SCHEMA_PARAM => &mut out.schema,
            "sslmode" => &mut out.sslmode,
            "sslrootcert" => &mut out.sslrootcert,
            _ => return false,
        };
        *slot = Some(v);
        true
    };
    let conn = if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        match url.split_once('?') {
            None => url.to_string(),
            Some((base, query)) => {
                let rest: Vec<&str> = query
                    .split('&')
                    .filter(|p| !p.is_empty())
                    .filter(|p| match p.split_once('=') {
                        Some((k, v)) => !take(k, percent_decode(v)),
                        None => true,
                    })
                    .collect();
                if rest.is_empty() {
                    base.to_string()
                } else {
                    format!("{base}?{}", rest.join("&"))
                }
            }
        }
    } else {
        let rest: Vec<&str> = url
            .split_whitespace()
            .filter(|p| match p.split_once('=') {
                Some((k, v)) => !take(k, v.to_string()),
                None => true,
            })
            .collect();
        rest.join(" ")
    };
    ConnParams { conn, ..out }
}

/// Split mascc's parameters off a connection string (see [`split_params`]): the string to connect with, and the
/// schema if it named one.
pub fn split_schema(url: &str) -> (String, Option<String>) {
    let p = split_params(url);
    (p.conn, p.schema)
}

/// Connect to `url` as the store would (its TLS from `sslmode` and `sslrootcert`; `schema` is ignored): for a
/// component's or a test's own sessions.
pub fn connect(url: &str) -> Result<Client> {
    let (pg, tls, _) = parse(url)?;
    tls.connect(&pg)
}

/// The client's config, the TLS, and the schema the URL names.
fn parse(url: &str) -> Result<(postgres::Config, Tls, Option<String>)> {
    let p = split_params(url);
    let pg: postgres::Config = p.conn.parse().map_err(|e: postgres::Error| Error::Invalid(format!("database URL {}: {e}", redact(url))))?;
    let tls = Tls::new(&pg, p.sslmode.as_deref(), p.sslrootcert.as_deref())?;
    Ok((pg, tls, p.schema))
}

/// The `sslmode` a connection string resolves to (the one given, or the default for its hosts: `verify-full`, or
/// `prefer` when every host is this machine), for messages.
pub fn ssl_mode(url: &str) -> Result<SslMode> {
    Ok(parse(url)?.1.mode)
}

/// Check a schema name: `[a-z_][a-z0-9_]*`, at most 48 bytes (so the notify channel, `mascc_kernel_<schema>`, fits
/// Postgres's 63).
pub fn check_schema(s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= 48
        && s.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!("schema {s:?}: use [a-z_][a-z0-9_]*, at most 48 bytes")))
    }
}

/// A connection string with the password hidden, for messages.
pub fn redact(url: &str) -> String {
    let (url, _) = split_schema(url);
    if let Some(rest) = url.strip_prefix("postgres://").or_else(|| url.strip_prefix("postgresql://")) {
        let scheme = &url[..url.len() - rest.len()];
        if let Some((cred, host)) = rest.split_once('@') {
            let user = cred.split(':').next().unwrap_or("");
            return format!("{scheme}{user}:***@{host}");
        }
        return url;
    }
    url.split_whitespace().map(|p| if p.starts_with("password=") { "password=***" } else { p }).collect::<Vec<_>>().join(" ")
}

/// What every session runs first.
fn session_sql(schema: &str, lock_timeout: Duration) -> String {
    format!("SET search_path TO \"{schema}\"; SET lock_timeout = {}; SET TIME ZONE 'UTC'", lock_timeout.as_millis().max(1))
}

/// A connection with its prepared statements.
struct Conn {
    client: Client,
    stmts: HashMap<&'static str, Statement>,
}

fn prepared<C: GenericClient>(c: &mut C, stmts: &mut HashMap<&'static str, Statement>, sql: &'static str) -> Result<Statement> {
    if let Some(s) = stmts.get(sql) {
        return Ok(s.clone());
    }
    let s = c.prepare(sql)?;
    stmts.insert(sql, s.clone());
    Ok(s)
}

fn query<C: GenericClient>(c: &mut C, stmts: &mut HashMap<&'static str, Statement>, sql: &'static str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>> {
    let st = prepared(c, stmts, sql)?;
    Ok(c.query(&st, params)?)
}

fn query_opt<C: GenericClient>(c: &mut C, stmts: &mut HashMap<&'static str, Statement>, sql: &'static str, params: &[&(dyn ToSql + Sync)]) -> Result<Option<Row>> {
    let st = prepared(c, stmts, sql)?;
    Ok(c.query_opt(&st, params)?)
}

fn execute<C: GenericClient>(c: &mut C, stmts: &mut HashMap<&'static str, Statement>, sql: &'static str, params: &[&(dyn ToSql + Sync)]) -> Result<u64> {
    let st = prepared(c, stmts, sql)?;
    Ok(c.execute(&st, params)?)
}

struct Pool {
    config: postgres::Config,
    tls: Tls,
    session: String,
    max: usize,
    idle: Mutex<(Vec<Conn>, usize)>,
    freed: Condvar,
}

impl Pool {
    fn connect(&self) -> Result<Conn> {
        let mut client = self.tls.connect(&self.config)?;
        client.batch_execute(&self.session)?;
        Ok(Conn { client, stmts: HashMap::new() })
    }

    fn lock(&self) -> MutexGuard<'_, (Vec<Conn>, usize)> {
        self.idle.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A connection: an idle one, a new one while fewer than `max` are open, else the next one freed.
    fn get(&self) -> Result<Pooled<'_>> {
        let mut g = self.lock();
        loop {
            while let Some(c) = g.0.pop() {
                if !c.client.is_closed() {
                    return Ok(Pooled { pool: self, conn: Some(c) });
                }
                g.1 -= 1;
            }
            if g.1 < self.max {
                g.1 += 1;
                drop(g);
                return match self.connect() {
                    Ok(c) => Ok(Pooled { pool: self, conn: Some(c) }),
                    Err(e) => {
                        self.lock().1 -= 1;
                        self.freed.notify_one();
                        Err(e)
                    }
                };
            }
            g = self.freed.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct Pooled<'a> {
    pool: &'a Pool,
    conn: Option<Conn>,
}

impl std::ops::Deref for Pooled<'_> {
    type Target = Conn;
    fn deref(&self) -> &Conn {
        self.conn.as_ref().expect("a pooled connection")
    }
}

impl std::ops::DerefMut for Pooled<'_> {
    fn deref_mut(&mut self) -> &mut Conn {
        self.conn.as_mut().expect("a pooled connection")
    }
}

impl Drop for Pooled<'_> {
    fn drop(&mut self) {
        let Some(c) = self.conn.take() else { return };
        let mut g = self.pool.lock();
        if c.client.is_closed() || std::thread::panicking() {
            // A panic may have left the session in any state: open a fresh one next time.
            g.1 -= 1;
        } else {
            g.0.push(c);
        }
        drop(g);
        self.pool.freed.notify_one();
    }
}

/// The context of a component's migration step on Postgres: the connection, inside the migration's transaction
/// (`search_path` is the store's schema).
pub struct PgMigration {
    client: RefCell<Client>,
    schema: String,
}

impl PgMigration {
    /// The connection, inside the migration's transaction: `batch_execute`, `execute`, `query`.
    pub fn client(&self) -> RefMut<'_, Client> {
        self.client.borrow_mut()
    }

    /// The store's schema.
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Run a batch of SQL.
    pub fn batch(&self, sql: &str) -> Result<()> {
        Ok(self.client().batch_execute(sql)?)
    }
}

impl Component<PgMigration> {
    /// Add the next version as a batch of SQL. (Not `sql`, which is SQLite's: one name for both would make
    /// `Component::new(..).sql(..)` ambiguous wherever the context type is inferred.)
    pub fn pg_sql(self, name: impl Into<String>, sql: &'static str) -> Component<PgMigration> {
        self.migration(name, move |m: &PgMigration| m.batch(sql))
    }
}

/// The kernel's own component on Postgres.
pub fn kernel_component() -> Component<PgMigration> {
    Component::new("kernel")
        .pg_sql("records, streams, events, revisions per tenant", KERNEL_V1)
        .pg_sql("records keyed by a digest of tenant and table", KERNEL_V2)
}

/// The store on a Postgres database. Safe to share between threads; several processes may open one database.
pub struct PostgresStore {
    pool: Pool,
    schema: String,
    channel: String,
    config: StoreConfig,
    options: PostgresOptions,
    hint: Arc<Hint>,
    stop: Arc<AtomicBool>,
}

impl std::fmt::Debug for PostgresStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresStore").field("schema", &self.schema).field("options", &self.options).finish_non_exhaustive()
    }
}

impl PostgresStore {
    /// Open the store at `url` (`postgres://user:password@host:port/database[?schema=name&sslmode=...]`, or the
    /// key-value form): connect, make the schema if missing, migrate the kernel's tables, start the listener.
    pub fn open(url: &str, config: StoreConfig) -> Result<PostgresStore> {
        PostgresStore::open_with(url, config, PostgresOptions::default())
    }

    pub fn open_with(url: &str, config: StoreConfig, options: PostgresOptions) -> Result<PostgresStore> {
        let (pg, tls, url_schema) = parse(url)?;
        let mut client = tls.connect(&pg)?;
        let schema = match options.schema.clone().or(url_schema) {
            Some(s) => s,
            None => client
                .query_one("SELECT current_schema()", &[])?
                .get::<_, Option<String>>(0)
                .ok_or_else(|| Error::Invalid("the connection has no current schema: name one with schema=<name>".to_string()))?,
        };
        check_schema(&schema)?;
        let session = session_sql(&schema, options.lock_timeout);
        let now = match options.clock {
            PgClock::Config => config.clock.now_ms(),
            PgClock::Database => client.query_one(&format!("SELECT {DB_NOW}"), &[])?.get(0),
        };
        let m = PgMigration { client: RefCell::new(client), schema: schema.clone() };
        migrate_on(&m, &kernel_component(), &session, now)?;
        drop(m);
        let store = PostgresStore {
            pool: Pool { config: pg.clone(), tls: tls.clone(), session: session.clone(), max: options.pool.max(1), idle: Mutex::new((vec![], 0)), freed: Condvar::new() },
            channel: format!("mascc_kernel_{schema}"),
            schema,
            config,
            hint: Arc::new(Hint::new()),
            stop: Arc::new(AtomicBool::new(false)),
            options,
        };
        if store.options.listen {
            store.listen(pg, tls, session)?;
        }
        Ok(store)
    }

    /// The schema of the kernel's tables.
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// The channel commits are notified on (payload: the tenant).
    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// Bring a component's own tables to its latest version.
    pub fn migrate(&self, component: &Component<PgMigration>) -> Result<Migrated> {
        if component.name == "kernel" {
            return Err(Error::Invalid("the component name kernel is the kernel's".to_string()));
        }
        // A connection of its own, closed after: the steps may change what the pool's prepared statements refer to.
        let m = PgMigration { client: RefCell::new(self.pool.connect()?.client), schema: self.schema.clone() };
        migrate_on(&m, component, &self.pool.session, self.now_ms())
    }

    /// Run `f` on a pooled connection (search_path is the store's schema), outside any transaction of the store's:
    /// for a component's own queries. Hold it briefly.
    pub fn with_client<T>(&self, f: impl FnOnce(&mut Client) -> Result<T>) -> Result<T> {
        let mut c = self.pool.get()?;
        f(&mut c.client)
    }

    /// The listener: its own connection, LISTEN on the channel, each notification bumps its tenant's hint. Reconnects
    /// when the connection drops (bumping every tenant: a notification may have been lost meanwhile); stops when the
    /// store is dropped.
    fn listen(&self, mut pg: postgres::Config, tls: Tls, session: String) -> Result<()> {
        // Named, so an operator can tell it from the pool's connections in `pg_stat_activity`.
        pg.application_name(&self.listener_name());
        let listen_sql = format!("{session}; LISTEN \"{}\"", self.channel);
        let first = {
            let mut c = tls.connect(&pg)?;
            c.batch_execute(&listen_sql)?;
            c
        };
        let (hint, stop, reconnect) = (self.hint.clone(), self.stop.clone(), self.options.reconnect);
        std::thread::Builder::new()
            .name(format!("mascc-kernel-listen-{}", self.schema))
            .spawn(move || {
                let mut client = Some(first);
                while !stop.load(Ordering::SeqCst) {
                    let Some(c) = client.as_mut() else {
                        let slept = Instant::now();
                        while slept.elapsed() < reconnect && !stop.load(Ordering::SeqCst) {
                            std::thread::sleep(reconnect.min(Duration::from_millis(100)));
                        }
                        if let Ok(mut c) = tls.connect(&pg) {
                            if c.batch_execute(&listen_sql).is_ok() {
                                // Something may have been missed while we were away.
                                if let Ok(rows) = c.query("SELECT tenant FROM kernel_tenant", &[]) {
                                    for r in rows {
                                        if let Ok(t) = Tenant::new(r.get::<_, String>(0)) {
                                            hint.notify(&t);
                                        }
                                    }
                                }
                                client = Some(c);
                            }
                        }
                        continue;
                    };
                    let mut lost = false;
                    {
                        let mut n = c.notifications();
                        let mut it = n.timeout_iter(Duration::from_millis(250));
                        loop {
                            match it.next() {
                                Ok(Some(note)) => {
                                    if let Ok(t) = Tenant::new(note.payload()) {
                                        hint.notify(&t);
                                    }
                                }
                                Ok(None) => break,
                                Err(_) => {
                                    lost = true;
                                    break;
                                }
                            }
                        }
                    }
                    if lost {
                        client = None;
                    }
                    if client.as_ref().is_some_and(|c| c.is_closed()) {
                        client = None;
                    }
                }
            })
            .map_err(|e| Error::Invalid(format!("starting the listener: {e}")))?;
        Ok(())
    }

    /// The listener connection's `application_name`.
    pub fn listener_name(&self) -> String {
        format!("mascc-kernel-listen:{}", self.schema)
    }

    fn clock_param(&self) -> Option<i64> {
        match self.options.clock {
            PgClock::Config => Some(self.config.clock.now_ms()),
            PgClock::Database => None,
        }
    }

    /// Run `f` in one REPEATABLE READ, READ ONLY transaction.
    fn reading<T>(&self, f: impl FnOnce(&mut postgres::Transaction<'_>, &mut HashMap<&'static str, Statement>) -> Result<T>) -> Result<T> {
        let mut c = self.pool.get()?;
        let Conn { client, stmts } = &mut *c;
        let mut tx = client.build_transaction().isolation_level(IsolationLevel::RepeatableRead).read_only(true).start()?;
        let out = f(&mut tx, stmts)?;
        tx.commit()?;
        Ok(out)
    }

    /// Run `f` in a READ COMMITTED transaction that holds the tenant's row (if it has one), taking no revision.
    fn locked<T>(&self, tenant: &Tenant, f: impl FnOnce(&mut postgres::Transaction<'_>, &mut HashMap<&'static str, Statement>, (Revision, Revision)) -> Result<T>) -> Result<T> {
        let since = Instant::now();
        let mut c = self.pool.get()?;
        let Conn { client, stmts } = &mut *c;
        let out = (|| {
            let mut tx = client.transaction()?;
            let row = query_opt(&mut tx, stmts, "SELECT head, oldest FROM kernel_tenant WHERE tenant = $1 FOR UPDATE", &[&tenant.as_str()])?;
            let ho = row.map(|r| (rev_of(r.get(0)), rev_of(r.get(1)))).unwrap_or((0, 1));
            let out = f(&mut tx, stmts, ho)?;
            tx.commit()?;
            Ok(out)
        })();
        out.map_err(|e| busy_since(e, since))
    }
}

impl Drop for PostgresStore {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn busy_since(e: Error, since: Instant) -> Error {
    match e {
        Error::Busy { .. } => Error::Busy { waited_ms: since.elapsed().as_millis() as u64 },
        e => e,
    }
}

/// Bring `component` to its latest version on `m`'s connection, in one transaction holding an advisory lock (so two
/// processes opening one database migrate once), reading the version again under it.
fn migrate_on(m: &PgMigration, component: &Component<PgMigration>, session: &str, now_ms: i64) -> Result<Migrated> {
    component.validate()?;
    let schema = m.schema.clone();
    let run = |m: &PgMigration| -> Result<Migrated> {
        let mut c = m.client();
        c.batch_execute("BEGIN")?;
        c.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&format!("mascc_kernel_migrate:{schema}")])?;
        c.batch_execute(&format!("CREATE SCHEMA IF NOT EXISTS \"{schema}\"; {session}; {COMPONENT_TABLE}"))?;
        let from = c
            .query_opt("SELECT version FROM kernel_component WHERE component = $1", &[&component.name])?
            .map(|r| r.get::<_, i32>(0).max(0) as u32)
            .unwrap_or(0);
        drop(c);
        let pending = component.pending(from)?;
        for step in pending {
            (step.up)(m)?;
            m.client().execute(
                "INSERT INTO kernel_component (component, version, migrated_at_ms) VALUES ($1, $2, $3)
                 ON CONFLICT (component) DO UPDATE SET version = excluded.version, migrated_at_ms = excluded.migrated_at_ms",
                &[&component.name, &(step.version as i32), &now_ms],
            )?;
        }
        m.client().batch_execute("COMMIT")?;
        Ok(Migrated { component: component.name.clone(), from, to: component.latest() })
    };
    let out = run(m);
    if out.is_err() {
        let _ = m.client().batch_execute("ROLLBACK");
    }
    out
}

fn to_i64(v: u64) -> Result<i64> {
    i64::try_from(v).map_err(|_| Error::Invalid(format!("{v} is out of range")))
}

fn rev_of(v: i64) -> Revision {
    v.max(0) as Revision
}

fn event_of(r: &Row) -> Event {
    Event {
        revision: rev_of(r.get(0)),
        index: r.get::<_, i32>(1).max(0) as u32,
        stream: r.get(2),
        seq: rev_of(r.get(3)),
        kind: r.get(4),
        data: r.get(5),
        time_ms: r.get(6),
    }
}

fn record_of(table: &str, r: &Row) -> Record {
    Record { table: table.to_string(), key: r.get(0), value: r.get(1), revision: rev_of(r.get(2)) }
}

type Stmts = HashMap<&'static str, Statement>;

fn head_of<C: GenericClient>(c: &mut C, s: &mut Stmts, tenant: &Tenant) -> Result<(Revision, Revision)> {
    let row = query_opt(c, s, "SELECT head, oldest FROM kernel_tenant WHERE tenant = $1", &[&tenant.as_str()])?;
    Ok(row.map(|r| (rev_of(r.get(0)), rev_of(r.get(1)))).unwrap_or((0, 1)))
}

// Postgres text cannot hold NUL, and no name the kernel stores has one (`check_name`): a key, prefix or bound with a
// NUL matches what it would in a store that could hold it, without sending it.

fn get_sql<C: GenericClient>(c: &mut C, s: &mut Stmts, tenant: &Tenant, table: &str, key: &str) -> Result<Option<Record>> {
    if key.contains('\0') || table.contains('\0') {
        return Ok(None);
    }
    let row = query_opt(c, s, "SELECT key, value, rev FROM kernel_record WHERE scope = $1 AND key = $2", &[&scope(tenant, table), &key])?;
    Ok(row.map(|r| record_of(table, &r)))
}

fn scan_sql<C: GenericClient>(c: &mut C, s: &mut Stmts, tenant: &Tenant, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<Record>> {
    if prefix.contains('\0') || table.contains('\0') {
        return Ok(vec![]);
    }
    // No stored key has a NUL, so a key is above `x\0...` exactly when it is above `x`.
    let after = after.map(|a| a.split('\0').next().unwrap_or(""));
    let rows = query(
        c,
        s,
        "SELECT key, value, rev FROM kernel_record
          WHERE scope = $1 AND key >= $2 AND starts_with(key, $2) AND ($3::text IS NULL OR key > $3)
          ORDER BY key LIMIT $4",
        &[&scope(tenant, table), &prefix, &after, &(limit.min(i64::MAX as usize) as i64)],
    )?;
    Ok(rows.iter().map(|r| record_of(table, r)).collect())
}

struct PgTxn<'a, 'b> {
    tx: &'a mut postgres::Transaction<'b>,
    stmts: &'a mut Stmts,
    tenant: &'a Tenant,
    rev: Revision,
    now: i64,
    bounds: LeaseBounds,
    index: i32,
}

impl Txn for PgTxn<'_, '_> {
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
        get_sql(self.tx, self.stmts, self.tenant, table, key)
    }

    fn scan_raw(&mut self, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<Record>> {
        scan_sql(self.tx, self.stmts, self.tenant, table, prefix, after, limit)
    }

    fn put_raw(&mut self, table: &str, key: &str, value: &[u8]) -> Result<()> {
        execute(
            self.tx,
            self.stmts,
            "INSERT INTO kernel_record (scope, tenant, tbl, key, value, rev) VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (scope, key) DO UPDATE SET value = excluded.value, rev = excluded.rev",
            &[&scope(self.tenant, table), &self.tenant.as_str(), &table, &key, &value, &to_i64(self.rev)?],
        )?;
        Ok(())
    }

    fn delete_raw(&mut self, table: &str, key: &str) -> Result<bool> {
        let n = execute(self.tx, self.stmts, "DELETE FROM kernel_record WHERE scope = $1 AND key = $2", &[&scope(self.tenant, table), &key])?;
        Ok(n > 0)
    }

    fn last_seq_raw(&mut self, stream: &str) -> Result<u64> {
        let row = query_opt(self.tx, self.stmts, "SELECT last_seq FROM kernel_stream WHERE tenant = $1 AND stream = $2", &[&self.tenant.as_str(), &stream])?;
        Ok(row.map(|r| rev_of(r.get(0))).unwrap_or(0))
    }

    fn append_raw(&mut self, stream: &str, kind: &str, data: &[u8]) -> Result<u64> {
        let row = query_opt(
            self.tx,
            self.stmts,
            "WITH s AS (
               INSERT INTO kernel_stream (tenant, stream, last_seq) VALUES ($1, $2, 1)
               ON CONFLICT (tenant, stream) DO UPDATE SET last_seq = kernel_stream.last_seq + 1 RETURNING last_seq)
             INSERT INTO kernel_event (tenant, rev, idx, stream, seq, kind, data, at_ms)
             SELECT $1, $3, $4, $2, s.last_seq, $5, $6, $7 FROM s RETURNING seq",
            &[&self.tenant.as_str(), &stream, &to_i64(self.rev)?, &self.index, &kind, &data, &self.now],
        )?;
        let seq = row.map(|r| rev_of(r.get(0))).ok_or_else(|| Error::Corrupt(format!("append to {stream} returned no sequence")))?;
        self.index += 1;
        Ok(seq)
    }

    fn clear_stream_raw(&mut self, stream: &str) -> Result<u64> {
        execute(self.tx, self.stmts, "DELETE FROM kernel_event WHERE tenant = $1 AND stream = $2 AND rev < $3", &[&self.tenant.as_str(), &stream, &to_i64(self.rev)?])
    }
}

impl Store for PostgresStore {
    fn backend(&self) -> &'static str {
        "postgres"
    }

    fn now_ms(&self) -> i64 {
        match self.options.clock {
            PgClock::Config => self.config.clock.now_ms(),
            PgClock::Database => {
                let asked = (|| -> Result<i64> {
                    let mut c = self.pool.get()?;
                    let Conn { client, stmts } = &mut *c;
                    let row = query_opt(client, stmts, "SELECT (extract(epoch from clock_timestamp()) * 1000)::bigint", &[])?;
                    row.map(|r| r.get(0)).ok_or_else(|| Error::Corrupt("no time from the database".to_string()))
                })();
                // The database unreachable: the process's clock, rather than no answer (every write fails anyway).
                asked.unwrap_or_else(|_| crate::SystemClock.now_ms())
            }
        }
    }

    fn hint(&self) -> &Hint {
        &self.hint
    }

    fn transact(&self, tenant: &Tenant, body: &mut dyn FnMut(&mut dyn Txn) -> Result<TxnEnd>) -> Result<Transacted> {
        let since = Instant::now();
        let mut c = self.pool.get()?;
        let Conn { client, stmts } = &mut *c;
        let res = (|| -> Result<Transacted> {
            let mut tx = client.transaction()?;
            // The tenant's row, locked to commit: the revision, the time, and the notification (sent at commit).
            let row = query_opt(
                &mut tx,
                stmts,
                "INSERT INTO kernel_tenant (tenant, head) VALUES ($1, 1)
                 ON CONFLICT (tenant) DO UPDATE SET head = kernel_tenant.head + 1
                 RETURNING head, COALESCE($2::bigint, (extract(epoch from clock_timestamp()) * 1000)::bigint), pg_notify($3, $1)::text",
                &[&tenant.as_str(), &self.clock_param(), &self.channel],
            )?
            .ok_or_else(|| Error::Corrupt("taking a revision returned nothing".to_string()))?;
            let (rev, now): (i64, i64) = (row.get(0), row.get(1));
            let mut txn = PgTxn { tx: &mut tx, stmts, tenant, rev: rev_of(rev), now, bounds: self.config.lease, index: 0 };
            match body(&mut txn)? {
                TxnEnd::Commit(out) => {
                    tx.commit()?;
                    Ok(Transacted { revision: Some(rev_of(rev)), output: out })
                }
                TxnEnd::Rollback(out) => {
                    tx.rollback()?;
                    Ok(Transacted { revision: None, output: out })
                }
            }
        })();
        drop(c);
        let t = res.map_err(|e| busy_since(e, since))?;
        if t.revision.is_some() {
            self.hint.notify(tenant);
        }
        Ok(t)
    }

    fn touch_lease(&self, tenant: &Tenant, name: &str, token: Revision, ttl: Option<Duration>) -> Result<crate::Lease> {
        let now = self.clock_param();
        self.locked(tenant, |tx, s, _| {
            let stored = get_sql(tx, s, tenant, crate::lease::LEASE_TABLE, name)?;
            let now = match now {
                Some(n) => n,
                None => tx.query_one(&format!("SELECT {DB_NOW}"), &[])?.get(0),
            };
            let (l, v) = crate::lease::touched(name, stored.as_ref().map(|r| r.value.as_slice()), token, now, &self.config.lease, ttl)?;
            // The value only: the record keeps its revision, and the tenant's head does not move.
            execute(tx, s, "UPDATE kernel_record SET value = $3 WHERE scope = $1 AND key = $2", &[&scope(tenant, crate::lease::LEASE_TABLE), &name, &v])?;
            Ok(l)
        })
    }

    fn amend(&self, tenant: &Tenant, table: &str, key: &str, f: &mut crate::Amendment<'_>) -> Result<bool> {
        crate::store::check_writable("table", table)?;
        crate::store::check_name("key", key)?;
        // The tenant's row must exist to be locked (head 0: no revision yet; `tenants` lists only those with one).
        self.with_client(|c| Ok(c.execute("INSERT INTO kernel_tenant (tenant, head) VALUES ($1, 0) ON CONFLICT (tenant) DO NOTHING", &[&tenant.as_str()])?))?;
        self.locked(tenant, |tx, s, (head, _)| {
            let stored = get_sql(tx, s, tenant, table, key)?;
            let Some(v) = f(stored.as_ref().map(|r| r.value.as_slice()))? else { return Ok(false) };
            // The value only: an existing record keeps its revision, and the tenant's head does not move.
            execute(
                tx,
                s,
                "INSERT INTO kernel_record (scope, tenant, tbl, key, value, rev) VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (scope, key) DO UPDATE SET value = excluded.value",
                &[&scope(tenant, table), &tenant.as_str(), &table, &key, &v, &to_i64(head)?],
            )?;
            Ok(true)
        })
    }

    fn head(&self, tenant: &Tenant) -> Result<Revision> {
        let mut c = self.pool.get()?;
        let Conn { client, stmts } = &mut *c;
        Ok(head_of(client, stmts, tenant)?.0)
    }

    fn oldest(&self, tenant: &Tenant) -> Result<Revision> {
        let mut c = self.pool.get()?;
        let Conn { client, stmts } = &mut *c;
        Ok(head_of(client, stmts, tenant)?.1)
    }

    fn read(&self, tenant: &Tenant, from: Revision, limit: usize) -> Result<Page> {
        check_limit(limit)?;
        let lim = limit.min(i64::MAX as usize) as i64;
        self.reading(|c, s| {
            let (head, oldest) = head_of(c, s, tenant)?;
            let from = read_start(from, oldest)?;
            let rows = query(c, s, "SELECT rev, idx, stream, seq, kind, data, at_ms FROM kernel_event WHERE tenant = $1 AND rev >= $2 ORDER BY rev, idx LIMIT $3", &[
                &tenant.as_str(),
                &to_i64(from)?,
                &lim,
            ])?;
            let mut events: Vec<Event> = rows.iter().map(event_of).collect();
            let mut more = false;
            if events.len() == limit {
                let last = &events[events.len() - 1];
                let (rev, idx) = (to_i64(last.revision)?, last.index as i32);
                let rest = query(c, s, "SELECT rev, idx, stream, seq, kind, data, at_ms FROM kernel_event WHERE tenant = $1 AND rev = $2 AND idx > $3 ORDER BY idx", &[
                    &tenant.as_str(),
                    &rev,
                    &idx,
                ])?;
                events.extend(rest.iter().map(event_of));
                more = query_opt(c, s, "SELECT 1 FROM kernel_event WHERE tenant = $1 AND rev > $2 LIMIT 1", &[&tenant.as_str(), &rev])?.is_some();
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
        let lim = limit.min(i64::MAX as usize) as i64;
        self.reading(|c, s| {
            let (head, oldest) = head_of(c, s, tenant)?;
            let row = query_opt(c, s, "SELECT last_seq, oldest_seq FROM kernel_stream WHERE tenant = $1 AND stream = $2", &[&tenant.as_str(), &stream])?;
            let (last_seq, oldest_seq) = row.map(|r| (rev_of(r.get(0)), rev_of(r.get(1)))).unwrap_or((0, 1));
            let from_seq = from_seq.max(1);
            if from_seq < oldest_seq {
                return Err(Error::Compacted { oldest, oldest_seq: Some(oldest_seq) });
            }
            let rows = query(c, s, "SELECT rev, idx, stream, seq, kind, data, at_ms FROM kernel_event WHERE tenant = $1 AND stream = $2 AND seq >= $3 ORDER BY seq LIMIT $4", &[
                &tenant.as_str(),
                &stream,
                &to_i64(from_seq)?,
                &lim,
            ])?;
            Ok(StreamPage { events: rows.iter().map(event_of).collect(), last_seq, as_of: head })
        })
    }

    fn get(&self, tenant: &Tenant, table: &str, key: &str) -> Result<Option<Record>> {
        check_name("table", table)?;
        let mut c = self.pool.get()?;
        let Conn { client, stmts } = &mut *c;
        get_sql(client, stmts, tenant, table, key)
    }

    fn scan(&self, tenant: &Tenant, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<RecordPage> {
        check_name("table", table)?;
        check_limit(limit)?;
        self.reading(|c, s| {
            let (head, _) = head_of(c, s, tenant)?;
            Ok(RecordPage { records: scan_sql(c, s, tenant, table, prefix, after, limit)?, as_of: head })
        })
    }

    fn compact(&self, tenant: &Tenant, before: Revision) -> Result<Revision> {
        self.locked(tenant, |tx, s, (head, oldest)| {
            if before > head + 1 {
                return Err(Error::Invalid(format!("compact before {before}: the head is {head}")));
            }
            if before <= oldest {
                return Ok(oldest);
            }
            let (t, b) = (tenant.as_str(), to_i64(before)?);
            execute(
                tx,
                s,
                "UPDATE kernel_stream SET oldest_seq = GREATEST(oldest_seq,
                   COALESCE((SELECT MAX(e.seq) + 1 FROM kernel_event e WHERE e.tenant = $1 AND e.stream = kernel_stream.stream AND e.rev < $2), 0))
                 WHERE tenant = $1",
                &[&t, &b],
            )?;
            execute(tx, s, "DELETE FROM kernel_event WHERE tenant = $1 AND rev < $2", &[&t, &b])?;
            execute(tx, s, "UPDATE kernel_tenant SET oldest = $2 WHERE tenant = $1", &[&t, &b])?;
            Ok(before)
        })
    }

    fn tenants(&self) -> Result<Vec<Tenant>> {
        let mut c = self.pool.get()?;
        let Conn { client, stmts } = &mut *c;
        let rows = query(client, stmts, "SELECT tenant FROM kernel_tenant WHERE head > 0 ORDER BY tenant", &[])?;
        rows.iter().map(|r| Tenant::new(r.get::<_, String>(0))).collect()
    }

    fn component_versions(&self) -> Result<Vec<(String, u32)>> {
        let mut c = self.pool.get()?;
        let Conn { client, stmts } = &mut *c;
        let rows = query(client, stmts, "SELECT component, version FROM kernel_component ORDER BY component", &[])?;
        Ok(rows.iter().map(|r| (r.get::<_, String>(0), r.get::<_, i32>(1).max(0) as u32)).collect())
    }
}

/// For tests against a real database: `MASCC_TEST_POSTGRES_URL` names it; each test gets a schema of its own, dropped
/// when the [`TestSchema`] is.
pub mod testing {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::sync::Once;

    /// The environment variable that names the test database.
    pub const URL_VAR: &str = "MASCC_TEST_POSTGRES_URL";

    /// The test database's URL, or None (and one line to stderr, once per process: the tests skip).
    pub fn url() -> Option<String> {
        match std::env::var(URL_VAR) {
            Ok(u) if !u.trim().is_empty() => Some(u),
            _ => {
                static ONCE: Once = Once::new();
                ONCE.call_once(|| eprintln!("postgres: tests skipped ({URL_VAR} is not set; see crates/shared/kernel/src/postgres.rs)"));
                None
            }
        }
    }

    /// Whether the Postgres tests run.
    pub fn enabled() -> bool {
        url().is_some()
    }

    /// A schema of its own in the test database: [`TestSchema::url`] names it; dropped (with everything in it) on drop.
    pub struct TestSchema {
        base: String,
        pub name: String,
    }

    impl TestSchema {
        /// A new schema name in the database `base` (not made yet: the store makes it).
        pub fn new(base: &str) -> TestSchema {
            static N: AtomicU64 = AtomicU64::new(0);
            let mut r = [0u8; 4];
            let _ = getrandom::getrandom(&mut r);
            let name = format!("mascc_t{}_{}_{:08x}", std::process::id(), N.fetch_add(1, Ordering::SeqCst), u32::from_be_bytes(r));
            TestSchema { base: base.to_string(), name }
        }

        /// The database's URL with this schema.
        pub fn url(&self) -> String {
            with_schema(&self.base, &self.name)
        }
    }

    impl Drop for TestSchema {
        fn drop(&mut self) {
            if let Ok(mut c) = connect(&self.base) {
                let _ = c.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{}\" CASCADE", self.name));
            }
        }
    }

    /// `url` naming `schema` (replacing a schema it names).
    pub fn with_schema(url: &str, schema: &str) -> String {
        let (conn, _) = split_schema(url);
        if conn.starts_with("postgres://") || conn.starts_with("postgresql://") {
            let sep = if conn.contains('?') { '&' } else { '?' };
            format!("{conn}{sep}{SCHEMA_PARAM}={schema}")
        } else {
            format!("{conn} {SCHEMA_PARAM}={schema}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suite::Subject;
    use crate::{NewEvent, StoreExt, WriteOptions};
    use testing::TestSchema;

    fn base() -> String {
        testing::url().expect("checked by the caller")
    }

    fn make(config: StoreConfig) -> Subject {
        let schema = TestSchema::new(&base());
        let store = PostgresStore::open(&schema.url(), config).unwrap();
        Subject::new(Arc::new(store)).guard(schema)
    }

    crate::store_suite!(make, when testing::enabled());

    fn t() -> Tenant {
        Tenant::local()
    }

    #[test]
    fn parallel_writers_and_cursor_readers() {
        if !testing::enabled() {
            return;
        }
        crate::suite::parallel_writers_and_cursor_readers(&make);
    }

    #[test]
    fn tls_modes_from_the_url() {
        let mode = |u: &str| ssl_mode(u).unwrap();
        assert_eq!(mode("postgres://u:p@db.example.com:5432/x"), SslMode::VerifyFull, "a remote host: verify-full by default");
        assert_eq!(mode("host=db.example.com user=u"), SslMode::VerifyFull);
        assert_eq!(mode("postgres://u@localhost/x"), SslMode::Prefer, "this machine: prefer");
        assert_eq!(mode("postgres://u@127.0.0.1:5/x"), SslMode::Prefer);
        assert_eq!(mode("postgres://u@[::1]/x"), SslMode::Prefer);
        assert_eq!(mode("host=/var/run/postgresql user=u"), SslMode::Prefer);
        assert_eq!(mode("postgres://u@localhost,db.example.com/x"), SslMode::VerifyFull, "every host must be local");
        assert_eq!(mode("postgres://u@localhost/x?sslmode=verify-full"), SslMode::VerifyFull);
        assert_eq!(mode("postgres://u@db.example.com/x?sslmode=require"), SslMode::Require);
        assert_eq!(mode("postgres://u@db.example.com/x?sslmode=verify-ca&schema=s"), SslMode::VerifyCa);
        assert_eq!(mode("host=db.example.com sslmode=disable"), SslMode::Disable);
        assert!(matches!(ssl_mode("postgres://u@db/x?sslmode=allow"), Err(Error::Invalid(_))));
        assert!(matches!(ssl_mode("postgres://u@db/x?sslmode=verify-full&sslrootcert=/no/such/file.pem"), Err(Error::Invalid(m)) if m.contains("/no/such/file.pem")));
        let p = split_params("postgres://u@h/db?sslrootcert=%2Fetc%2Fca%20x.pem&schema=b&application_name=a&sslmode=verify-ca");
        assert_eq!(
            p,
            ConnParams { conn: "postgres://u@h/db?application_name=a".into(), schema: Some("b".into()), sslmode: Some("verify-ca".into()), sslrootcert: Some("/etc/ca x.pem".into()) }
        );
        assert_eq!(split_params("host=h sslmode=require sslrootcert=system").conn, "host=h");
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
    }

    /// A server without TLS (the test server, unless `MASCC_TEST_POSTGRES_TLS_CA` says it has TLS on) under a mode that
    /// needs TLS: refused, and the message says what to put in the URL (the stock image in a compose network).
    #[test]
    fn tls_needed_but_not_offered_says_what_to_do() {
        let Some(base) = testing::url() else { return };
        if std::env::var("MASCC_TEST_POSTGRES_TLS_CA").is_ok() {
            return;
        }
        let url = split_schema(&base).0;
        let sep = if url.contains('?') { '&' } else { '?' };
        let e = connect(&format!("{url}{sep}sslmode=require")).err().expect("a server without TLS is refused under require");
        let m = e.to_string();
        assert!(matches!(e, Error::Postgres(_)), "{m}");
        assert!(m.contains("server does not support TLS") && m.contains("sslmode=disable or sslmode=prefer"), "{m}");
        connect(&format!("{url}{sep}sslmode=prefer")).expect("prefer falls back to no TLS");
    }

    /// TLS against a real server: `MASCC_TEST_POSTGRES_TLS_CA` names a PEM file with the CA that signed the test
    /// server's certificate, which names `localhost` only (not `127.0.0.1`).
    #[test]
    fn tls_against_a_server() {
        let (Some(base), Ok(ca)) = (testing::url(), std::env::var("MASCC_TEST_POSTGRES_TLS_CA")) else {
            eprintln!("postgres TLS: skipped (MASCC_TEST_POSTGRES_TLS_CA is not set)");
            return;
        };
        let cfg: postgres::Config = split_schema(&base).0.parse().unwrap();
        let mut kv = format!("port={} dbname={}", cfg.get_ports().first().copied().unwrap_or(5432), cfg.get_dbname().unwrap_or("postgres"));
        if let Some(u) = cfg.get_user() {
            kv += &format!(" user={u}");
        }
        if let Some(pw) = cfg.get_password() {
            kv += &format!(" password={}", String::from_utf8_lossy(pw));
        }
        let encrypted = |host: &str, params: &str| -> Result<bool> {
            let mut c = connect(&format!("host={host} {kv} {params}"))?;
            Ok(c.query_one("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()", &[])?.get(0))
        };
        let refused = |r: Result<bool>| match r {
            Err(e @ Error::Postgres(_)) => e.to_string().contains("certificate"),
            _ => false,
        };
        assert!(encrypted("localhost", &format!("sslmode=verify-full sslrootcert={ca}")).unwrap());
        assert!(refused(encrypted("localhost", "sslmode=verify-full")), "a CA the built-in roots do not hold is refused");
        assert!(refused(encrypted("127.0.0.1", &format!("sslmode=verify-full sslrootcert={ca}"))), "the certificate does not name 127.0.0.1");
        assert!(encrypted("127.0.0.1", &format!("sslmode=verify-ca sslrootcert={ca}")).unwrap(), "verify-ca checks the chain, not the name");
        assert!(refused(encrypted("127.0.0.1", "sslmode=verify-ca")), "verify-ca still checks the chain");
        assert!(encrypted("127.0.0.1", "sslmode=require").unwrap(), "require: encrypted, unchecked");
        assert!(encrypted("127.0.0.1", &format!("sslmode=require sslrootcert={ca}")).unwrap());
        assert!(refused(encrypted("localhost", "sslmode=require sslrootcert=system")), "require with roots given checks the chain");
        assert!(encrypted("127.0.0.1", "").unwrap(), "this machine by default: prefer, and the server offers TLS");
        assert!(!encrypted("127.0.0.1", "sslmode=disable").unwrap());

        // A store on a verify-full URL: its pool and its listener connect with the same TLS.
        let schema = TestSchema::new(&base);
        let url = format!("postgres://{}{}@localhost:{}/{}?sslmode=verify-full&sslrootcert={}", cfg.get_user().unwrap_or("postgres"),
            cfg.get_password().map(|p| format!(":{}", String::from_utf8_lossy(p))).unwrap_or_default(),
            cfg.get_ports().first().copied().unwrap_or(5432), cfg.get_dbname().unwrap_or("postgres"), ca);
        let url = testing::with_schema(&url, &schema.name);
        let a = Arc::new(PostgresStore::open(&url, StoreConfig::default()).unwrap());
        let b = PostgresStore::open(&url, StoreConfig::default()).unwrap();
        let waiter = {
            let a = a.clone();
            std::thread::spawn(move || {
                let opts = crate::WaitOptions { limit: 10, timeout: Duration::from_secs(30), poll: Duration::from_secs(3600) };
                crate::wait_from(a.as_ref(), &t(), 1, &opts, None).unwrap().events.len()
            })
        };
        std::thread::sleep(Duration::from_millis(200));
        b.write_with(&t(), &WriteOptions::default(), |txn| txn.append("s", &[NewEvent::new("e", "x")], crate::ExpectSeq::Any).map(|_| vec![])).unwrap();
        assert_eq!(waiter.join().unwrap(), 1, "woken by the listener, over TLS");
        let ssl: bool = a.with_client(|c| Ok(c.query_one("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()", &[])?.get(0))).unwrap();
        assert!(ssl);
    }

    #[test]
    fn urls_and_schemas() {
        assert_eq!(split_schema("postgres://u:p@h/db?schema=b1&connect_timeout=5&sslmode=require"), ("postgres://u:p@h/db?connect_timeout=5".into(), Some("b1".into())), "mascc reads sslmode itself");
        assert_eq!(split_schema("postgres://u@h/db?schema=b1"), ("postgres://u@h/db".into(), Some("b1".into())));
        assert_eq!(split_schema("postgres://u@h/db"), ("postgres://u@h/db".into(), None));
        assert_eq!(split_schema("host=h user=u schema=s dbname=d"), ("host=h user=u dbname=d".into(), Some("s".into())));
        assert_eq!(testing::with_schema("postgres://u@h/db?schema=a&x=y", "b"), "postgres://u@h/db?x=y&schema=b");
        assert_eq!(testing::with_schema("host=h", "b"), "host=h schema=b");
        assert_eq!(redact("postgres://ada:secret@db:5432/b?schema=x"), "postgres://ada:***@db:5432/b");
        assert_eq!(redact("host=h password=secret"), "host=h password=***");
        for ok in ["public", "_x", "board_1"] {
            check_schema(ok).unwrap();
        }
        for bad in ["", "1x", "A", "a-b", "a\"b", &"x".repeat(49)] {
            assert!(check_schema(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn components_migrate_once_with_their_own_versions() {
        if !testing::enabled() {
            return;
        }
        let schema = TestSchema::new(&base());
        let s = PostgresStore::open(&schema.url(), StoreConfig::default()).unwrap();
        let board = Component::new("board").pg_sql("items", "CREATE TABLE board_item (id TEXT PRIMARY KEY)").pg_sql("labels", "ALTER TABLE board_item ADD COLUMN labels TEXT");
        assert_eq!(s.migrate(&board).unwrap(), Migrated { component: "board".into(), from: 0, to: 2 });
        assert_eq!(s.migrate(&board).unwrap(), Migrated { component: "board".into(), from: 2, to: 2 });
        assert_eq!(s.component_versions().unwrap(), vec![("board".into(), 2), ("kernel".into(), KERNEL_VERSION)]);
        let older = Component::new("board").pg_sql("items", "CREATE TABLE board_item (id TEXT PRIMARY KEY)");
        assert!(matches!(s.migrate(&older), Err(Error::NewerComponent { version: 2, known: 1, .. })));
        // A failed step keeps nothing.
        let bad = Component::new("broken").pg_sql("ok", "CREATE TABLE broken_a (x int)").pg_sql("bad", "THIS IS NOT SQL");
        assert!(s.migrate(&bad).is_err());
        let has = s.with_client(|c| Ok(c.query_opt("SELECT 1 FROM pg_tables WHERE schemaname = $1 AND tablename = 'broken_a'", &[&s.schema()])?.is_some())).unwrap();
        assert!(!has);
        assert!(!s.component_versions().unwrap().iter().any(|(c, _)| c == "broken"));
        assert!(matches!(s.migrate(&Component::new("kernel")), Err(Error::Invalid(_))));
        // The store still works after a failed migration.
        s.write_with(&t(), &WriteOptions::default(), |txn| txn.put("t", "k", b"v", crate::Expect::Any).map(|_| vec![])).unwrap();

        // Many processes opening one new database at once migrate it once.
        let fresh = TestSchema::new(&base());
        let url = fresh.url();
        let opened: Vec<_> = (0..6)
            .map(|_| {
                let url = url.clone();
                std::thread::spawn(move || {
                    let s = PostgresStore::open(&url, StoreConfig::default()).unwrap();
                    let c = Component::<PgMigration>::new("board").pg_sql("items", "CREATE TABLE board_item (id TEXT PRIMARY KEY)");
                    s.migrate(&c).unwrap()
                })
            })
            .collect();
        let ran: Vec<Migrated> = opened.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(ran.iter().filter(|m| m.from == 0).count(), 1, "{ran:?}");
    }

    /// Two stores on one database (two processes): one revision counter, and a waiter on one wakes on the other's
    /// commit by NOTIFY, with polling off.
    #[test]
    fn a_second_store_on_the_same_database_wakes_by_notify() {
        if !testing::enabled() {
            return;
        }
        let schema = TestSchema::new(&base());
        let a = Arc::new(PostgresStore::open(&schema.url(), StoreConfig::default()).unwrap());
        let b = Arc::new(PostgresStore::open(&schema.url(), StoreConfig::default()).unwrap());
        for i in 0..20 {
            let opts = crate::WaitOptions { limit: 10, timeout: Duration::from_secs(40), poll: Duration::from_secs(3600) };
            let cursor = a.head(&t()).unwrap() + 1;
            let waiter = {
                let a = a.clone();
                std::thread::spawn(move || {
                    let started = Instant::now();
                    (crate::wait_from(a.as_ref(), &t(), cursor, &opts, None).unwrap(), started.elapsed())
                })
            };
            std::thread::sleep(Duration::from_millis(if i % 2 == 0 { 30 } else { 0 }));
            let rev = b
                .write_with(&t(), &WriteOptions::default(), |txn| {
                    txn.append("s", &[NewEvent::new("e", format!("{i}"))], crate::ExpectSeq::Any)?;
                    Ok(vec![])
                })
                .unwrap()
                .revision;
            assert_eq!(rev, i + 1, "one counter for both stores");
            let (page, took) = waiter.join().unwrap();
            assert!(took < Duration::from_secs(20), "wait {i} missed its notification: it took {took:?}");
            assert_eq!(page.events.len(), 1);
            assert_eq!(page.events[0].revision, rev);
        }
        // A rollback notifies nothing a waiter could act on, and takes no revision.
        let rolled = b.transact(&t(), &mut |txn| {
            txn.append("s", &[NewEvent::new("e", "no")], crate::ExpectSeq::Any)?;
            Ok(TxnEnd::Rollback(vec![]))
        });
        assert_eq!(rolled.unwrap().revision, None);
        assert_eq!(a.head(&t()).unwrap(), 20);
    }

    /// Writers of one tenant from two stores in parallel, with rollbacks and failures among them: the revisions taken
    /// are exactly 1..=n, and a cursor reader on the other store sees every one, once, in order.
    #[test]
    fn writers_of_two_processes_on_one_tenant() {
        if !testing::enabled() {
            return;
        }
        let schema = TestSchema::new(&base());
        let opts = PostgresOptions { pool: 4, ..Default::default() };
        let a = Arc::new(PostgresStore::open_with(&schema.url(), StoreConfig::default(), opts.clone()).unwrap());
        let b = Arc::new(PostgresStore::open_with(&schema.url(), StoreConfig::default(), opts).unwrap());
        const W: usize = 8;
        const N: usize = 40;
        let writers: Vec<_> = (0..W)
            .map(|w| {
                let s = if w % 2 == 0 { a.clone() } else { b.clone() };
                std::thread::spawn(move || {
                    let mut revs = vec![];
                    for i in 0..N {
                        let r = s.write_with(&t(), &WriteOptions::default(), |txn| {
                            txn.append(&format!("w{w}"), &[NewEvent::new("e", format!("{w}:{i}"))], crate::ExpectSeq::Seq(revs.len() as u64))?;
                            if i % 7 == 3 {
                                return Err(Error::caller("fails"));
                            }
                            Ok(vec![])
                        });
                        if let Ok(c) = r {
                            revs.push(c.revision);
                        }
                    }
                    revs
                })
            })
            .collect();
        let reader = {
            let b = b.clone();
            std::thread::spawn(move || {
                let mut seen = vec![];
                let mut cursor = 1;
                let total = W * (N - N.div_ceil(7));
                let opts = crate::WaitOptions { limit: 7, timeout: Duration::from_secs(30), poll: Duration::from_millis(200) };
                while seen.len() < total {
                    let page = crate::wait_from(b.as_ref(), &t(), cursor, &opts, None).unwrap();
                    assert!(!page.events.is_empty() || page.next == cursor, "a timeout with nothing");
                    seen.extend(page.events.iter().map(|e| e.revision));
                    cursor = page.next;
                }
                seen
            })
        };
        let mut all: Vec<u64> = writers.into_iter().flat_map(|h| h.join().unwrap()).collect();
        all.sort();
        let n = all.len() as u64;
        assert_eq!(all, (1..=n).collect::<Vec<_>>(), "gapless");
        assert_eq!(reader.join().unwrap(), (1..=n).collect::<Vec<_>>(), "the reader saw every revision once, in order");
    }

    /// Postgres text cannot hold a NUL; a read naming one finds what the other backends would (nothing, or the keys
    /// above it) rather than failing.
    #[test]
    fn reads_with_a_nul_find_what_other_backends_do() {
        if !testing::enabled() {
            return;
        }
        let s = make(StoreConfig::default());
        let st = s.store.as_ref();
        st.write_with(&t(), &WriteOptions::default(), |txn| {
            for k in ["a", "ab", "ab\u{1}", "b"] {
                txn.put("t", k, b"v", crate::Expect::Any)?;
            }
            Ok(vec![])
        })
        .unwrap();
        assert_eq!(st.get(&t(), "t", "a\0").unwrap(), None);
        assert!(st.scan(&t(), "t", "\0", None, 10).unwrap().records.is_empty());
        let keys: Vec<String> = st.scan(&t(), "t", "", Some("ab\0x"), 10).unwrap().records.into_iter().map(|r| r.key).collect();
        assert_eq!(keys, ["ab\u{1}", "b"]);
        let mut inside = None;
        st.write_with(&t(), &WriteOptions::default(), |txn| {
            inside = Some(txn.get("t", "\0")?);
            Ok(vec![])
        })
        .unwrap();
        assert_eq!(inside, Some(None));
    }

    /// A database made by the kernel's first version (records keyed by tenant, table and key) is upgraded in place:
    /// the records keep their values and revisions, and the digest the upgrade computes in SQL is the one the store
    /// computes (they are found, overwritten in place, and deleted).
    #[test]
    fn a_version_1_database_is_upgraded() {
        if !testing::enabled() {
            return;
        }
        let schema = TestSchema::new(&base());
        let mut c = connect(&schema.url()).unwrap();
        let name = &schema.name;
        c.batch_execute(&format!("CREATE SCHEMA \"{name}\"; SET search_path TO \"{name}\"; {KERNEL_V1}; {COMPONENT_TABLE};
             INSERT INTO kernel_component VALUES ('kernel', 1, 0);
             INSERT INTO kernel_tenant (tenant, head) VALUES ('acme', 2), ('ünï', 1);
             INSERT INTO kernel_record (tenant, tbl, key, value, rev) VALUES
               ('acme', 'items', 'a', 'A', 1), ('acme', 'items', 'b', 'B', 2), ('acme', 'other', 'a', 'X', 2), ('ünï', 'tâble', 'kéy', 'U', 1);"))
            .unwrap();
        let s = PostgresStore::open(&schema.url(), StoreConfig::default()).unwrap();
        assert_eq!(s.component_versions().unwrap(), vec![("kernel".into(), KERNEL_VERSION)]);
        let acme = Tenant::new("acme").unwrap();
        let uni = Tenant::new("ünï").unwrap();
        let rec = s.get(&acme, "items", "b").unwrap().unwrap();
        assert_eq!((rec.value.as_slice(), rec.revision), (&b"B"[..], 2));
        assert_eq!(s.get(&uni, "tâble", "kéy").unwrap().unwrap().value, b"U");
        let keys: Vec<String> = s.scan(&acme, "items", "", None, 10).unwrap().records.into_iter().map(|r| r.key).collect();
        assert_eq!(keys, ["a", "b"]);
        s.write_with(&acme, &WriteOptions::default(), |txn| {
            txn.put("items", "a", b"A2", crate::Expect::Revision(1))?;
            txn.delete("items", "b", crate::Expect::Revision(2))?;
            Ok(vec![])
        })
        .unwrap();
        let n: i64 = c.query_one(&format!("SELECT count(*) FROM \"{name}\".kernel_record"), &[]).unwrap().get(0);
        assert_eq!(n, 3, "updated and deleted in place, not beside the old rows");
        assert_eq!(s.get(&acme, "other", "a").unwrap().unwrap().value, b"X");
    }

    /// The listener's connection is killed (`pg_terminate_backend`): while it is down a waiter still wakes by its
    /// poll; a waiter that does not poll wakes when the listener comes back (it bumps every tenant, for what it may have
    /// missed); and after that, notifications wake waiters again.
    #[test]
    fn the_listener_reconnects() {
        if !testing::enabled() {
            return;
        }
        let schema = TestSchema::new(&base());
        let down = Duration::from_secs(3);
        let a = Arc::new(PostgresStore::open_with(&schema.url(), StoreConfig::default(), PostgresOptions { reconnect: down, ..Default::default() }).unwrap());
        let b = PostgresStore::open_with(&schema.url(), StoreConfig::default(), PostgresOptions { listen: false, ..Default::default() }).unwrap();
        let mut admin = connect(&base()).unwrap();
        let listener_sql = format!("SELECT pid FROM pg_stat_activity WHERE application_name = '{}'", a.listener_name());
        let listener = |admin: &mut Client| -> Option<i32> { admin.query_opt(&listener_sql, &[]).unwrap().map(|r| r.get(0)) };
        let first = listener(&mut admin).expect("a's listener is connected");
        let emit = |i: u64| {
            b.write_with(&t(), &WriteOptions::default(), |txn| txn.append("s", &[NewEvent::new("e", format!("{i}"))], crate::ExpectSeq::Any).map(|_| vec![])).unwrap().revision
        };
        let waiter = |cursor: Revision, poll: Duration| {
            let a = a.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                let page = crate::wait_from(a.as_ref(), &t(), cursor, &crate::WaitOptions { limit: 10, timeout: Duration::from_secs(60), poll }, None).unwrap();
                (page.events.len(), started.elapsed())
            })
        };
        let no_poll = Duration::from_secs(3600);

        // A waiter that does not poll, from before the kill: the writes it waits for happen while the listener is
        // down, and their notifications are lost; the listener's return wakes it. (Its first read must come before
        // the writes: a's pool is warmed so it needs no new connection, and it has ample time to get to its wait.)
        assert_eq!(a.head(&t()).unwrap(), 0);
        let blind = waiter(1, no_poll);
        std::thread::sleep(Duration::from_millis(500));
        let killed: bool = admin.query_one("SELECT pg_terminate_backend($1)", &[&first]).unwrap().get(0);
        assert!(killed);
        let mut gone = Instant::now();
        while listener(&mut admin) == Some(first) {
            assert!(gone.elapsed() < Duration::from_secs(10), "the listener's backend did not go");
            std::thread::sleep(Duration::from_millis(20));
        }
        gone = Instant::now();
        assert_eq!(emit(1), 1);
        // A polling waiter wakes while the listener is still down.
        let polling = waiter(2, Duration::from_millis(200));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(emit(2), 2);
        let (n, took) = polling.join().unwrap();
        assert_eq!(n, 1);
        assert!(gone.elapsed() < down, "the poll woke it, before the listener came back (took {took:?})");
        let (n, took) = blind.join().unwrap();
        assert_eq!(n, 2, "it slept through both writes");
        assert!(took >= down && took < Duration::from_secs(30), "woken by the reconnect, not before: {took:?}");

        // Reconnected: a new backend listens, and a notification wakes a waiter that does not poll.
        let second = listener(&mut admin).expect("the listener reconnected");
        assert_ne!(second, first);
        for i in 3..6 {
            let w = waiter(i, no_poll);
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(emit(i), i);
            let (n, took) = w.join().unwrap();
            assert_eq!(n, 1);
            assert!(took < Duration::from_secs(20), "the reconnected listener missed a notification: {took:?}");
        }
    }

    #[test]
    fn the_database_clock() {
        if !testing::enabled() {
            return;
        }
        let schema = TestSchema::new(&base());
        let manual = Arc::new(crate::ManualClock::new(0));
        let s = PostgresStore::open_with(&schema.url(), StoreConfig { clock: manual, lease: Default::default() }, PostgresOptions { clock: PgClock::Database, ..Default::default() }).unwrap();
        let sys = crate::SystemClock.now_ms();
        assert!((s.now_ms() - sys).abs() < 60_000, "the database's clock, not the config's (0)");
        let mut lease = None;
        s.write_with(&t(), &WriteOptions::default(), |txn| {
            lease = Some(txn.acquire_lease("l", "a", Some(Duration::from_secs(10)))?);
            Ok(vec![])
        })
        .unwrap();
        let l = lease.unwrap();
        assert!((l.acquired_at_ms - sys).abs() < 60_000, "{l:?}");
        let touched = s.touch_lease(&t(), "l", l.token, None).unwrap();
        assert!(touched.expires_at_ms >= l.expires_at_ms - 10_000);
        let e = s.read(&t(), 1, 10).unwrap().events;
        assert!((e[0].time_ms - sys).abs() < 60_000);
    }

    #[test]
    fn a_writer_held_up_past_the_lock_timeout_is_busy() {
        if !testing::enabled() {
            return;
        }
        let schema = TestSchema::new(&base());
        let s = Arc::new(PostgresStore::open_with(&schema.url(), StoreConfig::default(), PostgresOptions { lock_timeout: Duration::from_millis(200), ..Default::default() }).unwrap());
        s.write_with(&t(), &WriteOptions::default(), |_| Ok(vec![])).unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let s = s.clone();
            std::thread::spawn(move || {
                s.write_with(&t(), &WriteOptions::default(), |_| {
                    held_tx.send(()).unwrap();
                    let _ = go_rx.recv_timeout(Duration::from_secs(30));
                    Ok(vec![])
                })
                .unwrap()
            })
        };
        held_rx.recv().unwrap();
        let r = s.write_with(&t(), &WriteOptions::default(), |_| Ok(vec![]));
        assert!(matches!(r, Err(Error::Busy { waited_ms }) if waited_ms >= 150), "{r:?}");
        // Another tenant is not held up.
        s.write_with(&Tenant::new("other").unwrap(), &WriteOptions::default(), |_| Ok(vec![])).unwrap();
        go_tx.send(()).unwrap();
        assert_eq!(holder.join().unwrap().revision, 2);
        assert_eq!(s.write_with(&t(), &WriteOptions::default(), |_| Ok(vec![])).unwrap().revision, 3, "the busy writer took no revision");
    }
}
