//! The storage trait: [`Store`] (reads, and the write transaction) and [`Txn`] (what a write transaction can do).
//!
//! A backend implements the primitives (the `*_raw` methods of [`Txn`], and [`Store`]'s required methods). The
//! semantics on top of them (expectations, compare-and-set, idempotency, leases) are provided methods, written once
//! here, so every backend agrees on them.

use crate::lease::{self, Lease, LeaseBounds};
use crate::{Clock, Error, Hint, Result, SystemClock};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// A position in a tenant's log. Revisions start at 1; 0 means "nothing yet".
pub type Revision = u64;

/// Tables and streams whose name starts with this are the kernel's own (leases, idempotency keys). A caller may read
/// them but not write them.
pub const RESERVED_PREFIX: &str = "kernel.";

/// The idempotency keys of committed writes: key → the revision (8 bytes, big-endian) and the result.
pub(crate) const IDEMPOTENCY_TABLE: &str = "kernel.idempotency";

/// Longest name (tenant, table, key, stream, event kind), in bytes.
pub const MAX_NAME: usize = 1024;

/// A tenant: an organisation in a hosted service, or the one implicit tenant of local use.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Tenant(String);

impl Tenant {
    pub fn new(id: impl Into<String>) -> Result<Tenant> {
        let id = id.into();
        check_name("tenant", &id)?;
        Ok(Tenant(id))
    }

    /// The implicit tenant of local, single-tenant use.
    pub fn local() -> Tenant {
        Tenant("local".to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Tenant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A keyed record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub table: String,
    pub key: String,
    pub value: Vec<u8>,
    /// The revision of the write that last set it.
    pub revision: Revision,
}

/// An event to append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEvent {
    /// What happened, as the component names it (the kernel does not interpret it).
    pub kind: String,
    pub data: Vec<u8>,
}

impl NewEvent {
    pub fn new(kind: impl Into<String>, data: impl Into<Vec<u8>>) -> NewEvent {
        NewEvent { kind: kind.into(), data: data.into() }
    }
}

/// A stored event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The revision of the transaction that appended it.
    pub revision: Revision,
    /// Its place among the events of its revision, from 0.
    pub index: u32,
    pub stream: String,
    /// Its place in its stream, from 1.
    pub seq: u64,
    pub kind: String,
    pub data: Vec<u8>,
    /// The store's clock when its transaction began, epoch ms (for display: order is by revision).
    pub time_ms: i64,
}

/// A read of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    /// The events, in revision order, then index. A revision's events are never split across pages.
    pub events: Vec<Event>,
    /// The tenant's revision the read reflects: every event at or below it from the start cursor is either here or
    /// at or after `next`.
    pub as_of: Revision,
    /// The cursor to read from next (inclusive).
    pub next: Revision,
}

/// A read of one stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPage {
    pub events: Vec<Event>,
    /// The stream's last sequence (0: empty) as of `as_of`.
    pub last_seq: u64,
    pub as_of: Revision,
}

/// A scan of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordPage {
    pub records: Vec<Record>,
    pub as_of: Revision,
}

/// What a write expects of a key before it writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    /// Nothing.
    Any,
    /// No record under the key.
    Absent,
    /// A record last written at this revision.
    Revision(Revision),
}

impl Expect {
    fn check(self, table: &str, key: &str, actual: Option<Revision>) -> Result<()> {
        let ok = match self {
            Expect::Any => true,
            Expect::Absent => actual.is_none(),
            Expect::Revision(r) => actual == Some(r),
        };
        if ok {
            return Ok(());
        }
        Err(Error::KeyExpectation { table: table.to_string(), key: key.to_string(), expected: self, actual })
    }
}

impl fmt::Display for Expect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Expect::Any => f.write_str("anything"),
            Expect::Absent => f.write_str("no record"),
            Expect::Revision(r) => write!(f, "revision {r}"),
        }
    }
}

/// What an append expects of its stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectSeq {
    Any,
    /// The stream's last sequence is this (0: the stream is empty).
    Seq(u64),
}

/// Options of a write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteOptions {
    /// A repeat of a committed write with this key (per tenant) is not run: it returns the first result. Keys are
    /// kept until the tenant is dropped.
    pub idempotency_key: Option<String>,
}

impl WriteOptions {
    pub fn idempotent(key: impl Into<String>) -> WriteOptions {
        WriteOptions { idempotency_key: Some(key.into()) }
    }
}

/// The result of a committed write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// The revision the write took (for a repeat: the first write's).
    pub revision: Revision,
    /// What the write's body returned (for a repeat: the first write's).
    pub result: Vec<u8>,
    /// A repeat of an idempotent write: nothing was run or written.
    pub replayed: bool,
}

/// How a transaction's body ends: commit, or roll back (and take no revision), each with an output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxnEnd {
    Commit(Vec<u8>),
    Rollback(Vec<u8>),
}

/// The result of [`Store::transact`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transacted {
    /// The revision committed; None if the body rolled back.
    pub revision: Option<Revision>,
    pub output: Vec<u8>,
}

/// What a store is opened with.
#[derive(Clone)]
pub struct StoreConfig {
    /// The only clock lease expiry and event times come from.
    pub clock: Arc<dyn Clock>,
    pub lease: LeaseBounds,
}

impl Default for StoreConfig {
    fn default() -> StoreConfig {
        StoreConfig { clock: Arc::new(SystemClock), lease: LeaseBounds::default() }
    }
}

impl fmt::Debug for StoreConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreConfig").field("lease", &self.lease).finish_non_exhaustive()
    }
}

/// What [`Store::amend`] runs: the stored value (None: no record) to the value to store (None: leave it).
pub type Amendment<'a> = dyn FnMut(Option<&[u8]>) -> Result<Option<Vec<u8>>> + 'a;

/// An ordered, per-tenant store of records, streams and leases.
///
/// Every method is per tenant; nothing one tenant writes is visible to another.
pub trait Store: Send + Sync {
    /// The backend's name (`sqlite`, `memory`, ...).
    fn backend(&self) -> &'static str;

    /// The store's clock, epoch ms.
    fn now_ms(&self) -> i64;

    /// The content-free hint bumped after each commit (see [`crate::wait_from`]).
    fn hint(&self) -> &Hint;

    /// Run `body` in a write transaction of `tenant` that takes the tenant's next revision. Writers of one tenant are
    /// serialised; the body runs exactly once. On [`TxnEnd::Commit`] the transaction commits (and the hint is bumped);
    /// on [`TxnEnd::Rollback`] or an error nothing is kept and no revision is taken. Most callers want [`Store::write`].
    fn transact(&self, tenant: &Tenant, body: &mut dyn FnMut(&mut dyn Txn) -> Result<TxnEnd>) -> Result<Transacted>;

    /// The tenant's last committed revision (0: none).
    fn head(&self, tenant: &Tenant) -> Result<Revision>;

    /// The oldest revision whose events are still kept (1 until a compaction).
    fn oldest(&self, tenant: &Tenant) -> Result<Revision>;

    /// The log from revision `from` (inclusive), at most `limit` events (more if the last revision has more: a
    /// revision is never split). [`Error::Compacted`] if `from` is below [`Store::oldest`].
    fn read(&self, tenant: &Tenant, from: Revision, limit: usize) -> Result<Page>;

    /// One stream from sequence `from_seq` (inclusive), at most `limit` events.
    fn read_stream(&self, tenant: &Tenant, stream: &str, from_seq: u64, limit: usize) -> Result<StreamPage>;

    /// A record (reserved tables included).
    fn get(&self, tenant: &Tenant, table: &str, key: &str) -> Result<Option<Record>>;

    /// The records of a table whose key starts with `prefix`, after `after` (exclusive), in key order.
    fn scan(&self, tenant: &Tenant, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<RecordPage>;

    /// Drop the events below revision `before` (records, stream sequences and idempotency keys stay). Returns the
    /// oldest revision kept. `before` may not be above `head + 1`.
    fn compact(&self, tenant: &Tenant, before: Revision) -> Result<Revision>;

    /// The tenants that have written.
    fn tenants(&self) -> Result<Vec<Tenant>>;

    /// The version of each migrated component.
    fn component_versions(&self) -> Result<Vec<(String, u32)>>;

    /// A write: `body` once in a write transaction; with an idempotency key, a repeat returns the first result
    /// without running `body`. An error from `body` rolls back.
    fn write(&self, tenant: &Tenant, opts: &WriteOptions, body: &mut dyn FnMut(&mut dyn Txn) -> Result<Vec<u8>>) -> Result<Committed> {
        let key = opts.idempotency_key.as_deref();
        if let Some(k) = key {
            check_name("idempotency key", k)?;
        }
        let done = self.transact(tenant, &mut |txn| {
            if let Some(k) = key {
                if let Some(first) = txn.get_raw(IDEMPOTENCY_TABLE, k)? {
                    return Ok(TxnEnd::Rollback(first.value));
                }
            }
            let out = body(txn)?;
            if let Some(k) = key {
                let mut v = txn.revision().to_be_bytes().to_vec();
                v.extend_from_slice(&out);
                txn.put_raw(IDEMPOTENCY_TABLE, k, &v)?;
            }
            Ok(TxnEnd::Commit(out))
        })?;
        match done.revision {
            Some(revision) => Ok(Committed { revision, result: done.output, replayed: false }),
            None => {
                let v = done.output;
                if v.len() < 8 {
                    return Err(Error::Corrupt(format!("idempotency record {key:?} is {} bytes", v.len())));
                }
                let revision = u64::from_be_bytes(v[..8].try_into().expect("8 bytes"));
                Ok(Committed { revision, result: v[8..].to_vec(), replayed: true })
            }
        }
    }

    /// Extend the lease `name` held under `token` to now + `ttl` (clamped to the store's bounds), **without taking a
    /// revision**: the lease's expiry is the only thing that changes, no event is appended, and its record keeps the
    /// revision it had. For heartbeats that must not move the log. [`Error::StaleToken`] if `token` is not the lease's
    /// current, unexpired token.
    ///
    /// The default renews in an ordinary write (which takes a revision); a backend overrides it to take none, as both
    /// backends here do. A Postgres backend: one `UPDATE ... WHERE token = $1 AND expires_at > now()` outside the
    /// revision allocation.
    fn touch_lease(&self, tenant: &Tenant, name: &str, token: Revision, ttl: Option<Duration>) -> Result<Lease> {
        let mut out = None;
        self.transact(tenant, &mut |txn| {
            out = Some(txn.renew_lease(name, token, ttl)?);
            Ok(TxnEnd::Commit(vec![]))
        })?;
        Ok(out.expect("the body ran"))
    }

    /// Read and rewrite one record **without taking a revision**: `f` gets the stored value (None: no record) and
    /// returns the value to store (None: leave it as it is). Whether it stored one.
    ///
    /// For bookkeeping that must not move the log (counters, markers): no event is appended, the head does not move
    /// and no waiter is woken; it is ordered with the tenant's writers (it takes the same lock), so two amends of one
    /// record never lose each other's change. A new record gets the tenant's head as its revision; an existing one
    /// keeps its own. A reader that takes an unchanged head to mean nothing changed does not see an amend.
    ///
    /// The default amends in an ordinary write (which takes a revision); every backend here overrides it to take none.
    fn amend(&self, tenant: &Tenant, table: &str, key: &str, f: &mut Amendment<'_>) -> Result<bool> {
        check_writable("table", table)?;
        check_name("key", key)?;
        let mut wrote = false;
        self.transact(tenant, &mut |txn| {
            let old = txn.get_raw(table, key)?;
            match f(old.as_ref().map(|r| r.value.as_slice()))? {
                Some(v) => {
                    txn.put_raw(table, key, &v)?;
                    wrote = true;
                    Ok(TxnEnd::Commit(vec![]))
                }
                None => Ok(TxnEnd::Rollback(vec![])),
            }
        })?;
        Ok(wrote)
    }

    /// The lease `name` as stored (it may be expired and not yet reaped: compare with [`Store::now_ms`]).
    fn lease(&self, tenant: &Tenant, name: &str) -> Result<Option<Lease>> {
        match self.get(tenant, lease::LEASE_TABLE, name)? {
            Some(r) => lease::decode(name, &r.value).map(Some),
            None => Ok(None),
        }
    }
}

/// Conveniences over [`Store`] for closures that are not `FnMut`.
pub trait StoreExt: Store {
    /// [`Store::write`] with a `FnOnce` body.
    fn write_with(&self, tenant: &Tenant, opts: &WriteOptions, body: impl FnOnce(&mut dyn Txn) -> Result<Vec<u8>>) -> Result<Committed> {
        let mut body = Some(body);
        self.write(tenant, opts, &mut |txn| (body.take().expect("a write's body runs once"))(txn))
    }
}

impl<S: Store + ?Sized> StoreExt for S {}

/// A write transaction of one tenant, at one revision.
///
/// The `*_raw` methods are the backend's primitives: they check nothing and may touch reserved tables. Callers use
/// the provided methods, which check names and expectations.
pub trait Txn {
    fn tenant(&self) -> &Tenant;

    /// The revision this transaction takes.
    fn revision(&self) -> Revision;

    /// The store's clock when the transaction began, epoch ms.
    fn now_ms(&self) -> i64;

    fn lease_bounds(&self) -> LeaseBounds;

    // Backend primitives.

    fn get_raw(&mut self, table: &str, key: &str) -> Result<Option<Record>>;
    fn scan_raw(&mut self, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<Record>>;
    /// Set the record, at this transaction's revision.
    fn put_raw(&mut self, table: &str, key: &str, value: &[u8]) -> Result<()>;
    /// Remove the record; whether there was one.
    fn delete_raw(&mut self, table: &str, key: &str) -> Result<bool>;
    /// The stream's last sequence (0: empty), this transaction's appends included.
    fn last_seq_raw(&mut self, stream: &str) -> Result<u64>;
    /// Append one event; its sequence.
    fn append_raw(&mut self, stream: &str, kind: &str, data: &[u8]) -> Result<u64>;
    /// Remove the stream's events committed before this transaction (its own appends stay); how many. The stream's
    /// sequence is kept, so its next event takes the next number and no sequence is reused.
    fn clear_stream_raw(&mut self, stream: &str) -> Result<u64>;

    // What callers use.

    fn get(&mut self, table: &str, key: &str) -> Result<Option<Record>> {
        check_name("table", table)?;
        self.get_raw(table, key)
    }

    fn scan(&mut self, table: &str, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<Record>> {
        check_name("table", table)?;
        check_limit(limit)?;
        self.scan_raw(table, prefix, after, limit)
    }

    /// Set a record if `expect` holds.
    fn put(&mut self, table: &str, key: &str, value: &[u8], expect: Expect) -> Result<()> {
        check_writable("table", table)?;
        check_name("key", key)?;
        if expect != Expect::Any {
            let actual = self.get_raw(table, key)?.map(|r| r.revision);
            expect.check(table, key, actual)?;
        }
        self.put_raw(table, key, value)
    }

    /// Remove a record if `expect` holds; whether there was one.
    fn delete(&mut self, table: &str, key: &str, expect: Expect) -> Result<bool> {
        check_writable("table", table)?;
        check_name("key", key)?;
        if expect != Expect::Any {
            let actual = self.get_raw(table, key)?.map(|r| r.revision);
            expect.check(table, key, actual)?;
        }
        self.delete_raw(table, key)
    }

    /// Set the record to `new` (None: remove it) only if its value is `expected` (None: no record).
    fn compare_and_set(&mut self, table: &str, key: &str, expected: Option<&[u8]>, new: Option<&[u8]>) -> Result<()> {
        check_writable("table", table)?;
        check_name("key", key)?;
        let actual = self.get_raw(table, key)?.map(|r| r.value);
        if actual.as_deref() != expected {
            return Err(Error::CasMismatch { table: table.to_string(), key: key.to_string(), actual });
        }
        match new {
            Some(v) => self.put_raw(table, key, v),
            None => self.delete_raw(table, key).map(|_| ()),
        }
    }

    /// Append events to a stream if `expect` holds; their sequences. With no events, only checks.
    fn append(&mut self, stream: &str, events: &[NewEvent], expect: ExpectSeq) -> Result<Vec<u64>> {
        check_writable("stream", stream)?;
        for e in events {
            check_name("event kind", &e.kind)?;
        }
        if let ExpectSeq::Seq(n) = expect {
            let actual = self.last_seq_raw(stream)?;
            if actual != n {
                return Err(Error::StreamExpectation { stream: stream.to_string(), expected: n, actual });
            }
        }
        events.iter().map(|e| self.append_raw(stream, &e.kind, &e.data)).collect()
    }

    /// Remove a stream's events committed before this transaction (its own appends stay); how many were removed.
    ///
    /// Unlike [`Store::compact`], which drops a tenant's oldest events, this removes one stream's events whatever
    /// their revision, for a component that deletes what a stream recorded (a board deleted with its log). The
    /// stream's sequence is kept: its next event takes the next number, so a sequence is never reused, and a read of
    /// the stream from an earlier sequence gives what is left. The tenant's revisions are untouched.
    fn clear_stream(&mut self, stream: &str) -> Result<u64> {
        check_writable("stream", stream)?;
        self.clear_stream_raw(stream)
    }

    /// Acquire the lease `name` for `holder`, for `ttl` clamped to the store's bounds (None: the default). Its token
    /// is this transaction's revision. [`Error::LeaseHeld`] if it is held and unexpired, by anyone.
    fn acquire_lease(&mut self, name: &str, holder: &str, ttl: Option<Duration>) -> Result<Lease> {
        lease::acquire(self.as_dyn(), name, holder, ttl)
    }

    /// Extend a lease held under `token` to now + `ttl` (clamped). [`Error::StaleToken`] if `token` is not current.
    fn renew_lease(&mut self, name: &str, token: Revision, ttl: Option<Duration>) -> Result<Lease> {
        lease::renew(self.as_dyn(), name, token, ttl)
    }

    /// Release a lease held under `token`. [`Error::StaleToken`] if `token` is not current.
    fn release_lease(&mut self, name: &str, token: Revision) -> Result<()> {
        lease::release(self.as_dyn(), name, token)
    }

    /// Check that `token` is the current, unexpired token of lease `name` (by the store's clock), so the rest of this
    /// transaction is fenced by it. [`Error::StaleToken`] otherwise.
    fn fence(&mut self, name: &str, token: Revision) -> Result<Lease> {
        lease::fence(self.as_dyn(), name, token)
    }

    /// The lease `name` as stored in this transaction (it may be expired and not yet reaped: compare with
    /// [`Txn::now_ms`]).
    fn lease(&mut self, name: &str) -> Result<Option<Lease>> {
        lease::get(self.as_dyn(), name)
    }

    /// If the lease `name` is expired by the store's clock, remove it with its `kernel.lease.expired` event (as the
    /// reaper would) and return it; otherwise change nothing. For a component that reaps its own leases in the same
    /// transaction as its own records.
    fn expire_lease(&mut self, name: &str) -> Result<Option<Lease>> {
        lease::expire_if_due(self.as_dyn(), name)
    }

    /// This transaction as a trait object (implement as `self`).
    fn as_dyn(&mut self) -> &mut dyn Txn;
}

pub(crate) fn check_name(what: &str, s: &str) -> Result<()> {
    if s.is_empty() {
        return Err(Error::Invalid(format!("empty {what}")));
    }
    if s.len() > MAX_NAME {
        return Err(Error::Invalid(format!("{what} longer than {MAX_NAME} bytes")));
    }
    if s.contains('\0') {
        return Err(Error::Invalid(format!("{what} with a NUL")));
    }
    Ok(())
}

pub(crate) fn check_writable(what: &str, s: &str) -> Result<()> {
    check_name(what, s)?;
    if s.starts_with(RESERVED_PREFIX) {
        return Err(Error::Invalid(format!("{what} {s:?} is reserved (prefix {RESERVED_PREFIX:?})")));
    }
    Ok(())
}

pub(crate) fn check_limit(limit: usize) -> Result<()> {
    if limit == 0 {
        return Err(Error::Invalid("limit 0".to_string()));
    }
    Ok(())
}

/// The effective start of a read from `from` with the oldest kept revision `oldest`.
pub(crate) fn read_start(from: Revision, oldest: Revision) -> Result<Revision> {
    let from = from.max(1);
    if from < oldest {
        return Err(Error::Compacted { oldest, oldest_seq: None });
    }
    Ok(from)
}
