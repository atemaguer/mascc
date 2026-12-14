//! mascc's storage kernel: the storage contract that coordination components (the board first) are written against,
//! and that every backend must meet. It depends on no other mascc crate and knows no domain: it stores **records**
//! (a value under a table and a key), **streams** (ordered events under a name) and **leases**, per **tenant**.
//!
//! # The model
//!
//! - **Tenants.** Every row belongs to a [`Tenant`]. Local use has one ([`Tenant::local`]); a hosted service has many.
//!   Nothing crosses tenants: revisions, records, streams, leases and idempotency keys are all per tenant.
//! - **Revisions.** A write transaction ([`Store::transact`], [`Store::write`]) takes exactly one new revision of its
//!   tenant, and everything it writes carries it. Per tenant, revisions start at 1, are gapless (a rolled-back
//!   transaction takes none) and are in commit order: when revision `r` is visible, so is every revision below it.
//! - **Records** are keyed values. A write can expect the key's last revision ([`Expect`]) or its current value
//!   ([`Txn::compare_and_set`]); a failed expectation is a typed error and nothing of the transaction is kept.
//! - **Streams** are append-only. Each event gets the next sequence of its stream (from 1) and the transaction's
//!   revision; an append can expect the stream's last sequence ([`ExpectSeq`]). The events of all streams of a tenant
//!   form its log, read by revision with [`Store::read`] (inclusive start, a limit, never splitting a revision), which
//!   says which revision the read reflects ([`Page::as_of`]) and where to resume ([`Page::next`]).
//! - **Idempotency.** A write with a key ([`WriteOptions::idempotency_key`]) that was already committed is not run
//!   again: the repeat returns the first result and revision ([`Committed::replayed`]).
//! - **Leases** ([`lease`]) are named, held by a holder, with a fencing token: the revision at which the lease was
//!   acquired, so a later holder always has a larger token. The duration is the server's choice, within
//!   [`LeaseBounds`]; time is the store's [`Clock`] alone (callers never pass a time). A write that presents a token
//!   ([`Txn::fence`]) fails with [`Error::StaleToken`] unless the lease is still held under that token and unexpired.
//!   An expired lease is removed by a reaper ([`lease::reap_expired`]) that writes ordinary events, so watchers see it.
//! - **Notify.** After each commit a backend bumps a content-free [`Hint`] for the tenant. [`wait_from`] builds a
//!   blocking "wait for events from this cursor" on it: it takes the hint's generation *before* reading, so a commit
//!   between the check and the wait wakes it at once, and it re-reads at a poll interval for commits the hint cannot
//!   see (another process on the same SQLite file).
//! - **Compaction.** [`Store::compact`] drops the events below a revision; a read from below it fails with
//!   [`Error::Compacted`], which carries the oldest revision still available.
//! - **Components.** Each component (the kernel itself, the board, ...) has its own versioned migrations
//!   ([`migrate::Component`]); the store records a version per component, not one for the whole file.
//!
//! # Backends
//!
//! - [`sqlite::SqliteStore`]: one file, WAL, a busy timeout, one writer at a time (`BEGIN IMMEDIATE`). Revision
//!   allocation is an `UPDATE ... RETURNING` on the tenant's row inside the write transaction, so it is serialised by
//!   the write lock and gapless.
//! - [`memory::MemoryStore`]: in process, one lock per tenant (writers of different tenants run in parallel). It exists
//!   to keep the trait honest: nothing in it may assume SQL.
//! - `postgres::PostgresStore` (feature `postgres`): one database shared by many processes and tenants. Revision
//!   allocation is the same `INSERT ... ON CONFLICT ... DO UPDATE SET head = head + 1 RETURNING head` on the tenant's
//!   row, whose lock is held to commit: the writers of one tenant are serialised and commit in revision order, a
//!   rollback gives its number back, writers of other tenants run in parallel. (A sequence would not do: `nextval`
//!   hands out numbers at insert, not at commit, so a cursor reader could pass a revision that commits later.) Reads
//!   run in one REPEATABLE READ snapshot. Each commit sends `NOTIFY` with the tenant as its only payload; a listener
//!   thread turns it into the [`Hint`], and [`wait_from`] still polls for a notification lost with a connection.
//!   Time is the store's clock, or the database's (`postgres::PgClock::Database`) when several processes write.
//!   Its tests run against `MASCC_TEST_POSTGRES_URL`, a schema per test, and skip when it is not set.
//!
//! All three pass the backend-neutral suite in [`suite`] (one function per property; each backend's tests call them
//! all through [`store_suite!`]).
//!
//! # What a backend must do
//!
//! - **Serialise revision allocation per tenant**, inside the write transaction, so revisions are gapless and visible
//!   in commit order.
//! - **Make readers see only whole revisions in order**: the head a read reports and the events it returns come from
//!   one snapshot.
//! - **Use notify as a hint only**: the notification carries nothing a reader relies on; [`wait_from`] always re-reads
//!   the log, and still polls.
//! - **Take the time from one clock** for all clients ([`Clock`], or the database's).
//! - **Keep the reserved names.** Tables and streams under `kernel.` are the kernel's (leases, idempotency keys).
//! - **Meet [`suite`]**: every function there, against a fresh store per test, and
//!   [`suite::parallel_writers_and_cursor_readers`].

pub mod clock;
pub mod envelope;
mod error;
pub mod hint;
pub mod lease;
pub mod memory;
pub mod migrate;
#[cfg(feature = "postgres")]
mod pg_tls;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod sqlite;
mod store;
pub mod suite;

pub use clock::{Clock, ManualClock, SystemClock};
pub use envelope::{Envelope, EventType};
pub use error::{Error, Result};
pub use hint::{wait_from, Hint, WaitOptions};
pub use lease::{Lease, LeaseBounds};
pub use store::{
    Amendment, Committed, Event, Expect, ExpectSeq, NewEvent, Page, Record, RecordPage, Revision, Store, StoreConfig, StoreExt,
    StreamPage, Tenant, Transacted, Txn, TxnEnd, WriteOptions, MAX_NAME, RESERVED_PREFIX,
};
