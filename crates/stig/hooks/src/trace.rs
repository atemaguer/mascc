//! Traced access in the hook (docs/tracing.md): at a shell call's PostToolUse, when
//! the workspace's kind has traced access, the files the call's processes read and wrote join the call's accesses
//! (mascc-stig-lang `extract::merge_traced`). Without it, nothing here runs: capture is as before.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use mascc_stig_core::policy::WorkspacePolicy;
use mascc_stig_core::trace::{AccessTrace, TracedCall};
use mascc_stig_core::types::{AccessRecord, PreState};
use mascc_stig_core::Workspace;
use mascc_stig_lang::extract::{locate, merge_traced, ExtractCtx, TraceSources};
use serde_json::Value;

/// The tool whose calls a tracer sees: the shell (its commands run through `mascc trace exec`).
const TRACED_TOOLS: &[&str] = &["Bash"];

/// The trace directory every workspace of this process uses, when set (`MASCC_TRACE_DIR`): traced access for any
/// kind, for trials and tests until a kind provides it itself (the `sandbox` kind will).
pub const TRACE_DIR_ENV: &str = "MASCC_TRACE_DIR";

/// The traced access of `ws`: `MASCC_TRACE_DIR`'s, else its kind's (None: the kind has none).
pub fn tracer(ws: Option<&Workspace>) -> Option<Arc<dyn AccessTrace>> {
    if let Some(dir) = mascc_stig_core::env::env_var(TRACE_DIR_ENV).filter(|d| !d.trim().is_empty()) {
        return Some(Arc::new(mascc_stig_git::trace::StraceDir::new(dir)));
    }
    let ws = ws?;
    mascc_stig_git::kinds::of(ws)?.traced_access(ws)
}

/// The rules for a workspace's traced accesses when no store is at hand (a clone on another machine): its committed
/// and local policy, else the defaults.
pub fn policy_at(root: &str, kind: &str) -> WorkspacePolicy {
    let p = Path::new(root);
    mascc_stig_core::load_policy(Some(p), &p.join(".git")).unwrap_or_else(|_| mascc_stig_core::default_policy()).workspaces.for_kind(kind)
}

/// What one call's tracing needs from the hook.
pub struct Call<'a> {
    pub tool: &'a str,
    pub payload: &'a Value,
    pub input: &'a Value,
    /// The call's PreToolUse state, before Post consumed its transient parts.
    pub pre: Option<&'a PreState>,
    /// The files that differed from HEAD at PreToolUse (None: not known, or HEAD moved during the call).
    pub dirty_before: Option<&'a [String]>,
    /// HEAD at PreToolUse.
    pub head_before: Option<&'a str>,
    /// When the call started (wall clock), if known.
    pub since_ms: Option<i64>,
}

/// The shell command of a call (Codex may send an argv).
fn command_of(input: &Value) -> String {
    match input.get("command") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
        _ => String::new(),
    }
}

/// The paths among `rels` that git ignores in the workspace at `root` (`git check-ignore`, in chunks; a tracked file
/// is never ignored).
fn git_ignored(root: &str, rels: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for chunk in rels.chunks(200) {
        let mut args: Vec<&str> = vec!["check-ignore", "--"];
        args.extend(chunk.iter().map(String::as_str));
        if let Some(text) = mascc_stig_git::git::git_maybe(root, &args) {
            out.extend(text.lines().map(str::to_string));
        }
    }
    out
}

/// Add the traced accesses of a call to `accesses` (see `merge_traced`). Does nothing for a tool the tracer doesn't
/// see, or when the call has no trace.
pub fn add(accesses: &mut Vec<AccessRecord>, tracer: &dyn AccessTrace, call: &Call, xctx: &ExtractCtx, policy: &WorkspacePolicy) {
    if !TRACED_TOOLS.contains(&call.tool) {
        return;
    }
    let tc = TracedCall {
        tool_use_id: call.payload.get("tool_use_id").and_then(Value::as_str).map(str::to_string),
        command: command_of(call.input),
        cwd: xctx.cwd.clone(),
        since_ms: call.since_ms,
    };
    let Some(traced) = tracer.accesses(&tc) else { return };
    // git's ignore rules, asked once per workspace for the files the trace names there.
    let mut by_root: HashMap<String, Vec<String>> = HashMap::new();
    for t in &traced {
        if let Some(l) = locate(&t.path, &xctx.workspaces) {
            if !l.rel.is_empty() && !l.rel.starts_with(".git/") && !policy.trace_ignored(&l.rel) {
                let v = by_root.entry(l.workspace_root).or_default();
                if !v.contains(&l.rel) {
                    v.push(l.rel);
                }
            }
        }
    }
    let ignored_by_git: HashMap<String, HashSet<String>> = by_root.iter().map(|(root, rels)| (root.clone(), git_ignored(root, rels))).collect();
    let ignored = |root: &str, rel: &str| policy.trace_ignored(rel) || ignored_by_git.get(root).is_some_and(|s| s.contains(rel));
    let head_text = |root: &str, rel: &str| call.head_before.and_then(|h| mascc_stig_git::git::blob_bytes(root, h, rel));
    let sources = TraceSources { ignored: &ignored, head_text: &head_text, dirty_before: call.dirty_before };
    merge_traced(accesses, &traced, call.pre, xctx, &sources);
}
