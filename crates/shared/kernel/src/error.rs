use crate::store::{Expect, Revision};

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What a kernel operation can fail with. The variants a caller acts on (an expectation, a held or stale lease, a
/// compacted cursor, a busy store) are typed; a failed write keeps nothing of its transaction.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A key's last revision was not what the write expected.
    #[error("{table}/{key}: expected {expected}, found {}", show_rev(*actual))]
    KeyExpectation { table: String, key: String, expected: Expect, actual: Option<Revision> },

    /// A stream's last sequence was not what the append expected.
    #[error("stream {stream}: expected last sequence {expected}, found {actual}")]
    StreamExpectation { stream: String, expected: u64, actual: u64 },

    /// A compare-and-set found another value (`actual`; None: no record).
    #[error("{table}/{key}: compare-and-set failed: the record is not the expected value")]
    CasMismatch { table: String, key: String, actual: Option<Vec<u8>> },

    /// The lease is held, unexpired, by someone (possibly the caller: a repeat acquire needs an idempotency key, or a
    /// renew).
    #[error("lease {name} is held by {holder} (token {token}) until {expires_at_ms}")]
    LeaseHeld { name: String, holder: String, token: Revision, expires_at_ms: i64 },

    /// The presented fencing token is not the lease's current, unexpired one: it was released, it expired (reaped or
    /// not), or another holder acquired it since. `current` is the live holder's token, if any.
    #[error("lease {name}: fencing token {presented} is stale (current: {})", show_rev(*current))]
    StaleToken { name: String, presented: Revision, current: Option<Revision> },

    /// The cursor is below what the store still has. `oldest` is the oldest revision available (resume from there,
    /// after a snapshot); for a stream read, `oldest_seq` is the stream's oldest available sequence.
    #[error("cursor compacted: the oldest available revision is {oldest}")]
    Compacted { oldest: Revision, oldest_seq: Option<u64> },

    /// The store's write lock was not free within the busy timeout.
    #[error("the store is busy: another writer held its write lock for more than {waited_ms} ms; try again")]
    Busy { waited_ms: u64 },

    /// The store has a component at a version newer than this build knows.
    #[error("component {component} is at version {version} in this store, newer than this build's {known}: it was written by a newer build")]
    NewerComponent { component: String, version: u32, known: u32 },

    /// A bad argument (an empty name, a reserved table, a zero limit, ...).
    #[error("invalid argument: {0}")]
    Invalid(String),

    /// The store holds something this build cannot read.
    #[error("store corrupt: {0}")]
    Corrupt(String),

    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),

    /// An error of the Postgres backend (feature `postgres`). A lock not free within the lock timeout is
    /// [`Error::Busy`] instead.
    #[cfg(feature = "postgres")]
    #[error("{}", pg_message(.0))]
    Postgres(postgres::Error),

    /// An error of the caller's own, raised inside a write transaction to roll it back.
    #[error(transparent)]
    Caller(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    /// Wrap a caller's error (it rolls the transaction back and comes out of `write` as is).
    pub fn caller(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
        Error::Caller(e.into())
    }
}

fn show_rev(r: Option<Revision>) -> String {
    match r {
        Some(r) => format!("revision {r}"),
        None => "none".to_string(),
    }
}

/// A Postgres error with what the database said (its own `Display` is only "db error").
#[cfg(feature = "postgres")]
fn pg_message(e: &postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        return format!("postgres: {} ({})", db.message(), db.code().code());
    }
    let mut out = format!("postgres: {e}");
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        out.push_str(&format!(": {s}"));
        src = s.source();
    }
    if out.contains("server does not support TLS") {
        out.push_str(NO_TLS_HINT);
    }
    out
}

/// What to do about a server that offers no TLS when the `sslmode` needs it (spec/board.md §10.2): the stock
/// `postgres` image in a compose network, reached by its service name and so `verify-full` by default.
#[cfg(feature = "postgres")]
const NO_TLS_HINT: &str = " (the server offers no TLS, and the sslmode needs it: on a network only yours, such as a compose network, add sslmode=disable or sslmode=prefer to the URL; else turn TLS on in the server)";
