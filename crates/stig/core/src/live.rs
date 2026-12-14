//! What judging a peer's uncommitted change by its symbols reads from the store: the
//! `LiveStore` trait. mascc-stig-lang's `LiveSymbols` uses it; mascc-stig-store implements it for `SqliteStore`.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowMode {
    Read,
    Write,
}

/// One read or write access of a transaction to a file, with its call's tool and input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveAccess {
    pub mode: RowMode,
    pub line_start: Option<usize>,
    pub line_end: Option<usize>,
    pub version_before: Option<String>,
    pub version_after: Option<String>,
    pub tool_name: Option<String>,
    pub input_json: Option<String>,
}

/// A transaction's write to a repo file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveWrite {
    pub path: String,
    pub line_start: Option<usize>,
    pub line_end: Option<usize>,
    pub tool_name: Option<String>,
    pub input_json: Option<String>,
}

/// A store query of [`LiveStore`] that failed (the store's message). The TypeScript build's queries throw, and the
/// hook logs the error and gives no answer: so does the Rust build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveError(pub String);

impl std::fmt::Display for LiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LiveError {}

pub type LiveResult<T> = Result<T, LiveError>;

/// The store queries of `LiveSymbols`.
pub trait LiveStore {
    /// A transaction's read and write accesses to a resource, in order (access id).
    fn accesses(&self, txn_id: i64, resource_id: i64) -> LiveResult<Vec<LiveAccess>>;
    /// The 32 most recent workspaces of transactions, each with its newest transaction: (txn id, workspace).
    fn recent_workspaces(&self) -> LiveResult<Vec<(i64, crate::Workspace)>>;
    /// Open transactions that wrote the resource: (txn id, its workspace).
    fn open_writers(&self, resource_id: i64) -> LiveResult<Vec<(i64, crate::Workspace)>>;
    /// A transaction's writes to repo files, in order.
    fn file_writes(&self, txn_id: i64) -> LiveResult<Vec<LiveWrite>>;
    /// The id of the repo file resource at `rel`.
    fn file_resource(&self, rel: &str) -> LiveResult<Option<i64>>;
}
