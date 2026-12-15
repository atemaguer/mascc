//! The public types of the SDK. Every result type serializes to the SDK's JSON (camelCase keys, absent and null
//! fields kept apart), so a daemon client decodes `mascc serve`'s answers into them
//! with serde, and the in-process backend builds them from the JSON the analysis crates already write.

use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// A 1-based, inclusive line range: `(start, end)`; `[start, end]` in JSON.
pub type Lines = (i64, i64);

fn is_false(b: &bool) -> bool {
    !*b
}

// ---------------------------------------------------------------- options

/// Options of [`open`](crate::open).
#[derive(Debug, Clone, PartialEq)]
pub struct OpenOptions {
    /// A policy object, the shape of `.mascc/policy.json` whole or in part (`version` may be left out), put on top of
    /// the policy files, or used alone with `policy_files: false`. Validated by `open`.
    pub policy: Option<Value>,
    /// Read `.mascc/policy.json` and the local policy. Default true.
    pub policy_files: bool,
    /// Enable mascc for the repository if it isn't yet (what `mascc setup --no-hooks` does). Default true.
    pub create: bool,
    /// How often `on_invalidate` looks for new invalidations, in ms. Default 500.
    pub poll_ms: u64,
    /// The coordinator on another machine (spec/grpc.md "Transport"): `<host>:<port>` (TCP with TLS). Default
    /// `$MASCC_SERVER`. When set, every call goes to it: the store of this machine is never opened, and a server is
    /// never started.
    pub server: Option<String>,
    /// The bearer token for `server`. Default `$MASCC_TOKEN`.
    pub token: Option<String>,
    /// The certificate (PEM) the server's must be signed by: its own, when it is self-signed. Default `$MASCC_CA`;
    /// none: the usual web roots.
    pub ca: Option<std::path::PathBuf>,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions { policy: None, policy_files: true, create: true, poll_ms: 500, server: None, token: None, ca: None }
    }
}

impl OpenOptions {
    /// The coordinator these options name, from the options or the environment (`MASCC_SERVER`): None for the local
    /// one.
    pub fn remote_server(&self) -> Option<String> {
        self.server.clone().or_else(|| std::env::var("MASCC_SERVER").ok()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    /// The token for the coordinator (the options', else `MASCC_TOKEN`).
    pub fn remote_token(&self) -> Option<String> {
        self.token.clone().or_else(|| std::env::var("MASCC_TOKEN").ok()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    /// The CA file for the coordinator's certificate (the options', else `MASCC_CA`).
    pub fn remote_ca(&self) -> Option<std::path::PathBuf> {
        self.ca.clone().or_else(|| std::env::var("MASCC_CA").ok().filter(|s| !s.trim().is_empty()).map(std::path::PathBuf::from))
    }
}

/// A workspace: an isolated copy of the repository where one piece of work happens (spec/sdk.md "Workspaces"). Its
/// kind is the only part of mascc that knows where it is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    /// Stable, unique across machines; never a path.
    pub id: String,
    /// The repository it is a copy of (the key of the repository's state directory).
    pub repository: String,
    /// `git-worktree` (the only kind in this version).
    pub kind: String,
    /// The machine (or sandbox) it is on.
    pub machine: String,
    /// Where it is, in its kind's terms: for `git-worktree`, the worktree's root.
    pub locator: String,
}

impl From<mascc_stig_core::Workspace> for Workspace {
    fn from(w: mascc_stig_core::Workspace) -> Self {
        Workspace { id: w.id, repository: w.repository, kind: w.kind, machine: w.machine, locator: w.locator }
    }
}

impl From<Workspace> for mascc_stig_core::Workspace {
    fn from(w: Workspace) -> Self {
        mascc_stig_core::Workspace { id: w.id, repository: w.repository, kind: w.kind, machine: w.machine, locator: w.locator }
    }
}

/// Is `s` a workspace id (`ws-` and 16 hexadecimal digits)? Any other string given as a workspace is a path.
pub fn is_workspace_id(s: &str) -> bool {
    s.strip_prefix("ws-").is_some_and(|h| h.len() == 16 && h.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Which workspace a transaction happens in: a [`Workspace`], its id, or (for the local kind, `git-worktree`) a path
/// to any directory inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceRef {
    Workspace(Workspace),
    Id(String),
    Path(PathBuf),
}

impl Default for WorkspaceRef {
    fn default() -> Self {
        WorkspaceRef::Path(PathBuf::new())
    }
}

impl From<Workspace> for WorkspaceRef {
    fn from(w: Workspace) -> Self {
        WorkspaceRef::Workspace(w)
    }
}

impl From<&Workspace> for WorkspaceRef {
    fn from(w: &Workspace) -> Self {
        WorkspaceRef::Workspace(w.clone())
    }
}

impl From<PathBuf> for WorkspaceRef {
    fn from(p: PathBuf) -> Self {
        WorkspaceRef::Path(p)
    }
}

impl From<&std::path::Path> for WorkspaceRef {
    fn from(p: &std::path::Path) -> Self {
        WorkspaceRef::Path(p.to_path_buf())
    }
}

impl From<&PathBuf> for WorkspaceRef {
    fn from(p: &PathBuf) -> Self {
        WorkspaceRef::Path(p.clone())
    }
}

/// A string is a workspace id when it has the form of one ([`is_workspace_id`]), else a path.
impl From<&str> for WorkspaceRef {
    fn from(s: &str) -> Self {
        if is_workspace_id(s) {
            WorkspaceRef::Id(s.to_string())
        } else {
            WorkspaceRef::Path(PathBuf::from(s))
        }
    }
}

impl From<String> for WorkspaceRef {
    fn from(s: String) -> Self {
        WorkspaceRef::from(s.as_str())
    }
}

/// Options of [`Mascc::begin`](crate::Mascc::begin).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BeginOptions {
    /// The workspace this transaction happens in.
    pub workspace: WorkspaceRef,
    /// The agent's name in other agents' warnings, e.g. "planner-3". Default: inferred from the session.
    pub agent: Option<String>,
    /// Your task id: a task keeps its identity (and its landing priority) across retries in new work.
    pub task: Option<String>,
    /// Your session id. Default: one per workspace (`sha1("sdk:" + its locator)`, first 16 hex digits).
    pub session: Option<String>,
    /// The person this session works for, as your harness names them (local mode): sessions of one owner in one
    /// workspace are one party, and warnings name the owner as the user. Ignored over TCP.
    pub owner: Option<String>,
}

impl BeginOptions {
    pub fn new(workspace: impl Into<WorkspaceRef>) -> BeginOptions {
        BeginOptions { workspace: workspace.into(), ..Default::default() }
    }
    pub fn owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = Some(owner.into());
        self
    }
    pub fn agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }
    pub fn task(mut self, task: impl Into<String>) -> Self {
        self.task = Some(task.into());
        self
    }
    pub fn session(mut self, session: impl Into<String>) -> Self {
        self.session = Some(session.into());
        self
    }
}

/// Options of [`Transaction::validate`](crate::Transaction::validate).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ValidateOptions {
    /// The integration branch. Default: the branch the workspace was created from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Also compare with other workspaces' work that hasn't landed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub live: bool,
}

/// Options of [`Transaction::commit`](crate::Transaction::commit).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandOptions {
    /// The integration branch. Default: the branch the workspace was created from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Skip the conflict check (the checks still run).
    #[serde(default, skip_serializing_if = "is_false")]
    pub force: bool,
    /// Validate, build the merge and run the checks, but don't land (`would-land`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub dry_run: bool,
    /// Checks for this work: they must pass now (and, with landing.accumulate, for every later landing).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept: Vec<String>,
    /// Tries when another landing moves the target meanwhile. Default 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    /// Never defer: reject instead of waiting for other work to land.
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_defer: bool,
}

/// Options of [`Transaction::prepare`](crate::Transaction::prepare).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PrepareOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// Options of [`Transaction::abort`](crate::Transaction::abort).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AbortOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Keep the task's landing reservation: the task will be done again.
    #[serde(default, skip_serializing_if = "is_false")]
    pub redo: bool,
}

/// The isolation `read()` reads at. Only `read-uncommitted` is supported for now: any other value fails with
/// `unsupported` (not silently read uncommitted).
pub const READ_UNCOMMITTED: &str = "read-uncommitted";

/// Options of [`Transaction::read`](crate::Transaction::read).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOptions {
    /// `read-uncommitted` ([`READ_UNCOMMITTED`]).
    pub isolation: String,
}

impl ReadOptions {
    /// `{ isolation: 'read-uncommitted' }`.
    pub fn uncommitted() -> ReadOptions {
        ReadOptions { isolation: READ_UNCOMMITTED.into() }
    }
}

// ---------------------------------------------------------------- observations

/// The agent read a file (or part of it).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReadObservation {
    /// Relative to the transaction's workspace, or absolute.
    pub path: String,
    /// The lines it saw, in the coordinates of the version it read. Default: the whole file.
    pub lines: Option<Lines>,
    /// The text it read. Default: the file as it is on disk now.
    pub content: Option<String>,
    /// Git blob id of the version it read. Default: computed from `content`.
    pub version_before: Option<String>,
}

impl ReadObservation {
    pub fn new(path: impl Into<String>) -> ReadObservation {
        ReadObservation { path: path.into(), ..Default::default() }
    }
}

/// The agent changed a file. Give `before` when you can: it tells mascc which lines and symbols changed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WriteObservation {
    /// Relative to the transaction's workspace, or absolute.
    pub path: String,
    /// The text before the write.
    pub before: Option<String>,
    /// The write created the file (the TypeScript SDK's `before: null`).
    pub created: bool,
    /// The text after the write. Default: the file as it is on disk now.
    pub after: Option<String>,
    /// The write deleted the file (the TypeScript SDK's `after: null`).
    pub deleted: bool,
    /// The new lines (after the write). Default: computed from `before` and `after`.
    pub lines: Option<Lines>,
    /// The lines the write replaced (before it). Default: computed from `before` and `after`.
    pub old_lines: Option<Lines>,
    /// Git blob ids of the two versions. Default: computed from `before` and `after`.
    pub version_before: Option<String>,
    pub version_after: Option<String>,
    /// The tool call that made the change: its name and input, e.g. `("Edit", {file_path, old_string, new_string})`.
    pub tool: Option<(String, Value)>,
}

impl WriteObservation {
    pub fn new(path: impl Into<String>) -> WriteObservation {
        WriteObservation { path: path.into(), ..Default::default() }
    }
}

/// The agent searched (grep, glob): at landing, mascc checks the search would still find the same files.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchObservation {
    /// A regular expression (grep), or a glob pattern when `glob` is true.
    pub pattern: String,
    /// The files it found, relative to the workspace or absolute.
    pub matches: Vec<String>,
    /// Where it searched. Default: the whole workspace.
    pub path: Option<String>,
    pub glob: bool,
}

/// One thing an agent did. In JSON: the TypeScript SDK's `Observation` (`kind`: read, write, search).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    Read(ReadObservation),
    Write(WriteObservation),
    Search(SearchObservation),
}

impl From<ReadObservation> for Observation {
    fn from(o: ReadObservation) -> Self {
        Observation::Read(o)
    }
}
impl From<WriteObservation> for Observation {
    fn from(o: WriteObservation) -> Self {
        Observation::Write(o)
    }
}
impl From<SearchObservation> for Observation {
    fn from(o: SearchObservation) -> Self {
        Observation::Search(o)
    }
}

/// `Some(x)` for a present field, null included (`before: null` is not `before` left out).
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Ok(Some(Option::deserialize(d)?))
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum WireObservation {
    #[serde(rename_all = "camelCase")]
    Read {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<Lines>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version_before: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Write {
        path: String,
        #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
        before: Option<Option<String>>,
        #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
        after: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<Lines>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old_lines: Option<Lines>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version_before: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version_after: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<WireTool>,
    },
    Search {
        pattern: String,
        matches: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        glob: bool,
    },
}

#[derive(Serialize, Deserialize)]
struct WireTool {
    name: String,
    input: Value,
}

impl Serialize for Observation {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let w = match self.clone() {
            Observation::Read(o) => WireObservation::Read { path: o.path, lines: o.lines, content: o.content, version_before: o.version_before },
            Observation::Write(o) => WireObservation::Write {
                path: o.path,
                before: if o.created { Some(None) } else { o.before.map(Some) },
                after: if o.deleted { Some(None) } else { o.after.map(Some) },
                lines: o.lines,
                old_lines: o.old_lines,
                version_before: o.version_before,
                version_after: o.version_after,
                tool: o.tool.map(|(name, input)| WireTool { name, input }),
            },
            Observation::Search(o) => WireObservation::Search { pattern: o.pattern, matches: o.matches, path: o.path, glob: o.glob },
        };
        w.serialize(s)
    }
}

impl<'de> Deserialize<'de> for Observation {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match WireObservation::deserialize(d)? {
            WireObservation::Read { path, lines, content, version_before } => Observation::Read(ReadObservation { path, lines, content, version_before }),
            WireObservation::Write { path, before, after, lines, old_lines, version_before, version_after, tool } => Observation::Write(WriteObservation {
                path,
                created: matches!(before, Some(None)),
                before: before.flatten(),
                deleted: matches!(after, Some(None)),
                after: after.flatten(),
                lines,
                old_lines,
                version_before,
                version_after,
                tool: tool.map(|t| (t.name, t.input)),
            }),
            WireObservation::Search { pattern, matches, path, glob } => Observation::Search(SearchObservation { pattern, matches, path, glob }),
        })
    }
}

// ---------------------------------------------------------------- invalidations

/// Who made a change.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Source {
    pub agent: Option<String>,
    pub workspace: Option<String>,
}

/// What an invalidation invalidates: one read or call of the transaction, with the two versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvalidatedRead {
    pub path: String,
    pub symbol: Option<String>,
    /// "read" (it read the file) or "call" (its code calls the changed symbol, in `use_path`).
    pub via: String,
    /// The lines read (via "read"), or the lines that call the symbol (via "call", in `use_path`).
    pub lines: Option<Lines>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_path: Option<String>,
    /// Git blob id of the version this transaction read (None: not recorded, e.g. it never read the file).
    pub version_read: Option<String>,
    /// Git blob id of the new version (another transaction's write), or the target commit that has it.
    pub version_now: Option<String>,
}

/// An invalidation: another transaction changed code this one read or calls (src/api.ts Warning).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Warning {
    /// Usually "stale_read" or "ww"; also the notification kinds "checkpoint", "landing", "refresh".
    pub kind: String,
    /// "high" | "medium" | "low" | "info".
    pub severity: String,
    /// Workspace-relative path of the file concerned.
    pub path: Option<String>,
    /// The changed symbol that matters most (judged by symbols), e.g. "parse" or "Cart.total".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// What changed about it: "signature", "returns", "body" or "exports".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facet: Option<String>,
    pub from: Source,
    /// The sentence the agent reads.
    pub text: String,
    /// False for warnings recorded but judged unable to affect the work.
    pub relevant: bool,
    /// Milliseconds since the epoch.
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<InvalidatedRead>,
    /// The store revision it was delivered at: it holds as of that revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<i64>,
    /// What a diff cannot tell; None for a warning about this work's own state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envelope: Option<Envelope>,
    /// The hunks of the change that concern this work (a warning judged by names).
    #[serde(default)]
    pub hunks: Vec<Hunk>,
    /// How many more hunks the change has.
    #[serde(default)]
    pub more_hunks: usize,
    /// "interrupt", "digest" or "silent" (the policy's `signals.delivery`); empty when not known.
    #[serde(default)]
    pub delivery: String,
}

/// What a listener wants to hear about: a warning matches when it matches every list that is not empty (paths:
/// workspace-relative globs, as in path rules; names: words or symbols, any case; kinds: finding ids and notice kinds).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WarningFilter {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default)]
    pub kinds: Vec<String>,
}

/// Options of [`crate::Transaction::invalidations_with`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InvalidationsOptions {
    /// Only the warnings that match; the coordinator keeps the others queued.
    pub filter: Option<WarningFilter>,
    /// Also the warnings held at the `digest` level (this is a boundary of the listener's), and at `silent`.
    #[serde(default)]
    pub digest: bool,
    #[serde(default)]
    pub silent: bool,
}

/// One hunk of another work's change.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Hunk {
    pub path: String,
    /// "@@ -5,1 +5,1 @@".
    pub header: String,
    /// " " unchanged, "-" removed, "+" added.
    pub lines: Vec<String>,
}

/// Who did a change.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EnvelopeWho {
    pub agent: Option<String>,
    /// Set when it is another user than this work's.
    pub user: Option<String>,
    pub workspace: Option<String>,
    pub branch: Option<String>,
    /// The host that continues the other work now (unset for a released work), and its global id `<host>:<id>`, the
    /// same on every host whose store has it (spec/distributed.md §2 "Another host's work in a warning"). Data only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
}

/// Why: the other work's task and newest commit message.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvelopeWhy {
    pub task: Option<String>,
    pub commit_message: Option<String>,
}

/// One of this work's reads or written lines that the change touches.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Touch {
    pub path: String,
    pub lines: Option<Lines>,
    /// "read", "wrote", "calls"; matched by name only: "uses", "read-uses", "removes".
    pub how: String,
    pub word: Option<String>,
}

/// Before or after this work's read and write, by store revision.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Order {
    pub change: Option<i64>,
    pub read: Option<i64>,
    pub write: Option<i64>,
    /// "after-write", "before-write", "after-read", "before-read" or "none".
    pub relation: String,
}

/// What a warning carries besides its text and its diff.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    pub who: EnvelopeWho,
    pub why: EnvelopeWhy,
    /// "uncommitted", "committed", "landed" or "dropped".
    pub state: Option<String>,
    /// The other agent is still working on it.
    pub active: Option<bool>,
    pub why_you: Vec<Touch>,
    pub order: Option<Order>,
    /// Already merged into this work's workspace.
    pub merged: Option<bool>,
    /// A landing of this work now would be rejected for it.
    pub blocks_landing: Option<bool>,
    /// How to see more, or clear it.
    pub todo: Option<String>,
    /// News of another branch: the target the work is not on yet (`committed on feature/x, not on main`).
    #[serde(default)]
    pub not_on: Option<String>,
}

/// One delivery: the warnings, most severe first; `more`: how many are left for the next delivery
/// (`warn.max_per_delivery`); `as_of`: the store revision they were computed at. Derefs to `[Warning]`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Warnings {
    pub warnings: Vec<Warning>,
    #[serde(default)]
    pub more: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<i64>,
    /// A last line about warnings held because the task's token budget (`signals.budget`) is used up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// The harness runs mascc for this agent (`automation.lander: harness`): the texts name no mascc command, and
    /// neither does [`crate::format_warnings`] (no "run `mascc check --live`", no peek command under cut hunks).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_commands: bool,
}

impl std::ops::Deref for Warnings {
    type Target = [Warning];
    fn deref(&self) -> &[Warning] {
        &self.warnings
    }
}

impl IntoIterator for Warnings {
    type Item = Warning;
    type IntoIter = std::vec::IntoIter<Warning>;
    fn into_iter(self) -> Self::IntoIter {
        self.warnings.into_iter()
    }
}

impl<'a> IntoIterator for &'a Warnings {
    type Item = &'a Warning;
    type IntoIter = std::slice::Iter<'a, Warning>;
    fn into_iter(self) -> Self::IntoIter {
        self.warnings.iter()
    }
}

impl From<Vec<Warning>> for Warnings {
    fn from(warnings: Vec<Warning>) -> Self {
        Warnings { warnings, more: 0, as_of: None, held: None, no_commands: false }
    }
}

// ---------------------------------------------------------------- leases

/// "active", "expired" (locks and reservation released; still open and landable), or "none" (no lease yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaseState {
    Active,
    Expired,
    None,
}

/// A transaction's lease (store.md §5.2): its session's activity renews it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lease {
    pub state: LeaseState,
    /// When it expires, or expired (ms since the epoch); None: the transaction has no lease yet.
    pub expires_at: Option<i64>,
    /// The store revision of its last renewal.
    pub renewed_at: Option<i64>,
}

// ---------------------------------------------------------------- uncommitted reads

/// Another transaction, as `read()` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerWork {
    pub txn_id: Option<i64>,
    pub workspace: String,
    pub branch: Option<String>,
    /// "alice (workspace wt-a, branch a)".
    pub who: String,
}

/// A peer's last passing test run, and whether it came after its last change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Green {
    pub at: i64,
    pub command: Option<String>,
    pub after_last_change: bool,
}

/// One other transaction's version of the file or symbol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerVersion {
    pub work: PeerWork,
    pub green: Option<Green>,
    pub path: String,
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed_from: Option<String>,
    /// "uncommitted", "committed, not landed", or None.
    pub state: Option<String>,
    pub changed_at: Option<f64>,
    /// The text shown: the file's, or the symbol's. None: they deleted the file (or removed the symbol).
    pub text: Option<String>,
    pub lines: Option<Lines>,
    pub file_text: Option<String>,
    /// Git blob id.
    pub version: Option<String>,
}

/// What `read()` found: other transactions' uncommitted changes for a file or a symbol; `text` is what
/// `mascc diff --uncommitted <target>` prints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UncommittedRead {
    pub target: String,
    /// "path" | "symbol".
    pub kind: String,
    pub path: Option<String>,
    pub peers: Vec<PeerVersion>,
    pub text: String,
}

// ---------------------------------------------------------------- sync

/// Why `sync()` did not merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncSkipReason {
    NotClean,
    InProgressOp,
    Budget,
    Policy,
    NoChange,
    NotRelevant,
    Failed,
}

/// A work that landed on the target, with who and the changed files it wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandedWork {
    pub txn_id: i64,
    pub agent: String,
    pub files: Vec<String>,
}

/// The new form of a changed symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptNow {
    pub sig: String,
    pub returns: Option<String>,
}

/// One of the work's own lines that uses a changed symbol: `at` is "path:line"; `old`: it still uses the old version
/// (None: can't tell).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptSite {
    pub at: String,
    pub old: Option<bool>,
}

/// A call the target added of code the work changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptCaller {
    pub path: String,
    pub line: i64,
    pub text: String,
}

/// A changed symbol the work must adapt to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptItem {
    pub symbol: String,
    pub path: String,
    pub change: String,
    pub now: Option<AdaptNow>,
    pub sites: Vec<AdaptSite>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callers: Option<Vec<AdaptCaller>>,
}

/// What `sync()` did (the JSON's `result`: "merged" or "skipped").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "lowercase")]
pub enum SyncResult {
    #[serde(rename_all = "camelCase")]
    Merged { target: String, from: String, head: String, tip: String, fast_forward: bool, files: Vec<String>, landed: Vec<LandedWork>, adapt: Vec<AdaptItem>, text: String, ms: i64 },
    #[serde(rename_all = "camelCase")]
    Skipped { reason: SyncSkipReason, target: Option<String>, files: Vec<String>, detail: String, text: Option<String>, ms: i64 },
}

// ---------------------------------------------------------------- findings and landings

/// The other party of a finding.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FindingOther {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commits: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub txn_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Where the other work is: its workspace's locator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// A line that calls a changed definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caller {
    pub path: String,
    pub line: i64,
    pub text: String,
}

/// A finding as `validate()` and `commit()` report it: spec/findings.md, without `callIds` (store ids).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub kind: String,
    pub severity: String,
    pub txn_id: i64,
    pub path: Option<String>,
    pub lines: Option<Lines>,
    pub other_lines: Option<Lines>,
    /// "lines" | "symbol" | "file" | "unknown".
    pub precision: String,
    pub live: bool,
    pub other: Option<FindingOther>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbols: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub def_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callers: Option<Vec<Caller>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub violation: Option<String>,
    /// "error" | "warn", when a policy was applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<Vec<String>>,
}

/// A stored finding as the harness sees it, without `callIds` (src/sdk.ts publicFinding).
pub fn public_finding(f: &mascc_stig_core::Finding) -> Finding {
    let mut v = f.to_json();
    if let Some(o) = v.as_object_mut() {
        o.shift_remove("callIds");
    }
    serde_json::from_value(v).expect("a finding's JSON has the Finding shape")
}

/// One landing check's run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckRun {
    pub command: String,
    /// "setup" | "policy" | "accumulated" | "accept".
    pub source: String,
    pub ok: bool,
    pub code: Option<i32>,
    pub ms: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub timed_out: bool,
    #[serde(default)]
    pub output: String,
}

/// A checkpoint held back from a partial landing, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub commit: String,
    pub subject: String,
    pub why: String,
}

/// landing.reads: read-set: what the candidate's check looked at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadVersion {
    pub lines_checked: i64,
    pub uses: i64,
}

/// The work had landed already when a landing of it was asked for (spec/sdk.md "Landing work twice"): who landed it,
/// when, and as which commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlreadyLanded {
    /// `mascc land`, `commit()`, or `mascc's automatic landing (automation.landing: on-turn)`.
    pub by: String,
    /// When it landed (epoch ms).
    pub at: Option<i64>,
    /// The commit it landed as.
    pub commit: Option<String>,
}

/// The work was prepared: against which tip, and whether the target moved since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedInfo {
    pub base: Option<String>,
    pub moved: bool,
}

/// What a landing decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LandOutcome {
    Landed,
    Rejected,
    WouldLand,
    Deferred,
    Partial,
}

impl LandOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            LandOutcome::Landed => "landed",
            LandOutcome::Rejected => "rejected",
            LandOutcome::WouldLand => "would-land",
            LandOutcome::Deferred => "deferred",
            LandOutcome::Partial => "partial",
        }
    }
}

/// What `commit()` did (`mascc land`'s result). A rejection is a result, not an error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandResult {
    pub txn_id: i64,
    pub branch: Option<String>,
    pub target: String,
    pub result: LandOutcome,
    pub reason: Option<String>,
    /// One sentence a harness can show a person as it is: what happened, and for work that did not land, the main
    /// reason (the most severe blocking finding, else the first failed check, else `reason`), with how many more.
    #[serde(default)]
    pub summary: String,
    /// Findings that blocked landing.
    pub blocking: Vec<Finding>,
    pub below_threshold: usize,
    pub checks: Vec<CheckRun>,
    pub attempts: i64,
    /// The target tip the (last) candidate was built on, and the candidate commit.
    pub target_tip: Option<String>,
    pub candidate: Option<String>,
    pub notified: i64,
    /// Files whose merge conflicts were only concurrent additions of new definitions, resolved by keeping both.
    pub resolved: Vec<String>,
    /// Deferred: the open transactions this one waits for.
    pub waits_for: Vec<i64>,
    /// Rejected: files reserved for this transaction's task (starvation guard).
    pub reserved: Vec<String>,
    /// Partial: the branch commits that landed, and those held back with why.
    pub landed_checkpoints: Vec<String>,
    pub held: Vec<Held>,
    /// The target tips the work was validated against, one per attempt.
    pub validated_at: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_version: Option<ReadVersion>,
    /// A detached-HEAD workspace was put on this branch to land.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted: Option<String>,
    /// Rejected: the workspace started from history the target doesn't have (spec/cli.md, `mascc land`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign_base: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared: Option<PreparedInfo>,
    /// `Some(false)`: no hook and no observation saw this work; it was judged from its diff alone and stale reads were
    /// not checked. None: its reads were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads_recorded: Option<bool>,
    /// Set when the work had landed already (another caller's landing, mascc's own automatic one, or this call sent
    /// again after its connection was lost): `result` is `landed`, and nothing was done now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub already_landed: Option<AlreadyLanded>,
}

/// What `prepare()` decided: the fields of `mascc prepare --json` (`txnId` is `id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareResult {
    pub id: i64,
    pub prepared: bool,
    pub target: String,
    /// One sentence a harness can show a person as it is, as `commit()`'s `summary`: ready to land, or the main
    /// reason it is not (the most severe blocking finding), with how many more.
    #[serde(default)]
    pub summary: String,
    /// The target commit it was validated against.
    pub base: Option<String>,
    pub blocking: Vec<Finding>,
    pub findings: Vec<Finding>,
    /// `Some(false)`: no hook and no observation saw this work; it was judged from its diff alone and stale reads were
    /// not checked. None: its reads were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "readsRecorded")]
    pub reads_recorded: Option<bool>,
}

/// What `abort()` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbortResult {
    pub id: i64,
    /// Its task's reservation was released.
    pub released: bool,
    /// The open transactions that read its unlanded changes, warned.
    pub readers_warned: Vec<i64>,
}

/// What `reload_policy()` found (spec/sdk.md `reloadPolicy`; spec/grpc.md `ReloadPolicy`): the repository's policy
/// files read now, compared with the policy mascc last recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyReload {
    /// This call found and recorded a change (a `policy` event at `revision`). False when nothing changed, or when the
    /// server's tick saw the change first.
    pub changed: bool,
    /// What changed, two levels deep (`profile`, `signals.events`, `automation.landing`, `isolation` ...), and of
    /// these what applies at once (to work in progress too) and what applies to new work only.
    pub keys: Vec<String>,
    pub at_once: Vec<String>,
    pub new_work: Vec<String>,
    /// One sentence: what changed and when it applies, or that nothing did.
    pub summary: String,
    /// The profile in force: `awareness` or `isolation`.
    pub profile: String,
    /// The effective policy, as `mascc policy show --json` prints it.
    pub policy: serde_json::Value,
    /// The changed keys' values before and after (objects; empty when nothing changed).
    pub before: serde_json::Value,
    pub after: serde_json::Value,
    /// The store's revision after the call.
    pub revision: i64,
}

/// Options of `state()` (spec/sdk.md `state`; spec/grpc.md `State`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateOptions {
    /// The work: its transaction id (`"12"`), its workspace (id or name), its branch or its task. None: every open work
    /// (at the outer level: every branch with a summary).
    pub work: Option<String>,
    /// `inner` or `outer`. None: inner when the store has the work, else outer.
    pub level: Option<String>,
    /// The user to ask for (`signals.events`): a local harness may name one; over TCP it is the token's user.
    pub as_user: Option<String>,
}

impl StateOptions {
    /// The state of one work.
    pub fn work(w: impl Into<String>) -> StateOptions {
        StateOptions { work: Some(w.into()), ..Default::default() }
    }
}
