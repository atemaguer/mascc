//! Reading the row shapes (mascc-stig-core's types: SessionRow, CallRow, AccessRow, ResourceRow, TxnRow,
//! TxnEventRow, NotificationRow, WorkspaceRow) from SQLite rows, by column name (`SELECT *` or the columns listed).

use rusqlite::Row;
use serde_json::{json, Value};

pub use mascc_stig_core::types::{
    AccessMode, AccessRecord, ResourceKey, AccessRow, CallEnd, CallPre, CallRow, FoundCall, NewNotification, NotificationRow, RawPayload, ResourceRow, SessionRow, TxnEventRow, TxnRow,
    WorkspaceRow,
};
use mascc_stig_core::Workspace;

/// A row shape read from a result row by column name.
pub trait FromRow: Sized {
    fn from_row(r: &Row) -> rusqlite::Result<Self>;
}

impl FromRow for SessionRow {
    fn from_row(r: &Row) -> rusqlite::Result<SessionRow> {
        Ok(SessionRow {
            id: r.get("id")?,
            parent_id: r.get("parent_id")?,
            agent_kind: r.get::<_, Option<String>>("agent_kind")?.unwrap_or_else(|| "claude-code".into()),
            agent_type: r.get("agent_type")?,
            label: r.get("label")?,
            workspace_id: r.get("workspace_id")?,
            branch: r.get("branch")?,
            base_commit: r.get("base_commit")?,
            started_at: r.get("started_at")?,
            ended_at: r.get("ended_at")?,
            last_seen_at: r.get("last_seen_at")?,
            end_reason: r.get("end_reason")?,
            model: r.get("model")?,
            harness: r.get("harness")?,
        })
    }
}

impl FromRow for CallRow {
    fn from_row(r: &Row) -> rusqlite::Result<CallRow> {
        Ok(CallRow {
            id: r.get("id")?,
            call_key: r.get("call_key")?,
            tool_use_id: r.get("tool_use_id")?,
            session_id: r.get("session_id")?,
            txn_id: r.get("txn_id")?,
            tool_name: r.get("tool_name")?,
            status: r.get("status")?,
            workspace_id: r.get("workspace_id")?,
            branch: r.get("branch")?,
            head_commit: r.get("head_commit")?,
            cwd: r.get("cwd")?,
            ts_pre: r.get("ts_pre")?,
            ts_post: r.get("ts_post")?,
            duration_ms: r.get("duration_ms")?,
            input_json: r.get("input_json")?,
            pre_state_json: r.get("pre_state_json")?,
            error: r.get("error")?,
            prompt_id: r.get("prompt_id")?,
            rev_pre: r.get("rev_pre")?,
            rev_post: r.get("rev_post")?,
        })
    }
}

impl FromRow for AccessRow {
    fn from_row(r: &Row) -> rusqlite::Result<AccessRow> {
        Ok(AccessRow {
            id: r.get("id")?,
            call_id: r.get("call_id")?,
            resource_id: r.get("resource_id")?,
            mode: r.get("mode")?,
            workspace_id: r.get("workspace_id")?,
            line_start: r.get("line_start")?,
            line_end: r.get("line_end")?,
            old_start: r.get("old_start")?,
            old_end: r.get("old_end")?,
            version_before: r.get("version_before")?,
            version_after: r.get("version_after")?,
            detail_json: r.get("detail_json")?,
            rev: r.get("rev")?,
        })
    }
}

impl FromRow for ResourceRow {
    fn from_row(r: &Row) -> rusqlite::Result<ResourceRow> {
        Ok(ResourceRow {
            id: r.get("id")?,
            kind: r.get("kind")?,
            scope: r.get("scope")?,
            path: r.get("path")?,
            symbol: r.get("symbol")?,
            facet: r.get("facet")?,
            predicate: r.get("predicate")?,
        })
    }
}

impl FromRow for TxnRow {
    fn from_row(r: &Row) -> rusqlite::Result<TxnRow> {
        Ok(TxnRow {
            id: r.get("id")?,
            workspace: Workspace {
                id: r.get("workspace_id")?,
                repository: r.get("repository")?,
                kind: r.get("kind")?,
                machine: r.get("machine")?,
                locator: r.get("locator")?,
            },
            branch: r.get("branch")?,
            base_commit: r.get("base_commit")?,
            status: r.get("status")?,
            began_at: r.get("began_at")?,
            ended_at: r.get("ended_at")?,
            policy: r.get("policy")?,
            task_key: r.get("task_key")?,
            began_rev: r.get("began_rev")?,
            ended_rev: r.get("ended_rev")?,
            lease_expires_at: r.get("lease_expires_at")?,
            lease_rev: r.get("lease_rev")?,
            host: r.get("host").ok().flatten(),
            host_id: r.get("host_id").ok().flatten(),
            current_host: r.get("current_host").ok().flatten(),
        })
    }
}

impl FromRow for TxnEventRow {
    fn from_row(r: &Row) -> rusqlite::Result<TxnEventRow> {
        Ok(TxnEventRow { id: r.get("id")?, txn_id: r.get("txn_id")?, kind: r.get("kind")?, ts: r.get("ts")?, detail_json: r.get("detail_json")?, rev: r.get("rev")? })
    }
}

impl FromRow for WorkspaceRow {
    fn from_row(r: &Row) -> rusqlite::Result<WorkspaceRow> {
        Ok(WorkspaceRow {
            workspace: Workspace {
                id: r.get("id")?,
                repository: r.get("repository")?,
                kind: r.get("kind")?,
                machine: r.get("machine")?,
                locator: r.get("locator")?,
            },
            owner: r.get("owner")?,
            branch: r.get("branch")?,
            base_commit: r.get("base_commit")?,
            target: r.get("target")?,
            origin: r.get("origin")?,
            name: r.get("name")?,
            task_key: r.get("task_key")?,
            created_at: r.get("created_at")?,
            removed_at: r.get("removed_at")?,
        })
    }
}

impl FromRow for NotificationRow {
    fn from_row(r: &Row) -> rusqlite::Result<NotificationRow> {
        Ok(NotificationRow {
            id: r.get("id")?,
            recipient_session: r.get("recipient_session")?,
            recipient_txn: r.get("recipient_txn")?,
            source_session: r.get("source_session")?,
            source_txn: r.get("source_txn")?,
            source_call: r.get("source_call")?,
            kind: r.get("kind")?,
            severity: r.get("severity")?,
            path: r.get("path")?,
            message: r.get("message")?,
            detail_json: r.get("detail_json")?,
            dedupe_key: r.get("dedupe_key")?,
            coalesce_key: r.get("coalesce_key")?,
            created_at: r.get("created_at")?,
            delivered_at: r.get("delivered_at")?,
            delivered_call: r.get("delivered_call")?,
            created_rev: r.get("created_rev")?,
            delivered_rev: r.get("delivered_rev")?,
            hook_ms: r.get("hook_ms")?,
        })
    }
}

impl FromRow for FoundCall {
    fn from_row(r: &Row) -> rusqlite::Result<FoundCall> {
        Ok(FoundCall {
            id: r.get("id")?,
            status: r.get("status")?,
            ts_pre: r.get("ts_pre")?,
            pre_state_json: r.get("pre_state_json")?,
            head_commit: r.get("head_commit")?,
        })
    }
}

/// A column value as JSON (what node:sqlite returns: integers as numbers, text as strings, NULL as null).
pub fn value_of(r: &Row, i: usize) -> rusqlite::Result<Value> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(i)? {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => json!(n),
        ValueRef::Real(f) => mascc_stig_core::json::num(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(b) => json!(b),
    })
}
