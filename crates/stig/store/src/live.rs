//! mascc-stig-core's `LiveStore` (what mascc-stig-lang's `LiveSymbols` reads) for `SqliteStore`.
//! A failed query is a `LiveError` with the store's message.

use mascc_stig_core::live::{LiveAccess, LiveError, LiveResult, LiveStore, LiveWrite, RowMode};
use rusqlite::{OptionalExtension, Params, Row};

use crate::SqliteStore;

/// A stored line number as a line (None: NULL, or not a line number).
fn line(r: &Row, col: &str) -> rusqlite::Result<Option<usize>> {
    Ok(r.get::<_, Option<i64>>(col)?.and_then(|n| usize::try_from(n).ok()))
}

impl SqliteStore {
    fn rows<T>(&self, sql: &str, p: impl Params, f: impl FnMut(&Row) -> rusqlite::Result<T>) -> LiveResult<Vec<T>> {
        let run = || -> rusqlite::Result<Vec<T>> { self.conn().prepare_cached(sql)?.query_map(p, f)?.collect() };
        run().map_err(live_error)
    }
}

fn live_error(e: rusqlite::Error) -> LiveError {
    LiveError(crate::StoreError::from(e).to_string())
}

/// The workspace in columns `i..i+5` (id, repository, kind, machine, locator).
fn workspace_at(r: &Row, i: usize) -> rusqlite::Result<mascc_stig_core::Workspace> {
    Ok(mascc_stig_core::Workspace { id: r.get(i)?, repository: r.get(i + 1)?, kind: r.get(i + 2)?, machine: r.get(i + 3)?, locator: r.get(i + 4)? })
}

impl From<LiveError> for crate::StoreError {
    fn from(e: LiveError) -> Self {
        crate::StoreError::Other(e.0)
    }
}

impl LiveStore for SqliteStore {
    fn accesses(&self, txn_id: i64, resource_id: i64) -> LiveResult<Vec<LiveAccess>> {
        self.rows(
            "SELECT a.mode, a.line_start, a.line_end, a.version_before, a.version_after, c.tool_name, c.input_json
             FROM access a JOIN call c ON c.id = a.call_id
             WHERE c.txn_id = ? AND a.resource_id = ? AND a.mode IN ('read', 'write') ORDER BY a.id",
            [txn_id, resource_id],
            |r| {
                Ok(LiveAccess {
                    mode: if r.get::<_, String>("mode")? == "write" { RowMode::Write } else { RowMode::Read },
                    line_start: line(r, "line_start")?,
                    line_end: line(r, "line_end")?,
                    version_before: r.get("version_before")?,
                    version_after: r.get("version_after")?,
                    tool_name: r.get("tool_name")?,
                    input_json: r.get("input_json")?,
                })
            },
        )
    }

    fn recent_workspaces(&self) -> LiveResult<Vec<(i64, mascc_stig_core::Workspace)>> {
        self.rows(
            "SELECT MAX(t.id) AS txnId, w.id, w.repository, w.kind, w.machine, w.locator FROM txn t JOIN workspace w ON w.id = t.workspace_id
              GROUP BY w.id ORDER BY MAX(t.id) DESC LIMIT 32",
            [],
            |r| Ok((r.get(0)?, workspace_at(r, 1)?)),
        )
    }

    fn open_writers(&self, resource_id: i64) -> LiveResult<Vec<(i64, mascc_stig_core::Workspace)>> {
        self.rows(
            "SELECT DISTINCT c.txn_id AS txnId, w.id, w.repository, w.kind, w.machine, w.locator FROM access a JOIN call c ON c.id = a.call_id
               JOIN txn t ON t.id = c.txn_id JOIN workspace w ON w.id = t.workspace_id
             WHERE a.resource_id = ? AND a.mode = 'write' AND t.status = 'open'",
            [resource_id],
            |r| Ok((r.get(0)?, workspace_at(r, 1)?)),
        )
    }

    fn file_writes(&self, txn_id: i64) -> LiveResult<Vec<LiveWrite>> {
        self.rows(
            "SELECT r.path, a.line_start, a.line_end, c.tool_name, c.input_json
             FROM access a JOIN resource r ON r.id = a.resource_id JOIN call c ON c.id = a.call_id
             WHERE c.txn_id = ? AND a.mode = 'write' AND r.kind = 'file' AND r.scope = 'repo' ORDER BY a.id",
            [txn_id],
            |r| {
                Ok(LiveWrite {
                    path: r.get("path")?,
                    line_start: line(r, "line_start")?,
                    line_end: line(r, "line_end")?,
                    tool_name: r.get("tool_name")?,
                    input_json: r.get("input_json")?,
                })
            },
        )
    }

    fn file_resource(&self, rel: &str) -> LiveResult<Option<i64>> {
        self.conn()
            .prepare_cached("SELECT id FROM resource WHERE kind = 'file' AND scope = 'repo' AND path = ?")
            .and_then(|mut st| st.query_row([rel], |r| r.get(0)).optional())
            .map_err(live_error)
    }
}
