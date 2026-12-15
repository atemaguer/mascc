//! The SQLite store: one file per repository, shared by every workspace's hooks and commands. The migrations are
//! sql/vNN.sql; the pragmas are WAL, synchronous NORMAL and foreign keys on; writes wait out a busy database, and
//! every read-then-write transaction is `BEGIN IMMEDIATE`.
//!
//! What is generic comes from mascc-kernel's SQLite pieces: opening with the pragmas ([`kernel::open_connection`]),
//! the write transaction ([`kernel::immediate_with`]), the migration runner (the awareness schema is the kernel
//! component [`COMPONENT`], whose version is kept in `PRAGMA user_version`, as spec/store.md §3 publishes it:
//! [`kernel::VersionSlot::UserVersion`]) and the file lock. What is the store's own stays here: the awareness
//! `revision` row a write transaction takes (spec/store.md §5.1), the busy wait cut to the hook's deadline, and the
//! store's errors.

use crate::{StoreError, StoreResult};
use mascc_kernel::migrate::Component;
use mascc_kernel::sqlite as kernel;
use rusqlite::{Connection, OptionalExtension};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The schema version this build writes.
pub const SCHEMA_VERSION: i64 = 20;

/// Migrations to reach version N from N-1 (index N-1), as src/store.ts MIGRATIONS generates them.
pub const MIGRATIONS: [&str; 20] = [
    include_str!("../sql/v01.sql"),
    include_str!("../sql/v02.sql"),
    include_str!("../sql/v03.sql"),
    include_str!("../sql/v04.sql"),
    include_str!("../sql/v05.sql"),
    include_str!("../sql/v06.sql"),
    include_str!("../sql/v07.sql"),
    include_str!("../sql/v08.sql"),
    include_str!("../sql/v09.sql"),
    include_str!("../sql/v10.sql"),
    include_str!("../sql/v11.sql"),
    include_str!("../sql/v12.sql"),
    include_str!("../sql/v13.sql"),
    include_str!("../sql/v14.sql"),
    include_str!("../sql/v15.sql"),
    include_str!("../sql/v16.sql"),
    include_str!("../sql/v17.sql"),
    include_str!("../sql/v18.sql"),
    include_str!("../sql/v19.sql"),
    include_str!("../sql/v20.sql"),
];

/// The awareness schema's name as a kernel component.
pub const COMPONENT: &str = "awareness";

/// The awareness schema as a kernel component: version N is `MIGRATIONS[N-1]`.
pub fn awareness_component() -> Component<Connection> {
    MIGRATIONS.iter().enumerate().fold(Component::new(COMPONENT), |c, (i, sql)| c.sql(format!("v{:02}", i + 1), sql))
}

/// How long a command waits for the store's write lock (30 s): writers wait their turn.
pub const STORE_BUSY_MS: i64 = 30_000;

/// How long to wait for the write lock: `busy_ms` per transaction, cut to what is left before `deadline` (the hook's).
#[derive(Debug, Clone, Copy, Default)]
pub struct StoreOptions {
    /// Longest wait for the write lock, per transaction (default STORE_BUSY_MS).
    pub busy_ms: Option<i64>,
    /// Wall-clock ms after which this process doesn't wait for the lock at all.
    pub deadline: Option<i64>,
}

pub struct SqliteStore {
    conn: Connection,
    path: PathBuf,
    busy_ms: i64,
    deadline: Option<i64>,
    wait_ms: std::cell::Cell<i64>,
    /// When the busy timeout was last armed: the wait that follows starts then.
    armed_at: std::cell::Cell<std::time::Instant>,
}

/// Is this SQLite's SQLITE_BUSY (extended codes included)?
pub fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::DatabaseBusy)
}

impl SqliteStore {
    /// Open (and create, and migrate) the store at `path`. A store of a newer schema is refused.
    pub fn open(path: &Path, opts: StoreOptions) -> StoreResult<SqliteStore> {
        let busy_ms = opts.busy_ms.unwrap_or(STORE_BUSY_MS);
        // The busy timeout first (the kernel sets it before switching to WAL): switching to WAL and migrating need
        // locks a concurrent process may hold.
        let ms = wait_for(busy_ms, opts.deadline);
        let armed_at = std::time::Instant::now();
        let out_of_time = ms == 0 && opts.deadline.is_some();
        let conn = kernel::open_connection(path, Duration::from_millis(ms as u64))
            .map_err(|e| StoreError::from_kernel(e, path, armed_at, out_of_time))?;
        let s = SqliteStore {
            conn,
            path: path.to_path_buf(),
            busy_ms,
            deadline: opts.deadline,
            wait_ms: std::cell::Cell::new(ms),
            armed_at: std::cell::Cell::new(armed_at),
        };
        s.init().map_err(|e| s.busy_error(e))?;
        Ok(s)
    }

    /// Open an existing store without creating it (`--db <path>`): None if the file doesn't exist.
    pub fn open_existing(path: &Path, opts: StoreOptions) -> StoreResult<Option<SqliteStore>> {
        if !path.exists() {
            return Ok(None);
        }
        SqliteStore::open(path, opts).map(Some)
    }

    fn init(&self) -> StoreResult<()> {
        self.conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        self.migrate()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The connection, for read queries (metrics, history, the read-side commands).
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Set the busy timeout for the next lock wait: busy_ms, cut to what is left before the deadline.
    fn arm_wait(&self) -> StoreResult<()> {
        let ms = wait_for(self.busy_ms, self.deadline);
        self.armed_at.set(std::time::Instant::now());
        if ms == self.wait_ms.get() {
            return Ok(());
        }
        self.conn.busy_timeout(Duration::from_millis(ms as u64))?;
        self.wait_ms.set(ms);
        Ok(())
    }

    /// `e`, or the StoreError::Busy it means.
    pub fn busy_error(&self, e: StoreError) -> StoreError {
        match e {
            StoreError::Sqlite(ref s) if is_busy(s) => self.busy(),
            e => e,
        }
    }

    fn busy(&self) -> StoreError {
        StoreError::Busy {
            path: self.path.clone(),
            waited_ms: self.armed_at.get().elapsed().as_millis() as i64,
            out_of_time: self.wait_ms.get() == 0 && self.deadline.is_some(),
        }
    }

    /// A kernel error as the store reports it.
    fn kernel_error(&self, e: mascc_kernel::Error) -> StoreError {
        StoreError::from_kernel(e, &self.path, self.armed_at.get(), self.wait_ms.get() == 0 && self.deadline.is_some())
    }

    pub fn user_version(&self) -> StoreResult<i64> {
        Ok(self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
    }

    fn check_version(&self) -> StoreResult<i64> {
        let v = self.user_version()?;
        if v > SCHEMA_VERSION {
            return Err(StoreError::Newer { path: self.path.clone(), version: v });
        }
        Ok(v)
    }

    /// The SQL functions migrations 14 and 17 use (spec/store.md §7): `mascc_workspace_id(kind, machine, locator)`, the id
    /// of a workspace (mascc-stig-core `workspace::derive_id`), `mascc_repository()`, the repository's key: the name of the
    /// state directory the store is in, and `mascc_machine()`, `$MASCC_MACHINE` (the store's host, spec/distributed.md).
    fn define_migration_functions(&self) -> StoreResult<()> {
        use rusqlite::functions::FunctionFlags;
        let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
        self.conn.create_scalar_function("mascc_workspace_id", 3, flags, |ctx| {
            Ok(mascc_stig_core::workspace::derive_id(&ctx.get::<String>(0)?, &ctx.get::<String>(1)?, &ctx.get::<String>(2)?))
        })?;
        let repository = crate::repository_of(&self.path);
        self.conn.create_scalar_function("mascc_repository", 0, flags, move |_| Ok(repository.clone()))?;
        // Migration 17: the store's host (spec/distributed.md), this process's machine.
        self.conn.create_scalar_function("mascc_machine", 0, flags, |_| Ok(mascc_stig_core::this_machine().to_string()))?;
        Ok(())
    }

    fn migrate(&self) -> StoreResult<()> {
        if self.check_version()? == SCHEMA_VERSION {
            return Ok(());
        }
        self.arm_wait()?;
        self.define_migration_functions()?;
        // One write transaction that reads user_version again under the lock (a concurrent process may have migrated
        // already), runs each migration and sets user_version after it.
        kernel::migrate_component_in(&self.conn, &awareness_component(), kernel::VersionSlot::UserVersion, mascc_stig_core::clock::wall_ms())
            .map_err(|e| self.kernel_error(e))?;
        Ok(())
    }

    /// Run `f` inside a write transaction: BEGIN IMMEDIATE takes the write lock at once (waiting for it), and the
    /// transaction takes the next store revision, which every event it records shares. `f` holds the lock every other
    /// mascc process waits for: store work only. If the lock isn't free in time: StoreError::Busy.
    pub fn with_tx<T>(&self, f: impl FnOnce(&SqliteStore) -> StoreResult<T>) -> StoreResult<T> {
        if BUSY_INJECTED.with(Cell::get) {
            return Err(StoreError::Busy { path: self.path.clone(), waited_ms: 0, out_of_time: true });
        }
        self.arm_wait()?;
        kernel::immediate_with(
            &self.conn,
            |c| {
                c.execute_batch("UPDATE revision SET rev = rev + 1, pinned = 1")?;
                let out = f(self)?;
                c.execute_batch("UPDATE revision SET pinned = 0")?;
                Ok(out)
            },
            |e| self.kernel_error(e),
        )
    }

    /// Insert or update a session; only the given columns overwrite existing values (src/store.ts upsertSession).
    pub fn upsert_session(&self, id: &str, cols: &[(&str, rusqlite::types::Value)]) -> StoreResult<()> {
        let mut names = vec!["id"];
        names.extend(cols.iter().map(|(c, _)| *c));
        let placeholders = names.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let updates: Vec<String> = cols.iter().map(|(c, _)| format!("{c} = excluded.{c}")).collect();
        let sql = format!(
            "INSERT INTO session ({}) VALUES ({placeholders}) ON CONFLICT(id) DO {}",
            names.join(", "),
            if updates.is_empty() { "NOTHING".to_string() } else { format!("UPDATE SET {}", updates.join(", ")) }
        );
        let mut values = vec![rusqlite::types::Value::Text(id.to_string())];
        values.extend(cols.iter().map(|(_, v)| v.clone()));
        self.conn.execute(&sql, rusqlite::params_from_iter(values))?;
        Ok(())
    }

    /// Close the store (also done on drop).
    pub fn close(self) {
        let _ = self.conn.close();
    }

    /// One value of the first row, or None.
    pub fn one<T: rusqlite::types::FromSql>(&self, sql: &str, params: impl rusqlite::Params) -> StoreResult<Option<T>> {
        Ok(self.conn.query_row(sql, params, |r| r.get(0)).optional()?)
    }
}

thread_local! {
    /// Test only ([`inject_busy`]): every write transaction of this thread fails as on a busy store.
    static BUSY_INJECTED: Cell<bool> = const { Cell::new(false) };
}

/// **Test only** (`MASCC_TEST_BUSY_AFTER`, spec/hooks.md §7): from now on, every write transaction this thread opens
/// fails at once as on a store whose write lock stayed busy past the hook's deadline (nothing of it is recorded);
/// `false` ends it. Per thread: a hook process handles one event, and `mascc serve` clears it before each.
pub fn inject_busy(on: bool) {
    BUSY_INJECTED.with(|b| b.set(on));
}

/// The busy timeout for the next lock wait: `busy_ms`, cut to what is left before `deadline` (wall-clock ms).
fn wait_for(busy_ms: i64, deadline: Option<i64>) -> i64 {
    let left = deadline.map(|d| d - mascc_stig_core::clock::wall_ms()).unwrap_or(i64::MAX);
    busy_ms.min(left).max(0)
}

impl StoreError {
    /// A kernel error of the store at `path`: a busy lock (the kernel's or SQLite's SQLITE_BUSY) is
    /// [`StoreError::Busy`] (the wait armed at `armed_at`), a newer awareness schema [`StoreError::Newer`], SQLite's
    /// other errors stay [`StoreError::Sqlite`].
    fn from_kernel(e: mascc_kernel::Error, path: &Path, armed_at: std::time::Instant, out_of_time: bool) -> StoreError {
        use mascc_kernel::Error as K;
        match e {
            K::Busy { .. } => StoreError::Busy { path: path.to_path_buf(), waited_ms: armed_at.elapsed().as_millis() as i64, out_of_time },
            K::Sqlite(e) if is_busy(&e) => StoreError::Busy { path: path.to_path_buf(), waited_ms: armed_at.elapsed().as_millis() as i64, out_of_time },
            K::NewerComponent { version, .. } => StoreError::Newer { path: path.to_path_buf(), version: version.into() },
            K::Sqlite(e) => StoreError::Sqlite(e),
            e => StoreError::Other(e.to_string()),
        }
    }
}

/// Run `f` holding an exclusive lock on `file` (an SQLite file used only as a mutex), waiting up to `wait_ms`.
pub fn with_file_lock<T>(file: &Path, wait_ms: i64, f: impl FnOnce() -> T) -> StoreResult<T> {
    kernel::with_file_lock(file, Duration::from_millis(wait_ms.max(0) as u64), f).map_err(|e| match e {
        mascc_kernel::Error::Busy { .. } => StoreError::Other(format!(
            "another mascc process held {} for more than {} s; try again",
            file.display(),
            (wait_ms as f64 / 1000.0).round() as i64
        )),
        mascc_kernel::Error::Sqlite(e) => StoreError::Sqlite(e),
        e => StoreError::Other(e.to_string()),
    })
}
