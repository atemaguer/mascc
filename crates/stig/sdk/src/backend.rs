//! Where the work is done: the [`Backend`] trait. [`Local`](crate::local::Local) works on the store in this process;
//! a client of `mascc serve` (crates/stig/sdk/src/client.rs) sends the same calls over the daemon's socket.
//! [`Mascc`](crate::Mascc) and [`Transaction`](crate::Transaction) add what both share on top: `closed`, the
//! listeners and the polling thread, `format`.

use crate::error::Result;
use crate::types::*;

/// One transaction as a backend knows it: what `begin` resolved. A handle is its fields: `key` is made of them
/// ([`TxnHandle::key_of`]), so the same transaction has the same key in every process and on every connection, and a
/// handle stays valid after a reconnect or a server restart. The store finds the transaction by its workspace's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxnHandle {
    pub key: u64,
    /// The id of the transaction's workspace.
    pub workspace_id: String,
    pub session: String,
    pub agent: Option<String>,
    pub task: Option<String>,
}

impl TxnHandle {
    /// The handle of these fields, with its key.
    pub fn new(workspace_id: String, session: String, agent: Option<String>, task: Option<String>) -> TxnHandle {
        let key = TxnHandle::key_of(&workspace_id, &session, agent.as_deref(), task.as_deref());
        TxnHandle { key, workspace_id, session, agent, task }
    }

    /// The key of a handle: the first 8 bytes of the SHA-1 of its fields.
    pub fn key_of(workspace_id: &str, session: &str, agent: Option<&str>, task: Option<&str>) -> u64 {
        let text = serde_json::json!([workspace_id, session, agent, task]).to_string();
        let hex = mascc_stig_core::home::sha1_hex(text.as_bytes());
        u64::from_str_radix(&hex[..16], 16).unwrap_or(0)
    }
}

/// What an observation did besides recording.
#[derive(Debug, Default)]
pub struct ObserveOutcome {
    /// The automatic sync it ran (automation.sync auto), if any.
    pub sync: Option<SyncResult>,
    /// The automatic sync failed after the observation was recorded: a background error (to the `on_error` listeners,
    /// else returned by `observe`).
    pub sync_error: Option<crate::Error>,
}

/// The operations of spec/sdk.md, on one repository. Implementations are shared between threads: the polling thread
/// calls `invalidations` while the harness calls the rest. None of these is called after `close`.
pub trait Backend: Send + Sync {
    /// Resolve the transaction of one workspace (spec/sdk.md `begin`). Writes nothing to the store.
    fn begin(&self, o: &BeginOptions) -> Result<TxnHandle>;
    fn observe(&self, t: &TxnHandle, o: &Observation) -> Result<ObserveOutcome>;
    fn invalidations(&self, t: &TxnHandle, o: &InvalidationsOptions) -> Result<Warnings>;
    fn read(&self, t: &TxnHandle, target: &str, o: &ReadOptions) -> Result<UncommittedRead>;
    fn sync(&self, t: &TxnHandle) -> Result<SyncResult>;
    fn validate(&self, t: &TxnHandle, o: &ValidateOptions) -> Result<Vec<Finding>>;
    fn commit(&self, t: &TxnHandle, o: &LandOptions) -> Result<LandResult>;
    fn prepare(&self, t: &TxnHandle, o: &PrepareOptions) -> Result<PrepareResult>;
    fn abort(&self, t: &TxnHandle, o: &AbortOptions) -> Result<AbortResult>;
    /// The lease of the workspace's open transaction; None when none is open.
    fn lease(&self, t: &TxnHandle) -> Result<Option<Lease>>;
    /// The store's revision (store.md §5.1).
    fn revision(&self) -> Result<i64>;
    /// Tell mascc about a workspace a harness made itself (spec/sdk.md `workspaces.register`). Errors: `unsupported`
    /// (a kind this version can't register: every kind but `git-worktree`), `not-a-workspace`.
    fn register_workspace(&self, kind: &str, locator: &str, owner: Option<&str>) -> Result<Workspace>;
    /// The workspaces the store knows (spec/sdk.md `workspaces.list`), of one kind when given.
    fn list_workspaces(&self, kind: Option<&str>) -> Result<Vec<Workspace>>;
    /// The repository's event stream (spec/grpc.md "Events"). Errors: `unsupported` (a backend without one).
    fn events(&self, _o: &crate::events::EventsOptions) -> Result<crate::events::EventStream> {
        Err(crate::Error::new(crate::ErrorCode::Unsupported, "this backend has no event stream"))
    }
    /// Read the repository's policy files now and record a change (spec/sdk.md `reloadPolicy`). Errors: `policy` (a
    /// file doesn't load), `unsupported` (a backend without it).
    fn reload_policy(&self) -> Result<crate::types::PolicyReload> {
        Err(crate::Error::new(crate::ErrorCode::Unsupported, "this backend can't reload the policy"))
    }
    /// Where works stand against their target (spec/sdk.md `state`): one JSON object per work, as `mascc state --json`
    /// prints it. Errors: `invalid` (as an internal error: a bad level, no such work), `unsupported`.
    fn state(&self, _o: &crate::types::StateOptions) -> Result<Vec<serde_json::Value>> {
        Err(crate::Error::new(crate::ErrorCode::Unsupported, "this backend has no work state"))
    }
    /// Release the store (or the connection). Called once.
    fn close(&self) -> Result<()>;
}
