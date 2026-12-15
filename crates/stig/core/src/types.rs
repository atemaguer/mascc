//! Shared types and constants: the contract between the hook (writer) and the commands (readers).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::ranges::EditRange;
use crate::workspace::Workspace;

/// Prefix on every hook command mascc installs; used to find, replace and remove its entries.
pub const HOOK_MARKER: &str = "MASCC_HOOK=1";
/// Harnesses whose hooks `mascc setup` can install.
pub const AGENT_KINDS: &[&str] = &["claude-code", "codex"];
/// The harnesses `mascc hook --agent` takes: the agents above, and `generic`, a host's normalised events
/// (spec/hooks.md §12), which `setup` installs nowhere.
pub const HOOK_KINDS: &[&str] = &["claude-code", "codex", "generic"];
pub const CODEX_TOOL_HOOK_EVENTS: &[&str] = &["PreToolUse", "PostToolUse"];
pub const CODEX_LIFECYCLE_HOOK_EVENTS: &[&str] = &["SessionStart", "SessionEnd", "SubagentStart", "SubagentStop", "Stop", "UserPromptSubmit"];
pub const TOOL_HOOK_EVENTS: &[&str] = &["PreToolUse", "PostToolUse", "PostToolUseFailure", "PermissionDenied"];
pub const LIFECYCLE_HOOK_EVENTS: &[&str] = &[
    "SessionStart", "SessionEnd", "SubagentStart", "SubagentStop", "CwdChanged", "Stop", "TaskCompleted", "PostToolBatch", "UserPromptSubmit",
];
/// Meta key: '1' = store full hook payloads in raw_payload.
pub const META_RAW_CAPTURE: &str = "raw_capture";
/// Tools whose calls write files (src/live.ts WRITE_TOOLS).
pub const WRITE_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit", "apply_patch"];

pub const CALL_STATUSES: &[&str] = &["pending", "ok", "failed", "denied", "abandoned"];
pub const ACCESS_MODES: &[&str] = &["read", "write", "predicate", "exec", "peek"];
pub const TXN_STATUSES: &[&str] = &["open", "validating", "committed", "aborted"];
pub const TXN_EVENT_KINDS: &[&str] =
    &["begin", "refresh", "refresh_skip", "commit", "abort", "partial", "adopt", "boundary", "ready", "auto", "prepare", "unprepare", "expire", "landing", "outcome"];

/// Every finding id (rules and notification-only kinds).
pub const FINDING_KINDS: &[&str] = &[
    "ww", "stale_read", "write_skew", "phantom", "dirty_read", "read_version_mismatch", "isolation_violation", "checkpoint", "landing", "refresh",
    "opaque",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Info,
    Low,
    Medium,
    High,
}

impl Severity {
    pub const ALL: [Severity; 4] = [Severity::High, Severity::Medium, Severity::Low, Severity::Info];
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
            Severity::Info => "info",
        }
    }
    pub fn parse(s: &str) -> Option<Severity> {
        Severity::ALL.into_iter().find(|v| v.as_str() == s)
    }
    /// info 0, low 1, medium 2, high 3.
    pub fn rank(self) -> u8 {
        self as u8
    }
}

/// One caller line of an outgoing write skew.
#[derive(Debug, Clone, PartialEq)]
pub struct Caller {
    pub path: String,
    pub line: i64,
    pub text: String,
}

/// The other party of a finding.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Other {
    pub commits: Option<Vec<String>>,
    pub txn_id: Option<i64>,
    pub session_id: Option<String>,
    /// Where the other work is: its workspace's locator (for `git-worktree`, the worktree's root).
    pub workspace: Option<String>,
}

/// A validation result (src/types.ts Finding); spec/findings.md has the schema.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub kind: String,
    pub severity: Severity,
    pub txn_id: i64,
    pub path: Option<String>,
    pub lines: Option<(i64, i64)>,
    pub other_lines: Option<(i64, i64)>,
    /// 'lines' | 'symbol' | 'file' | 'unknown'
    pub precision: String,
    pub live: bool,
    pub other: Option<Other>,
    pub call_ids: Vec<i64>,
    pub message: String,
    pub symbols: Option<Vec<String>>,
    pub def_path: Option<String>,
    pub callers: Option<Vec<Caller>>,
    /// write_skew: 'incoming' | 'outgoing'
    pub direction: Option<String>,
    /// isolation_violation: 'shared_workspace' | 'cross_workspace'
    pub violation: Option<String>,
    /// 'error' | 'warn', when a policy was applied.
    pub level: Option<String>,
    pub diff: Option<Vec<String>>,
}

impl Finding {
    pub fn new(kind: &str, severity: Severity, txn_id: i64, message: &str) -> Finding {
        Finding {
            kind: kind.into(),
            severity,
            txn_id,
            path: None,
            lines: None,
            other_lines: None,
            precision: "unknown".into(),
            live: false,
            other: None,
            call_ids: vec![],
            message: message.into(),
            symbols: None,
            def_path: None,
            callers: None,
            direction: None,
            violation: None,
            level: None,
            diff: None,
        }
    }

    /// The JSON shape of a finding (camelCase, optional fields left out).
    pub fn to_json(&self) -> Value {
        let pair = |p: Option<(i64, i64)>| p.map(|(a, b)| json!([a, b])).unwrap_or(Value::Null);
        let mut o = Map::new();
        o.insert("kind".into(), json!(self.kind));
        o.insert("severity".into(), json!(self.severity.as_str()));
        o.insert("txnId".into(), json!(self.txn_id));
        o.insert("path".into(), json!(self.path));
        o.insert("lines".into(), pair(self.lines));
        o.insert("otherLines".into(), pair(self.other_lines));
        o.insert("precision".into(), json!(self.precision));
        o.insert("live".into(), json!(self.live));
        o.insert(
            "other".into(),
            match &self.other {
                None => Value::Null,
                Some(x) => {
                    let mut m = Map::new();
                    if let Some(c) = &x.commits {
                        m.insert("commits".into(), json!(c));
                    }
                    if let Some(t) = x.txn_id {
                        m.insert("txnId".into(), json!(t));
                    }
                    if let Some(s) = &x.session_id {
                        m.insert("sessionId".into(), json!(s));
                    }
                    if let Some(w) = &x.workspace {
                        m.insert("workspace".into(), json!(w));
                    }
                    Value::Object(m)
                }
            },
        );
        o.insert("callIds".into(), json!(self.call_ids));
        o.insert("message".into(), json!(self.message));
        if let Some(s) = &self.symbols {
            o.insert("symbols".into(), json!(s));
        }
        if let Some(d) = &self.def_path {
            o.insert("defPath".into(), json!(d));
        }
        if let Some(c) = &self.callers {
            o.insert("callers".into(), Value::Array(c.iter().map(|c| json!({"path": c.path, "line": c.line, "text": c.text})).collect()));
        }
        if let Some(d) = &self.direction {
            o.insert("direction".into(), json!(d));
        }
        if let Some(v) = &self.violation {
            o.insert("violation".into(), json!(v));
        }
        if let Some(l) = &self.level {
            o.insert("level".into(), json!(l));
        }
        if let Some(d) = &self.diff {
            o.insert("diff".into(), json!(d));
        }
        Value::Object(o)
    }
}

// ---------------------------------------------------------------- accesses (src/types.ts, src/extract.ts)

/// How a call touched a resource. 'peek': `mascc diff --uncommitted` showed another work's version of a file
/// (src/peek.ts); it is not a read of this workspace's copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessMode {
    Read,
    Write,
    Predicate,
    Exec,
    Peek,
}

impl AccessMode {
    pub const ALL: [AccessMode; 5] = [AccessMode::Read, AccessMode::Write, AccessMode::Predicate, AccessMode::Exec, AccessMode::Peek];
    /// The stored text (`access.mode`).
    pub fn as_str(self) -> &'static str {
        match self {
            AccessMode::Read => "read",
            AccessMode::Write => "write",
            AccessMode::Predicate => "predicate",
            AccessMode::Exec => "exec",
            AccessMode::Peek => "peek",
        }
    }
    pub fn parse(s: &str) -> Option<AccessMode> {
        AccessMode::ALL.into_iter().find(|m| m.as_str() == s)
    }
}

/// What was accessed (src/types.ts ResourceKey): a row of `resource`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResourceKey {
    /// 'file' | 'symbol' | 'predicate'.
    pub kind: String,
    /// 'repo' (workspace-relative path, comparable across workspaces) | 'external' (absolute path).
    pub scope: String,
    /// Workspace-relative (repo) or absolute (external) path; '' for predicates.
    pub path: String,
    pub symbol: String,
    /// '' | 'whole' | 'signature' | 'body'.
    pub facet: String,
    /// Canonical JSON of the predicate (Grep/Glob arguments); '' for files.
    pub predicate: String,
}

impl ResourceKey {
    /// A file: `scope` 'repo' or 'external'.
    pub fn file(scope: &str, path: &str) -> ResourceKey {
        ResourceKey { kind: "file".into(), scope: scope.into(), path: path.into(), symbol: String::new(), facet: String::new(), predicate: String::new() }
    }
    /// A predicate (a search), by its canonical JSON.
    pub fn predicate(scope: &str, predicate: String) -> ResourceKey {
        ResourceKey { kind: "predicate".into(), scope: scope.into(), path: String::new(), symbol: String::new(), facet: String::new(), predicate }
    }
}

/// One observed access (src/types.ts AccessRecord), produced by capture and stored as an `access` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessRecord {
    pub mode: AccessMode,
    /// None for exec accesses (opaque Bash commands).
    pub resource: Option<ResourceKey>,
    /// The workspace whose copy was touched (may differ from the agent's own workspace): its id.
    pub workspace_id: Option<String>,
    /// 1-based inclusive line range, in the coordinates of the version the agent saw (reads) or produced (writes).
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
    /// For writes: the replaced range in the pre-image (version_before coordinates).
    pub old_start: Option<i64>,
    pub old_end: Option<i64>,
    /// Git blob oids of the file before / after the call.
    pub version_before: Option<String>,
    pub version_after: Option<String>,
    pub detail: Option<Map<String, Value>>,
}

impl AccessRecord {
    /// An access with only its mode set.
    pub fn new(mode: AccessMode) -> AccessRecord {
        AccessRecord {
            mode,
            resource: None,
            workspace_id: None,
            line_start: None,
            line_end: None,
            old_start: None,
            old_end: None,
            version_before: None,
            version_after: None,
            detail: None,
        }
    }
}

/// A file as PreToolUse saw it (src/extract.ts FileSnap).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnap {
    pub abs: String,
    pub exists: bool,
    pub oid: Option<String>,
    /// None for binary or unreadable files.
    pub lines: Option<i64>,
}

/// What PreToolUse saw (src/extract.ts PreState), stored as `call.pre_state_json` for PostToolUse.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreState {
    pub files: Vec<FileSnap>,
    /// Pre-image texts of files a write tool will change but won't describe (apply_patch, shell writes), by absolute
    /// path, so Post can diff them. Transient: the hook drops them once the call completes.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub texts: Option<IndexMap<String, String>>,
    /// Files a shell command mascc can't follow might rewrite: Post records what it changed in them as writes.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub watched: Option<Vec<String>>,
    /// Before a shell command mascc can't follow: the workspace's files that differed from HEAD (workspace-relative, as
    /// `git status` lists them). Every other file was HEAD's, so Post can diff a file the command changed against HEAD,
    /// also one the work had not written before. Transient, like `texts`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub dirty: Option<Vec<String>>,
    /// Edit/MultiEdit ranges computed against the pre-image.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub edits: Option<Vec<EditRange>>,
}

impl PreState {
    /// The snapshot of `abs`, if PreToolUse took one.
    pub fn file(&self, abs: &str) -> Option<&FileSnap> {
        self.files.iter().find(|f| f.abs == abs)
    }
}

/// How much of a transaction mascc could observe (src/types.ts Coverage).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Coverage {
    pub calls: i64,
    pub failed_calls: i64,
    /// Read accesses (Read, Grep content hits).
    pub reads: i64,
    /// Grep/Glob.
    pub predicates: i64,
    pub writes: i64,
    /// Bash calls: reads unobservable.
    pub exec_calls: i64,
    /// Files changed in the workspace (per git) that no recorded write explains, e.g. written by Bash.
    pub unobserved_writes: Vec<String>,
    /// Recorded searches re-evaluated for phantoms, and those that couldn't be.
    pub predicates_evaluated: Option<i64>,
    pub predicates_unevaluable: Option<i64>,
}

impl Coverage {
    /// The JSON shape (camelCase; the two optional counts left out when None).
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("calls".into(), json!(self.calls));
        o.insert("failedCalls".into(), json!(self.failed_calls));
        o.insert("reads".into(), json!(self.reads));
        o.insert("predicates".into(), json!(self.predicates));
        o.insert("writes".into(), json!(self.writes));
        o.insert("execCalls".into(), json!(self.exec_calls));
        o.insert("unobservedWrites".into(), json!(self.unobserved_writes));
        if let Some(n) = self.predicates_evaluated {
            o.insert("predicatesEvaluated".into(), json!(n));
        }
        if let Some(n) = self.predicates_unevaluable {
            o.insert("predicatesUnevaluable".into(), json!(n));
        }
        Value::Object(o)
    }
}

// ---------------------------------------------------------------- rows as stored (src/types.ts, src/store.ts)
//
// Field names are the column names. Status and kind columns are kept as their stored text (CALL_STATUSES,
// TXN_STATUSES, TXN_EVENT_KINDS, FINDING_KINDS): a newer build may store a value this one doesn't know. mascc-stig-store
// reads them (its `FromRow`).

/// A row of `session`: `id` is session_id, or `<session_id>/<agent_id>` for subagents.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    pub id: String,
    pub parent_id: Option<String>,
    /// 'claude-code' | 'codex' | 'generic'.
    pub agent_kind: String,
    pub agent_type: Option<String>,
    /// MASCC_AGENT, or None.
    pub label: Option<String>,
    /// The workspace it works in (its id).
    pub workspace_id: Option<String>,
    pub branch: Option<String>,
    /// HEAD when first seen.
    pub base_commit: Option<String>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub last_seen_at: Option<i64>,
    pub end_reason: Option<String>,
    pub model: Option<String>,
    /// A generic session's harness, as its host names it (`Cursor`), or None.
    pub harness: Option<String>,
}

/// A row of `call`: one tool call.
#[derive(Debug, Clone, PartialEq)]
pub struct CallRow {
    pub id: i64,
    pub call_key: String,
    pub tool_use_id: Option<String>,
    pub session_id: Option<String>,
    pub txn_id: Option<i64>,
    pub tool_name: Option<String>,
    /// CALL_STATUSES.
    pub status: String,
    /// The workspace it ran in (its id).
    pub workspace_id: Option<String>,
    pub branch: Option<String>,
    pub head_commit: Option<String>,
    pub cwd: Option<String>,
    pub ts_pre: Option<i64>,
    pub ts_post: Option<i64>,
    pub duration_ms: Option<i64>,
    /// The tool input, truncated.
    pub input_json: Option<String>,
    /// The PreState captured in PreToolUse.
    pub pre_state_json: Option<String>,
    pub error: Option<String>,
    pub prompt_id: Option<String>,
    /// Store revisions of its Pre and its Post (schema v12).
    pub rev_pre: Option<i64>,
    pub rev_post: Option<i64>,
}

/// A row of `access`.
#[derive(Debug, Clone, PartialEq)]
pub struct AccessRow {
    pub id: i64,
    pub call_id: i64,
    pub resource_id: Option<i64>,
    /// ACCESS_MODES.
    pub mode: String,
    /// The workspace whose copy was touched (its id).
    pub workspace_id: Option<String>,
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
    pub old_start: Option<i64>,
    pub old_end: Option<i64>,
    pub version_before: Option<String>,
    pub version_after: Option<String>,
    pub detail_json: Option<String>,
    /// The store revision of its insert (schema v12).
    pub rev: Option<i64>,
}

/// A row of `resource`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRow {
    pub id: i64,
    pub kind: String,
    pub scope: String,
    pub path: String,
    pub symbol: String,
    pub facet: String,
    pub predicate: String,
}

impl ResourceRow {
    pub fn key(&self) -> ResourceKey {
        ResourceKey {
            kind: self.kind.clone(),
            scope: self.scope.clone(),
            path: self.path.clone(),
            symbol: self.symbol.clone(),
            facet: self.facet.clone(),
            predicate: self.predicate.clone(),
        }
    }
}

/// A row of `txn`: a transaction, the work of one (workspace, branch).
#[derive(Debug, Clone, PartialEq)]
pub struct TxnRow {
    pub id: i64,
    /// Its workspace (`txn.workspace_id`, and that workspace's row).
    pub workspace: Workspace,
    pub branch: Option<String>,
    /// HEAD of the workspace at the transaction's first call.
    pub base_commit: Option<String>,
    /// TXN_STATUSES.
    pub status: String,
    pub began_at: Option<i64>,
    pub ended_at: Option<i64>,
    /// The boundary policy that produced it.
    pub policy: String,
    /// The orchestrator's task (MASCC_TASK), shared by the transactions of its retries.
    pub task_key: Option<String>,
    pub began_rev: Option<i64>,
    pub ended_rev: Option<i64>,
    /// Its lease: active until then unless renewed; None: no lease yet. And the revision of its last renewal.
    pub lease_expires_at: Option<i64>,
    pub lease_rev: Option<i64>,
    /// Its global id (spec/distributed.md): the host whose log recorded it, and its id there (v17). None: a row read
    /// without them (a test's).
    pub host: Option<String>,
    pub host_id: Option<i64>,
    /// The host that continues it now (v19, spec/distributed.md "A work's current host"): None, its `host`; `""`, none
    /// (released by its host).
    pub current_host: Option<String>,
}

impl TxnRow {
    /// The locator of its workspace (for `git-worktree`, the worktree's root).
    pub fn locator(&self) -> &str {
        &self.workspace.locator
    }

    /// The task a transaction belongs to: its task_key, else `txn:<id>` (src/contention.ts taskKeyOf).
    pub fn task_key_or_id(&self) -> String {
        self.task_key.clone().unwrap_or_else(|| format!("txn:{}", self.id))
    }

    /// Its global id, `<host>:<id on that host>` (spec/distributed.md "Ids"): the same on every host whose store has
    /// it. A row without its host (a test's) is this machine's, with its own id.
    pub fn global_id(&self) -> String {
        let host = self.host.clone().unwrap_or_else(|| crate::workspace::this_machine().to_string());
        format!("{host}:{}", self.host_id.unwrap_or(self.id))
    }

    /// The host that continues it now: its current host, else its host (`""`: released, no host continues it).
    pub fn current(&self) -> Option<&str> {
        self.current_host.as_deref().or(self.host.as_deref())
    }

    /// How a work is named across hosts (a warning's id): its task key, else its global id.
    pub fn task_key_or_global_id(&self) -> String {
        self.task_key.clone().filter(|k| !k.is_empty()).unwrap_or_else(|| self.global_id())
    }
}

/// A row of `txn_event`.
#[derive(Debug, Clone, PartialEq)]
pub struct TxnEventRow {
    pub id: i64,
    pub txn_id: i64,
    /// TXN_EVENT_KINDS.
    pub kind: String,
    pub ts: i64,
    pub detail_json: Option<String>,
    pub rev: Option<i64>,
}

/// A row of `workspace`: one workspace of any kind (spec/store.md §7).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceRow {
    /// Its id, repository, kind, machine and locator.
    pub workspace: Workspace,
    /// The agent session it was made for, if any.
    pub owner: Option<String>,
    pub branch: Option<String>,
    pub base_commit: Option<String>,
    pub target: Option<String>,
    /// How mascc knows it: 'mascc' (mascc worktree new), 'claude-code' (Claude Code's WorktreeCreate hook), 'adopted',
    /// 'steered', 'registered' (RegisterWorkspace), 'seen' (a transaction or a session in it, nothing else).
    pub origin: String,
    pub name: Option<String>,
    pub task_key: Option<String>,
    /// None for a workspace mascc has only seen.
    pub created_at: Option<i64>,
    pub removed_at: Option<i64>,
}

/// A row of `notification`: queued for an agent session, delivered through a hook's additional context.
#[derive(Debug, Clone, PartialEq)]
pub struct NotificationRow {
    pub id: i64,
    pub recipient_session: String,
    pub recipient_txn: Option<i64>,
    pub source_session: Option<String>,
    pub source_txn: Option<i64>,
    pub source_call: Option<i64>,
    /// FINDING_KINDS.
    pub kind: String,
    pub severity: String,
    pub path: Option<String>,
    pub message: String,
    pub detail_json: Option<String>,
    pub dedupe_key: String,
    /// Live notices about the same (recipient, source, path, kind) merge while undelivered.
    pub coalesce_key: Option<String>,
    pub created_at: i64,
    pub delivered_at: Option<i64>,
    pub delivered_call: Option<i64>,
    pub created_rev: Option<i64>,
    pub delivered_rev: Option<i64>,
    /// How long the delivering hook had run when it marked this delivered (ms from its process start).
    pub hook_ms: Option<i64>,
}

/// A notification to queue (src/store.ts NewNotification).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewNotification {
    pub recipient_session: String,
    pub recipient_txn: Option<i64>,
    pub source_session: Option<String>,
    pub source_txn: Option<i64>,
    pub source_call: Option<i64>,
    pub kind: String,
    pub severity: String,
    pub path: Option<String>,
    pub message: String,
    pub detail_json: Option<String>,
    pub dedupe_key: String,
    pub coalesce_key: Option<String>,
    pub created_at: i64,
}

/// A call as PreToolUse records it (src/store.ts CallPre).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallPre {
    pub call_key: String,
    pub tool_use_id: Option<String>,
    pub session_id: Option<String>,
    pub txn_id: Option<i64>,
    pub tool_name: Option<String>,
    /// The workspace it runs in (its id).
    pub workspace_id: Option<String>,
    pub branch: Option<String>,
    pub head_commit: Option<String>,
    pub cwd: Option<String>,
    pub ts_pre: i64,
    pub input_json: Option<String>,
    pub pre_state_json: Option<String>,
    pub prompt_id: Option<String>,
}

/// What `find_call` returns: the parts of a call PostToolUse needs (src/store.ts findCall).
#[derive(Debug, Clone, PartialEq)]
pub struct FoundCall {
    pub id: i64,
    pub status: String,
    pub ts_pre: Option<i64>,
    pub pre_state_json: Option<String>,
    pub head_commit: Option<String>,
}

/// How a call ended (src/store.ts completeCall).
#[derive(Debug, Clone, PartialEq)]
pub struct CallEnd {
    /// CALL_STATUSES, not 'pending'.
    pub status: String,
    pub ts_post: i64,
    pub duration_ms: Option<i64>,
    pub error: Option<String>,
}

/// A raw hook payload (`raw_payload`, when META_RAW_CAPTURE is on).
#[derive(Debug, Clone, PartialEq)]
pub struct RawPayload {
    pub call_id: Option<i64>,
    pub session_id: Option<String>,
    pub event: String,
    pub tool_name: Option<String>,
    pub ts: i64,
    pub json: String,
}
