//! Small helpers the live modules share: queries, JSON text as `JSON.stringify` writes it, JavaScript's rounding, file reads.

use mascc_stig_store::rusqlite::{Params, Row};
use mascc_stig_store::{SqliteStore, StoreError, StoreResult};
use serde_json::Value;

use mascc_stig_core::workspace::{Content, Workspace};

/// The columns of a transaction's workspace in a query over the `txn_workspace` view aliased `t`; read them back with
/// [`workspace_at`].
pub const TXN_WS: &str = "t.workspace_id, t.repository, t.kind, t.machine, t.locator";

/// The workspace in the columns `i..i+5` of a row (as [`TXN_WS`] selects them).
pub fn workspace_at(r: &Row, i: usize) -> mascc_stig_store::rusqlite::Result<Workspace> {
    Ok(Workspace { id: r.get(i)?, repository: r.get(i + 1)?, kind: r.get(i + 2)?, machine: r.get(i + 3)?, locator: r.get(i + 4)? })
}

/// Every row of a query.
pub fn rows<T>(db: &SqliteStore, sql: &str, p: impl Params, f: impl FnMut(&Row) -> mascc_stig_store::rusqlite::Result<T>) -> StoreResult<Vec<T>> {
    let mut st = db.conn().prepare_cached(sql)?;
    let out = st.query_map(p, f)?.collect::<Result<Vec<_>, _>>()?;
    Ok(out)
}

/// `JSON.stringify(v)`.
pub fn stringify(v: &Value) -> String {
    mascc_stig_core::json::stringify(v)
}

/// `Math.round(x)`: halves round up.
pub fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// A store error from any message.
pub fn other(e: impl std::fmt::Display) -> StoreError {
    StoreError::Other(e.to_string())
}

/// A text file as src/peek.ts readText reads it: None if missing, unreadable, or binary (a NUL in its first 8000
/// bytes); its text (UTF-8, lossy), blob id and modification time (ms).
pub struct FileText {
    pub text: String,
    pub oid: String,
    pub mtime: f64,
}

pub fn read_text(abs: &std::path::Path) -> Option<FileText> {
    let buf = std::fs::read(abs).ok()?;
    if buf[..buf.len().min(8000)].contains(&0) {
        return None;
    }
    let mtime = std::fs::metadata(abs)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0);
    Some(FileText { oid: mascc_stig_core::home::blob_oid(&buf), text: String::from_utf8_lossy(&buf).into_owned(), mtime })
}

/// A text file of a source, as [`read_text`] reads it (the modification time is 0 when the source doesn't know it).
pub fn source_text(src: &dyn Content, rel: &str) -> Option<FileText> {
    let buf = src.read(rel).ok()??;
    if buf[..buf.len().min(8000)].contains(&0) {
        return None;
    }
    let mtime = src.modified_ms(rel).unwrap_or(0.0);
    Some(FileText { oid: mascc_stig_core::home::blob_oid(&buf), text: String::from_utf8_lossy(&buf).into_owned(), mtime })
}

/// Another transaction's files, through its workspace's kind (mascc-stig-git `kinds`). Every read of a peer's files in this
/// crate goes through this; reads of the agent's own workspace don't.
pub struct PeerFiles(Option<Box<dyn Content>>);

impl PeerFiles {
    pub fn of(workspace: &Workspace) -> PeerFiles {
        PeerFiles(mascc_stig_git::kinds::content(workspace))
    }

    /// Whether the peer's files can be read at all (false: its workspace is gone).
    pub fn present(&self) -> bool {
        self.0.is_some()
    }

    /// A text file of the peer's, as [`read_text`] reads it.
    pub fn text(&self, rel: &str) -> Option<FileText> {
        source_text(self.0.as_deref()?, rel)
    }

    /// A file of the peer's whose text is not here (a work with no directory: its host reported its blob id and
    /// changed lines, and its text is in its sandbox): its blob id (None: deleted) and the lines it changed against its
    /// base, in its version. None: the file can be read (or the peer's files can't be read at all).
    pub fn lines_only(&self, rel: &str) -> Option<(Option<String>, Vec<[usize; 2]>)> {
        let c = self.0.as_deref()?;
        if c.read(rel).is_ok() {
            return None;
        }
        let oid = c.blob_oid(rel).ok().flatten();
        let ranges = c
            .head()
            .map(|h| c.hunks_since(&h, rel))
            .unwrap_or_default()
            .iter()
            .map(|h| if h.new.1 >= h.new.0 { [h.new.0.max(1) as usize, h.new.1.max(1) as usize] } else { [h.new.1.max(1) as usize; 2] })
            .collect();
        Some((oid, ranges))
    }

    /// The peer's current state (its snapshot, what changed, its files), if it can be read.
    pub fn content(&self) -> Option<&dyn Content> {
        self.0.as_deref()
    }
}

/// `fs.readFileSync(p, 'utf8')`, or None.
pub fn read_utf8(abs: &std::path::Path) -> Option<String> {
    std::fs::read(abs).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// `path.join(root, rel)` for a workspace-relative path.
pub fn join(root: &str, rel: &str) -> std::path::PathBuf {
    std::path::Path::new(root).join(rel)
}
