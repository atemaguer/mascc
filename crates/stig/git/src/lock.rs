//! The file locks mascc processes share (`with_file_lock`): an exclusive SQLite transaction on a lock file, so
//! mascc processes exclude each other.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, ErrorCode};

/// How long a mascc process waits for another's lock (src/store.ts `STORE_BUSY_MS`).
pub const STORE_BUSY: Duration = Duration::from_millis(30_000);

/// The lock could not be taken.
#[derive(Debug)]
pub enum LockError {
    /// Another process held it for longer than the wait.
    Busy(String),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockError::Busy(m) => f.write_str(m),
            LockError::Sqlite(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LockError {}

fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(ErrorCode::DatabaseBusy) | Some(ErrorCode::DatabaseLocked))
}

/// Run `f` holding the lock `file` (created if missing), waiting up to `wait` for another holder.
pub fn with_file_lock<T>(file: &Path, wait: Duration, f: impl FnOnce() -> T) -> Result<T, LockError> {
    let conn = Connection::open(file).map_err(LockError::Sqlite)?;
    conn.busy_timeout(wait).map_err(LockError::Sqlite)?;
    if let Err(e) = conn.execute_batch("BEGIN EXCLUSIVE") {
        if !is_busy(&e) {
            return Err(LockError::Sqlite(e));
        }
        return Err(LockError::Busy(format!(
            "another mascc process held {} for more than {} s; try again",
            file.display(),
            (wait.as_millis() as f64 / 1000.0).round() as u64
        )));
    }
    // Rolled back however `f` ends (a panic too), and the connection closed with it.
    struct Release<'a>(&'a Connection);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            let _ = self.0.execute_batch("ROLLBACK");
        }
    }
    let _release = Release(&conn);
    Ok(f())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_second_holder_waits_then_gives_up() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.lock");
        let (held_tx, held_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let f2 = file.clone();
        let t = std::thread::spawn(move || {
            with_file_lock(&f2, STORE_BUSY, || {
                held_tx.send(()).unwrap();
                done_rx.recv().unwrap();
            })
            .unwrap();
        });
        held_rx.recv().unwrap();
        let e = with_file_lock(&file, Duration::from_millis(100), || ()).unwrap_err();
        assert!(e.to_string().starts_with("another mascc process held "), "{e}");
        assert!(e.to_string().ends_with(" for more than 0 s; try again"), "{e}");
        done_tx.send(()).unwrap();
        t.join().unwrap();
        assert_eq!(with_file_lock(&file, Duration::from_millis(100), || 7).unwrap(), 7);
    }
}
