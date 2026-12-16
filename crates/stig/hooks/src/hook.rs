//! `mascc hook`: one entry point for every Claude Code and Codex hook event (and a host's generic event, mapped onto
//! Claude Code's by crate::generic). A hook never breaks the
//! agent: any error is logged (errors.log) and swallowed, the exit code is 0 (except WorktreeCreate / WorktreeRemove),
//! and the answer is one JSON object or nothing.
//!
//! The hook handles every event itself: live warnings, leases, peeks and the sync are mascc-stig-live's, boundaries and
//! on-done landings mascc-stig-hooks's automation. `parse_payload` says how input that is not a JSON object is handled.

use mascc_stig_git::kinds::id_at;
use crate::automation::{boundary_step, detect_signal, on_done_step, Signal, SignalInput};
use crate::context::{log_error, resolve_context, RepoContext};
use crate::green::{is_green_command, shell_command, shell_outcome, short_text};
use crate::payload::{
    adapt_output, agent_from_payload, answer_text, answer_text_full, append_context, harness_from_args, js_json, js_slice, js_truthy, normalize_payload, truncate_strings, Answer,
};
use crate::idle::idle_note;
use crate::prepared::unprepare_after_write;
use crate::settings::HOOK_TIMEOUT_S;
use crate::shared::{notice_shared, on_arrival, steer_reminder, steered_workspace};
use crate::workspace::{adopt_workspace, clean_session_workspaces, create_workspace, remove_workspace, NewWorkspace};
use mascc_stig_core::policy::{default_policy, load_policy, Policy};
use mascc_stig_core::types::{CallEnd, CallPre, PreState, RawPayload, HOOK_KINDS, META_RAW_CAPTURE};
use mascc_stig_git::gitinfo::{find_repo, locate, read_head};
use mascc_stig_lang::extract::{capture_accesses, capture_pre, rewrites_from_git, unseen, watch_clean, watch_files, watches, write_targets, ExtractCtx};
use mascc_stig_live::live::check_lease;
use mascc_stig_live::peek::peek_command_target;
use mascc_stig_live::live::{format_notices, Notice};
use mascc_stig_live::refresh::{answered_by_head, explain_unkept, held_promises, refresh_due, record_deferred, refresh_maybe_due, refresh_work, sync_work, RefreshOptions, RefreshTarget, SkipReason, SyncResult};
use mascc_stig_live::txn::Work;
pub use mascc_stig_live::txn::Where;
pub use crate::serve::HookOutput;
use mascc_stig_store::rusqlite::{params, types::Value as Sql};
use mascc_stig_store::{SqliteStore, Store, StoreError, StoreOptions, StoreResult};
use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::path::Path;
use std::time::Instant;

/// Tool inputs are stored truncated to 4 KB per string (D8).
const MAX_INPUT_STRING: usize = 4096;
const MAX_RAW_BYTES: usize = 1024 * 1024;
/// How long after its process started the hook may still wait for the store's write lock: its timeout less 2 s.
pub const HOOK_STORE_DEADLINE_MS: i64 = HOOK_TIMEOUT_S * 1000 - 2000;
/// Test only (`MASCC_TEST_HOOK_TIMEOUT_MS`, spec/hooks.md §7): the hook's timeout its own limits are taken from, in
/// ms, when longer than [`HOOK_TIMEOUT_S`] (a replay of a trace has no harness to kill it, and a loaded machine must
/// not change what it decides).
const ENV_TEST_HOOK_TIMEOUT_MS: &str = "MASCC_TEST_HOOK_TIMEOUT_MS";

/// The hook's timeout, in ms: [`HOOK_TIMEOUT_S`], or a longer `MASCC_TEST_HOOK_TIMEOUT_MS`.
fn hook_timeout_ms() -> i64 {
    let dflt = HOOK_TIMEOUT_S * 1000;
    mascc_stig_core::env::env_var(ENV_TEST_HOOK_TIMEOUT_MS).and_then(|v| v.trim().parse::<i64>().ok()).filter(|&ms| ms > dflt).unwrap_or(dflt)
}

/// [`HOOK_STORE_DEADLINE_MS`], from [`hook_timeout_ms`]: the hook's timeout less 2 s.
fn store_deadline_ms() -> i64 {
    hook_timeout_ms() - 2000
}
/// Start a sync only if the hook has run less than this (src/refresh.ts HOOK_SPENT_MS; `MASCC_HOOK_SPENT_MS`).
pub use mascc_stig_live::refresh::HOOK_SPENT_MS;
/// How long a sync may take (src/refresh.ts REFRESH_BUDGET_MS; `MASCC_SYNC_BUDGET_MS`).
pub use mascc_stig_live::refresh::REFRESH_BUDGET_MS;
/// Tools that never read or write repository files with line ranges: no live notice needs the parsers.
const NO_FILE_TOOLS: &[&str] = &["Glob", "LS", "TodoWrite", "Task", "Agent", "WebFetch", "WebSearch", "ExitPlanMode"];

const META_LEASE_NOTE: &str = "lease_note:";
const META_BATCHES: &str = "batches:";
/// Events whose answer can carry text for the agent.
const CONTEXT_EVENTS: &[&str] = &["PreToolUse", "PostToolUse", "PostToolBatch", "UserPromptSubmit", "SessionStart"];
/// Events after which a session's pending calls never end.
const CLOSING_EVENTS: &[&str] = &["PostToolBatch", "Stop", "SubagentStop", "UserPromptSubmit", "SessionEnd"];

/// How long a hook's publishing of a clone's state may take to read its working tree (each git step), in ms.
const PUBLISH_TIMEOUT_MS: u64 = 3000;

/// The events after which a workspace the coordinator can't read directly (a clone) publishes its state: a tool call
/// ended (its writes are on disk), or a turn or session ended.
const PUBLISH_EVENTS: &[&str] = &["PostToolUse", "PostToolUseFailure", "PostToolBatch", "Stop", "SubagentStop", "SessionEnd"];
/// The ends of a turn or a session: a clone publishes at them before the hook answers (what the agent did in the turn
/// is published before anything that follows it, such as a landing, reads it). After the other publish events the
/// hook only asks the clone's background process to publish (mascc-stig-git `clone::background`).
const TURN_ENDS: &[&str] = &["Stop", "SubagentStop", "SessionEnd"];
/// Tools whose call never writes a file: in an attached workspace their PostToolUse publishes nothing.
const READ_ONLY_TOOLS: &[&str] = &["Read", "Grep", "Glob", "LS", "NotebookRead", "WebFetch", "WebSearch", "TodoWrite", "ToolSearch"];
/// Lifecycle events that can be transaction boundaries.
const BOUNDARY_EVENTS: &[&str] = &["Stop", "SubagentStop", "TaskCompleted"];
/// Events that never resume a held work (spec/store.md §5.2 "Held"): the end of a turn or session, and the ones that
/// say the agent waits (a host holds its work at about the time they come, in either order).
const WAITING_EVENTS: &[&str] = &["Stop", "SubagentStop", "SessionEnd", "Notification", "PermissionRequest"];
/// Lifecycle events that need the policy: arrivals and ends.
const SESSION_EVENTS: &[&str] = &["SessionStart", "SubagentStart", "SessionEnd"];

/// A time limit from the environment when set there (a non-negative number of ms), else `dflt`.
pub fn ms_from_env(name: &str, dflt: f64) -> f64 {
    match mascc_stig_core::env::env_var(name).filter(|v| !v.is_empty()).and_then(|v| v.trim().parse::<f64>().ok()) {
        Some(n) if n.is_finite() && n >= 0.0 => n,
        _ => dflt,
    }
}

/// The event as `JSON.parse` reads it. serde_json refuses lone UTF-16 surrogates in `\u` escapes, which JSON.parse
/// takes; they are read as U+FFFD, what the TypeScript build's strings become when written to the store as UTF-8.
pub fn parse_payload(text: &str) -> Result<Value, serde_json::Error> {
    serde_json::from_str::<Value>(text).or_else(|e| match replace_lone_surrogates(text) {
        Some(fixed) => serde_json::from_str::<Value>(&fixed),
        None => Err(e),
    })
}

/// `text` with each `\uXXXX` escape of an unpaired surrogate replaced by `\ufffd`, or None when it has none.
fn replace_lone_surrogates(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let hex = |i: usize| -> Option<u16> {
        if i + 6 <= b.len() && b[i] == b'\\' && b[i + 1] == b'u' {
            u16::from_str_radix(std::str::from_utf8(&b[i + 2..i + 6]).ok()?, 16).ok()
        } else {
            None
        }
    };
    let (mut out, mut last, mut changed, mut i, mut in_str) = (String::with_capacity(text.len()), 0, false, 0, false);
    while i < b.len() {
        match b[i] {
            b'"' => in_str = !in_str,
            b'\\' if in_str => {
                if let Some(u) = hex(i) {
                    let lone = match u {
                        0xD800..=0xDBFF => match hex(i + 6) {
                            Some(0xDC00..=0xDFFF) => {
                                i += 12;
                                continue;
                            }
                            _ => true,
                        },
                        0xDC00..=0xDFFF => true,
                        _ => false,
                    };
                    if lone {
                        out.push_str(&text[last..i]);
                        out.push_str("\\ufffd");
                        changed = true;
                        last = i + 6;
                    }
                    i += 6;
                } else {
                    i += 2;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    changed.then(|| {
        out.push_str(&text[last..]);
        out
    })
}

/// `{ ...v }` of a value that is not an object: a string's UTF-16 units (an unpaired half of a pair is U+FFFD, as the
/// store writes it) or an array's elements, by index; nothing for a number or a boolean.
fn spread(v: &Value) -> Map<String, Value> {
    match v {
        Value::String(s) => s
            .chars()
            .flat_map(|c| if c.len_utf16() == 1 { vec![c] } else { vec!['\u{fffd}', '\u{fffd}'] })
            .enumerate()
            .map(|(i, c)| (i.to_string(), Value::String(c.to_string())))
            .collect(),
        Value::Array(a) => a.iter().enumerate().map(|(i, x)| (i.to_string(), x.clone())).collect(),
        _ => Map::new(),
    }
}

fn s_of<'a>(p: &'a Value, k: &str) -> Option<&'a str> {
    p.get(k).and_then(Value::as_str)
}

fn env_nonempty(name: &str) -> Option<String> {
    mascc_stig_core::env::identity_var(name).filter(|v| !v.is_empty())
}

/// Process start, for the hook's budget (a monotonic clock) and the store deadline (wall clock).
pub struct Started {
    pub at: Instant,
    pub wall_ms: i64,
}

impl Started {
    pub fn now() -> Started {
        Started { at: Instant::now(), wall_ms: mascc_stig_core::clock::wall_ms() }
    }
    fn elapsed_ms(&self) -> f64 {
        self.at.elapsed().as_secs_f64() * 1000.0
    }
}

/// `mascc hook [--agent <kind>]`: read the event on stdin, handle it, print the answer. Returns the exit code.
pub fn run(args: &[String], started: &Started) -> i32 {
    let harness = harness_from_args(args, mascc_stig_core::env::identity_var("MASCC_HARNESS").as_deref());
    if let Some(u) = harness.unknown {
        // Not a harness mascc knows: reading its payload as another's would record the wrong things. Do nothing.
        eprintln!("mascc hook: unknown harness '{u}' (expected {}); ignoring this event", HOOK_KINDS.join(" or "));
        return 0;
    }
    let mut bytes = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let out = if harness.kind == Some(crate::generic::KIND) {
        // A host's normalised event (spec/hooks.md §12): checked, then handled as the Claude Code events it means.
        crate::generic::run(args, &text, &crate::context::cwd(), started)
    } else {
        run_text(args, &text, &crate::context::cwd(), started, true)
    };
    if !out.stdout.is_empty() {
        let mut o = std::io::stdout();
        let _ = o.write_all(out.stdout.as_bytes());
        let _ = o.flush();
    }
    if !out.stderr.is_empty() {
        let _ = std::io::stderr().write_all(out.stderr.as_bytes());
    }
    out.code
}

/// `mascc serve`'s op `hook`: the event a hook process sent (its arguments, stdin and cwd; it started `elapsed_ms`
/// ago), handled here as that process would have, with its output returned. None: not an event the server runs
/// (WorktreeCreate and WorktreeRemove print their answer as they go; the hook never sends them).
pub fn run_served(args: &[String], text: &str, cwd: &Path, elapsed_ms: f64) -> Option<HookOutput> {
    if let Ok(Value::Object(p)) = parse_payload(text) {
        if matches!(p.get("hook_event_name").and_then(Value::as_str), Some("WorktreeCreate" | "WorktreeRemove")) {
            return None;
        }
    }
    let back = std::time::Duration::from_secs_f64(elapsed_ms.max(0.0) / 1000.0);
    let started = Started { at: Instant::now().checked_sub(back).unwrap_or_else(Instant::now), wall_ms: mascc_stig_core::clock::wall_ms() - elapsed_ms.max(0.0) as i64 };
    Some(run_text(args, text, cwd, &started, false))
}

/// The event in `text`, as the hook in `cwd` handles it. `may_serve`: a hook process, which first offers the event to
/// a server of the store (crate::serve); false in the server itself.
pub(crate) fn run_text(args: &[String], text: &str, cwd: &Path, started: &Started, may_serve: bool) -> HookOutput {
    let out = run_text_as_harness(args, text, cwd, started, may_serve);
    if mascc_stig_live::host::full_answer() {
        return for_host(out, text);
    }
    out
}

/// `MASCC_ANSWER=full`: an answer always has `"mascc": {"warnings": [...]}`, also where the hook has no answer for the
/// harness (nothing to say, mascc not set up, an event not recorded), so that a host can tell "no warnings" from a
/// mascc without the switch. Not for `WorktreeCreate` and `WorktreeRemove` (plain text), nor a failed hook.
fn for_host(mut out: HookOutput, text: &str) -> HookOutput {
    if out.code != 0 {
        return out;
    }
    if let Ok(Value::Object(p)) = parse_payload(text) {
        if matches!(p.get("hook_event_name").and_then(Value::as_str), Some("WorktreeCreate" | "WorktreeRemove")) {
            return out;
        }
    }
    let mut o = match serde_json::from_str::<Value>(&out.stdout) {
        Ok(Value::Object(o)) => o,
        _ if out.stdout.trim().is_empty() => Map::new(),
        _ => return out,
    };
    if !o.contains_key("mascc") {
        o.insert("mascc".into(), json!({ "warnings": [] }));
        out.stdout = mascc_stig_core::json::stringify(&Value::Object(o));
    }
    out
}

fn run_text_as_harness(args: &[String], text: &str, cwd: &Path, started: &Started, may_serve: bool) -> HookOutput {
    let mut out = HookOutput::default();
    let harness = harness_from_args(args, mascc_stig_core::env::identity_var("MASCC_HARNESS").as_deref());
    if let Some(u) = harness.unknown {
        out.stderr = format!("mascc hook: unknown harness '{u}' (expected {}); ignoring this event\n", HOOK_KINDS.join(" or "));
        return out;
    }
    let payload = match parse_payload(text) {
        Ok(v) => v,
        Err(e) => {
            // Unparseable input: log next to the store of the repo we were started in, if enabled.
            if let Some(c) = resolve_context(cwd).filter(RepoContext::is_enabled) {
                log_error(Some(&c.data_dir), &format!("SyntaxError: the hook's input is not JSON ({e})"));
            }
            return out;
        }
    };
    // JSON that is not an object: the TypeScript build reads its fields as undefined (and a spread of it, the lifecycle
    // detail, has a string's or an array's elements by index), except `null`, whose fields can't be read: a TypeError,
    // logged where the TypeScript build logs it.
    let payload = match payload {
        Value::Object(_) => payload,
        Value::Null => {
            let (field, in_repo) = match harness.kind {
                None => ("transcript_path", true),
                Some("codex") => ("turn_id", true),
                Some(_) => ("cwd", false),
            };
            let msg = format!("TypeError: Cannot read properties of null (reading '{field}')");
            if !in_repo {
                log_error(None, &msg);
            } else if let Some(c) = resolve_context(cwd).filter(RepoContext::is_enabled) {
                log_error(Some(&c.data_dir), &msg);
            }
            return out;
        }
        other => Value::Object(spread(&other)),
    };
    let serve = may_serve.then_some(args);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_event(harness.kind, payload, text, cwd, started, serve)));
    match result {
        Ok(o) => o,
        Err(e) => {
            let msg = e.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| e.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".into());
            log_error(None, &format!("mascc hook panicked: {msg}"));
            out.stderr = format!("mascc hook: internal error: {msg}\n");
            out
        }
    }
}

fn run_event(explicit_kind: Option<&'static str>, mut payload: Value, text: &str, default_cwd: &Path, started: &Started, serve: Option<&[String]>) -> HookOutput {
    let explicit = explicit_kind.is_some();
    let mut agent = explicit_kind.unwrap_or("claude-code");
    if !explicit {
        agent = agent_from_payload(&payload, agent);
    }
    normalize_payload(&mut payload, agent);
    let cwd = s_of(&payload, "cwd").map(str::to_string).unwrap_or_else(|| default_cwd.to_string_lossy().into_owned());
    let event = s_of(&payload, "hook_event_name").unwrap_or("unknown").to_string();
    // A clone joined to a coordinator on another machine: recorded here, forwarded in the background (crate::remote).
    // Only in a hook process (the server never runs an event of another machine's clone this way).
    if serve.is_some() && event != "WorktreeCreate" && event != "WorktreeRemove" {
        if let Some(j) = mascc_stig_git::clone::joined::joined_at(Path::new(&cwd)) {
            let args: Vec<String> = match explicit_kind {
                Some(k) => vec!["--agent".into(), k.into()],
                None => vec![],
            };
            return crate::remote::hook(&j, &args, agent, &payload, text);
        }
    }
    // MASCC_REPO names the repository whatever the cwd (a host that runs the agent in a directory of its own, attached
    // to the repository: spec/hooks.md §7); else the repository containing the cwd.
    let repo_env = env_nonempty("MASCC_REPO");
    let ctx = match &repo_env {
        Some(r) => resolve_context(Path::new(r)),
        None => resolve_context(Path::new(&cwd)),
    };
    // Under MASCC_STORE the store is made at its first use, by a hook too (spec/distributed.md §5).
    if let Some(c) = &ctx {
        if let Err(e) = crate::context::make_store_at_first_use(c, &format!("mascc hook ({event})")) {
            log_error(None, &e);
        }
    }
    // MASCC_STRICT=1 (a host that names the repository and the workspace): one it names that isn't there is an error,
    // never a fall back to the cwd.
    let strict = env_nonempty("MASCC_STRICT").as_deref() == Some("1");
    if let (true, Some(r)) = (strict, &repo_env) {
        if !ctx.as_ref().is_some_and(RepoContext::is_enabled) {
            let why = match &ctx {
                Some(c) => mascc_stig_core::home::not_set_up_cause(&c.repo.common_dir),
                None => "not inside a git repository".to_string(),
            };
            return HookOutput { code: 1, stderr: format!("mascc hook: MASCC_REPO={r} is not a repository where mascc is set up: {why}\n"), ..Default::default() };
        }
    }
    if event == "WorktreeCreate" || event == "WorktreeRemove" {
        return HookOutput { code: workspace_hook(ctx.as_ref(), &payload, &event), ..Default::default() };
    }
    // A git worktree no longer linked to its repository: nothing is recorded (its files are no
    // workspace's of the repository any more), and the agent is told why mascc can't sync or land it.
    if let Some(out) = broken_worktree(Path::new(&cwd), s_of(&payload, "session_id"), &event) {
        return out;
    }
    let Some(ctx) = ctx.filter(RepoContext::is_enabled) else { return HookOutput::default() };
    let data_dir = ctx.data_dir.clone();
    // A server of this store runs the event when it answers in time (and runs in this process's environment). Not with
    // MASCC_REPO: a host's event is handled here, with or without a server.
    if let Some(args) = serve.filter(|_| repo_env.is_none()) {
        let wait = std::time::Duration::from_millis((hook_timeout_ms() - 1000).saturating_sub(started.elapsed_ms() as i64).max(0) as u64);
        if let Some(out) = crate::serve::hook_via_server(&data_dir, args, text, default_cwd, started.elapsed_ms(), wait) {
            return out;
        }
    }
    // A git too old for mascc: fail open, as always; said once in errors.log and once to the agent.
    if let Some(out) = git_too_old(&data_dir, &event) {
        return out;
    }
    let opts = StoreOptions { deadline: Some(started.wall_ms + store_deadline_ms()), ..Default::default() };
    let db = match SqliteStore::open(&ctx.db_path, opts) {
        Ok(db) => db,
        Err(e) => {
            log_error(Some(&data_dir), &e.to_string());
            return HookOutput::default();
        }
    };
    mascc_stig_store::inject_busy(false);
    if let (true, Some(id)) = (strict, env_nonempty("MASCC_WORKSPACE")) {
        if let Ok(None) = db.find_workspace(&id) {
            return HookOutput { code: 1, stderr: format!("mascc hook: MASCC_WORKSPACE={id} is not a workspace of this repository\n"), ..Default::default() };
        }
    }
    let out = (|| -> StoreResult<(Option<Answer>, Vec<Value>)> {
        // Lifecycle events need not carry a tool id or turn id: keep the harness learned from tool events.
        if !explicit {
            if let Some(sid) = s_of(&payload, "session_id") {
                if db.get_session(sid)?.is_some_and(|s| s.agent_kind == "codex") {
                    agent = "codex";
                }
            }
        }
        let h = Hook::new(&db, &ctx, &payload, agent, explicit, default_cwd, started)?;
        // Live notices are judged by symbols once there is someone to notify, and a sync judges what landed by them:
        // the TypeScript hook loads its parsers only then (src/hook.ts), and judges by lines otherwise.
        mascc_stig_live::symbols::set_ready(h.loads_parsers());
        db.track_deliveries();
        let mut out = h.handle(text)?;
        let mut data = h.delivered.take();
        // No text tells the agent to run a command it can't or shouldn't run (spec/hooks.md "Commands in agent-facing
        // text"): mascc's reads where mascc isn't at hand, landing where its harness or host lands, git in an attached
        // workspace.
        let reader = mascc_stig_live::harness::Reader::decide(&h.lease_policy, h.attached());
        if reader != mascc_stig_live::harness::Reader::ALL {
            if let Some(a) = out.as_mut() {
                for k in ["additionalContext", "permissionDecisionReason"] {
                    if let Some(Value::String(t)) = a.get_mut(k) {
                        *t = mascc_stig_live::harness::for_reader(t, reader);
                    }
                }
            }
            for w in &mut data {
                if let Some(Value::String(t)) = w.get_mut("text") {
                    *t = mascc_stig_live::harness::for_reader(t, reader);
                }
            }
        }
        let out = adapt_output(out, agent);
        // What the steps took is in `out`: a store that refuses the run time now must not cost the agent its answer.
        if let Err(e) = db.record_hook_time(started.elapsed_ms()) {
            log_error(Some(&data_dir), &e.to_string());
        }
        // The symbols judgement is per event; whoever runs next in this process (the server's SDK calls) has them.
        mascc_stig_live::symbols::set_ready(true);
        Ok((out, data))
    })();
    mascc_stig_store::inject_busy(false);
    // The end of a turn or session pushes this host's news at once (spec/distributed.md §5), when the repository syncs.
    if out.is_ok() && TURN_ENDS.contains(&event.as_str()) {
        crate::sync::push_now(&ctx, &db, &event);
    }
    match out {
        Ok((a, data)) if host_answer(agent) => HookOutput { stdout: answer_text_full(a.as_ref(), data), ..Default::default() },
        Ok((Some(a), _)) => HookOutput { stdout: answer_text(&a), ..Default::default() },
        Ok((None, _)) => HookOutput::default(),
        Err(e) => {
            // The store stayed busy (or another error): the event's transaction rolled back. Logged, not raised.
            mascc_stig_live::symbols::set_ready(true);
            log_error(Some(&data_dir), &e.to_string());
            HookOutput::default()
        }
    }
}

/// Does the answer carry the warnings as data: `MASCC_ANSWER=full`, or the generic adapter (its answer is built from
/// them, crate::generic)?
fn host_answer(agent: &str) -> bool {
    agent == crate::generic::KIND || mascc_stig_live::host::full_answer()
}

/// The hook with a git older than mascc needs (mascc_stig_git::version): None when git is new enough. Else the event does
/// nothing (fail open); the first such event logs the error, and the first event that can carry text to the agent
/// tells it, once per state directory and git version (`<state dir>/git-too-old`: the version, then `told`).
/// The hook in a git worktree of an enabled repository whose link to it is broken: its git dir is gone (pruned, or the
/// repository replaced or re-initialised under it), or its branch is gone. None: not such a
/// folder. The agent is told at the start of a session and of each prompt, and at the first tool call of a session
/// (in a file of the state directory, `broken/`); other events get no answer.
fn broken_worktree(cwd: &Path, session: Option<&str>, event: &str) -> Option<HookOutput> {
    use mascc_stig_git::git_worktree::link;
    let here = crate::context::broken_here(cwd)?;
    let (b, sentence, data_dir, root) = (&here.link, &here.sentence, &here.data_dir, &here.root);
    let first_call = || {
        let dir = data_dir.join("broken");
        let key = mascc_stig_core::home::sha1_hex(format!("{}\0{}\0{}", root.display(), session.unwrap_or(""), b.why()).as_bytes());
        let marker = dir.join(&key[..16]);
        if marker.exists() {
            return false;
        }
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(&marker, sentence).is_ok()
    };
    let tell = match event {
        "SessionStart" | "UserPromptSubmit" => true,
        "PostToolUse" => first_call(),
        _ => false,
    };
    if !tell {
        return Some(HookOutput::default());
    }
    let text = match b {
        link::LinkBreak::GitdirMissing { .. } => format!("{sentence} Until it is made again, mascc checks, syncs and lands nothing here, and git does not track your files there: tell the user."),
        _ => format!("{sentence} Until it is fixed, mascc checks, syncs and lands nothing here: tell the user."),
    };
    Some(HookOutput { stdout: answer_text(&append_context(None, event, &text)), ..Default::default() })
}

fn git_too_old(data_dir: &Path, event: &str) -> Option<HookOutput> {
    let marker = data_dir.join("git-too-old");
    let why = match mascc_stig_git::version::require() {
        Ok(_) => {
            let _ = std::fs::remove_file(&marker);
            return None;
        }
        Err(e) => e.0,
    };
    let seen = std::fs::read_to_string(&marker).unwrap_or_default();
    let mut lines = seen.lines();
    let (same, told) = (lines.next() == Some(why.as_str()), lines.next() == Some("told"));
    if !same {
        log_error(Some(data_dir), &format!("{why}. The hook does nothing until then."));
    }
    let can_tell = matches!(event, "SessionStart" | "UserPromptSubmit" | "PostToolUse");
    let tell = can_tell && !(same && told);
    if !same || tell {
        let _ = std::fs::write(&marker, format!("{why}\n{}", if tell || told { "told\n" } else { "" }));
    }
    if !tell {
        return Some(HookOutput::default());
    }
    let text = format!("mascc is not running here: {why}. Until then mascc checks and syncs nothing in this workspace; tell the user.");
    Some(HookOutput { stdout: answer_text(&append_context(None, event, &text)), ..Default::default() })
}

/// The directory of an event of a work with no directory whose checkout is at `root` (as its agent sees it, or mascc's
/// own path for it): the event's `cwd` when it is in the checkout (absolute, or relative to the checkout); else the
/// checkout (a host's paths are relative to it).
fn sandbox_cwd(root: &str, given: Option<&str>) -> String {
    match given.filter(|c| !c.is_empty()) {
        Some(c) if !c.starts_with('/') => mascc_stig_lang::extract::resolve(root, c),
        Some(c) if locate(c, &[std::path::PathBuf::from(root)]).is_some() => c.to_string(),
        _ => root.to_string(),
    }
}

/// Where the local workspace whose root is `root` is now: its branch and HEAD (read on every event: the agent may commit
/// or switch).
pub fn where_is(ctx: &RepoContext, root: &str) -> Where {
    mascc_stig_live::txn::where_is(&ctx.repo.workspace_root, &ctx.repo, &ctx.workspace_at(Path::new(root)))
}

/// The workspace of this event (spec/hooks.md "Which workspace"): the one `MASCC_WORKSPACE` names (a workspace id the
/// store knows), when set; else the local kind's workspace containing `cwd` (else the one the context was resolved in).
fn where_am_i(ctx: &RepoContext, db: &SqliteStore, cwd: &str) -> Where {
    if let Some(id) = env_nonempty("MASCC_WORKSPACE") {
        match db.find_workspace(&id) {
            // A closed attachment is no workspace any more: its host's events are not recorded.
            Ok(Some(row)) if row.workspace.kind == mascc_stig_core::workspace::ATTACHED && !mascc_stig_git::kinds::exists(&row.workspace) => {
                return Where::default();
            }
            Ok(Some(row)) => return mascc_stig_live::txn::where_is(&ctx.repo.workspace_root, &ctx.repo, &row.workspace),
            Ok(None) => log_error(Some(&ctx.data_dir), &format!("MASCC_WORKSPACE={id}: no such workspace; using the workspace of {cwd}")),
            Err(e) => log_error(Some(&ctx.data_dir), &e.to_string()),
        }
    }
    let root = match locate(cwd, &ctx.roots()) {
        Some(l) => l.workspace_root,
        // MASCC_REPO with a cwd in none of its workspaces: no workspace (never the main checkout's).
        None if env_nonempty("MASCC_REPO").is_some() => return Where::default(),
        None => ctx.repo.workspace_root.clone(),
    };
    where_is(ctx, &root.to_string_lossy())
}

/// The policy for work in `workspace_root`; an invalid policy is the defaults, and its error (logged when the event is
/// handled here: the TypeScript build logs its own).
fn policy_for(ctx: &RepoContext, workspace_root: Option<&str>) -> (Policy, Option<String>) {
    match load_policy(workspace_root.map(Path::new), &ctx.repo.common_dir) {
        Ok(p) => (p, None),
        Err(e) => (default_policy(), Some(format!("PolicyError: {e}"))),
    }
}

/// One event, as the hook sees it before recording anything.
struct Hook<'a> {
    db: &'a SqliteStore,
    ctx: &'a RepoContext,
    /// The same repository, as mascc-stig-live and mascc-stig-check take it.
    p: &'a Value,
    agent: &'static str,
    event: String,
    base_session: Option<String>,
    session_id: Option<String>,
    cwd: String,
    here: Where,
    steered: Option<String>,
    /// The policy of the events that use one (src/hook.ts: tool events, boundaries, arrivals and ends), else None;
    /// `lease_policy` is the one every event renews the lease with.
    policy: Option<Policy>,
    lease_policy: Policy,
    policy_error: Option<String>,
    started: &'a Started,
    /// PostToolUse, PostToolUseFailure, PermissionDenied: the call it ends, and what it read and wrote.
    post: Option<Post>,
    /// The agent's label (`MASCC_AGENT`) and task (`MASCC_TASK`): the hook process's environment, or what a forwarded
    /// event carries.
    label: Option<String>,
    task: Option<String>,
    /// The owner a harness names (`MASCC_OWNER`): the person the session works for.
    owner: Option<String>,
    /// `MASCC_ANSWER=full`: the warnings this answer delivers, as data (spec/hooks.md "The answer for a host").
    host_data: bool,
    delivered: std::cell::RefCell<Vec<Value>>,
    /// The event's workspace is attached with no directory (`--no-dir`): its attachment. Its files are in a sandbox:
    /// paths are taken from its root, and what it wrote is what its host's `state` says (mascc-stig-git `hoststate`).
    dirless: Option<mascc_stig_git::attached::Attachment>,
}

/// What a Post event ends and records, worked out before anything is recorded (file reads, one git call).
struct Post {
    /// The pending call: (id, the call, its HEAD at Pre).
    existing: Option<(i64, mascc_stig_core::types::FoundCall, Option<String>)>,
    /// Its pre-state (as stored: key order kept), the watched files cleared when HEAD moved under the call.
    pre: Option<Value>,
    /// PostToolUse of a tool: its accesses.
    accesses: Option<Vec<mascc_stig_core::types::AccessRecord>>,
    /// A work with no directory: the state its host reported with the event, kept once the event is recorded.
    state: Option<mascc_stig_git::hoststate::WorkState>,
}

/// The key of a new call `id` of session `sid` when another call has the key `id` ([`Hook::call_key`]); a later one is
/// `<sid>::<id>::<n>`.
fn session_key(sid: &str, id: &str) -> String {
    format!("{sid}::{id}")
}

impl<'a> Hook<'a> {
    fn new(db: &'a SqliteStore, ctx: &'a RepoContext, p: &'a Value, agent: &'static str, _explicit: bool, default_cwd: &Path, started: &'a Started) -> StoreResult<Hook<'a>> {
        let event = s_of(p, "hook_event_name").unwrap_or("unknown").to_string();
        let base_session = s_of(p, "session_id").filter(|s| !s.is_empty()).map(str::to_string);
        let agent_id = s_of(p, "agent_id").filter(|s| !s.is_empty());
        let session_id = match (&base_session, agent_id) {
            (Some(b), Some(a)) => Some(format!("{b}/{a}")),
            (b, _) => b.clone(),
        };
        let mut cwd = s_of(p, "cwd").map(str::to_string).unwrap_or_else(|| default_cwd.to_string_lossy().into_owned());
        let mut here = where_am_i(ctx, db, &cwd);
        let dirless = here.workspace.as_ref().filter(|w| w.kind == mascc_stig_core::workspace::ATTACHED).and_then(mascc_stig_git::attached::of).filter(|a| a.no_dir);
        if let Some(a) = &dirless {
            cwd = sandbox_cwd(&a.root, s_of(p, "cwd"));
        }
        // A session mascc steered into a workspace of its own works there, whatever its cwd (a hook can't move it).
        let steered = match &base_session {
            Some(b) => steered_workspace(db, b)?,
            None => None,
        };
        if let Some(st) = steered.as_ref().filter(|_| here.workspace.as_ref().is_none_or(|w| w.kind != mascc_stig_core::workspace::ATTACHED)) {
            if Some(st.as_str()) != here.root() && Path::new(st).exists() {
                here = where_is(ctx, st);
            }
        }
        let uses_policy = ["PreToolUse", "PostToolUse", "PostToolBatch", "UserPromptSubmit"].contains(&event.as_str())
            || BOUNDARY_EVENTS.contains(&event.as_str())
            || SESSION_EVENTS.contains(&event.as_str());
        let (lease_policy, policy_error) = policy_for(ctx, here.root());
        // automation.owners: the settings of this work's owner (the workspace's user, else the one this harness names).
        let owner = env_nonempty("MASCC_OWNER").or_else(|| base_session.as_deref().and_then(|b| mascc_stig_store::shared::session_owner(db, b).ok().flatten()));
        let lease_policy = mascc_stig_store::shared::for_work_owner(db, lease_policy, here.workspace.as_ref().map(|w| w.id.as_str()), owner.as_deref());
        let policy = uses_policy.then(|| lease_policy.clone());
        let mut h = Hook {
            db,
            ctx,
            p,
            agent,
            event,
            base_session,
            session_id,
            cwd,
            here,
            steered,
            policy,
            lease_policy,
            policy_error,
            started,
            post: None,
            label: mascc_stig_core::env::identity_var("MASCC_AGENT"),
            task: env_nonempty("MASCC_TASK"),
            owner: env_nonempty("MASCC_OWNER"),
            host_data: host_answer(agent),
            delivered: Default::default(),
            dirless,
        };
        if ["PostToolUse", "PostToolUseFailure", "PermissionDenied"].contains(&h.event.as_str()) {
            h.post = Some(h.prepare_post()?);
        }
        Ok(h)
    }

    fn xctx(&self) -> ExtractCtx {
        ExtractCtx { cwd: self.cwd.clone(), workspaces: self.ctx.workspace_strings(), ids: self.ctx.workspace_ids() }
    }

    fn prepare_post(&self) -> StoreResult<Post> {
        let existing = self.find_pending()?;
        let (pre_raw, head_before) = match &existing {
            Some((_, f, h)) => (f.pre_state_json.clone(), h.clone()),
            None => (None, None),
        };
        let mut pre: Option<Value> = pre_raw.as_deref().and_then(|t| serde_json::from_str::<Value>(t).ok()).filter(|v| !v.is_null());
        // HEAD moved during the call (a commit is fine, a merge or checkout is not): the watched files' changes may be git's.
        let mut moved = false;
        if let Some(Value::Object(o)) = pre.as_mut() {
            let watched = o.get("watched").is_some_and(js_truthy);
            if (watched || o.contains_key("dirty")) && existing.is_some() && head_before != self.here.head && !self.is_commit_of(head_before.as_deref()) {
                if watched {
                    o.insert("watched".into(), json!([]));
                }
                moved = true;
            }
        }
        let mut state = None;
        let accesses = match (self.event.as_str(), self.tool()) {
            ("PostToolUse", Some(tool)) if self.dirless.is_some() => {
                let (accesses, s) = self.dirless_accesses(tool);
                state = s;
                Some(accesses)
            }
            ("PostToolUse", Some(tool)) => {
                let mut typed: Option<PreState> = pre.as_ref().and_then(|v| serde_json::from_value(v.clone()).ok());
                let tracer = crate::trace::tracer(self.here.workspace.as_ref());
                let traced_pre = tracer.as_ref().and_then(|_| typed.clone());
                if let Some(st) = typed.as_mut().filter(|st| st.dirty.is_some()) {
                    match (moved, self.root(), head_before.as_deref()) {
                        (false, Some(root), Some(head)) => {
                            let now = mascc_stig_git::git::dirty_paths(root).unwrap_or_default();
                            watch_clean(st, root, &now, |rel| mascc_stig_git::git::blob_bytes(root, head, rel));
                        }
                        _ => st.dirty = None,
                    }
                }
                let empty = Value::Object(Map::new());
                let input = self.input().unwrap_or(&empty);
                let xctx = self.xctx();
                let mut accesses = capture_accesses(tool, input, self.p.get("tool_response").unwrap_or(&Value::Null), typed.as_ref(), &xctx);
                // What git brought in under the call (a rebase, a merge of main) is not the work's writing.
                if let (Some(root), true) = (self.root(), existing.is_some() && (tool == "Bash" || unseen(input))) {
                    if crate::brought::git_moved_files(root, head_before.as_deref(), self.here.head.as_deref(), rewrites_from_git(input)) {
                        crate::brought::drop_git_brought(&mut accesses, root, self.workspace_id());
                    }
                }
                if let Some(tracer) = tracer {
                    // The files the call's processes read and wrote, from the kind's tracer (spec/hooks.md §2).
                    let kind = self.here.workspace.as_ref().map(|w| w.kind.as_str()).unwrap_or(mascc_stig_core::workspace::GIT_WORKTREE);
                    let policy = self.lease_policy.workspaces.for_kind(kind);
                    // Times from MASCC_NOW are not the tracer's clock: then the call's start is not used.
                    let since_ms = existing.as_ref().filter(|_| mascc_stig_core::env::env_var("MASCC_NOW").is_none()).and_then(|(_, f, _)| f.ts_pre);
                    let call = crate::trace::Call {
                        tool,
                        payload: self.p,
                        input,
                        pre: traced_pre.as_ref(),
                        dirty_before: if moved { None } else { traced_pre.as_ref().and_then(|s| s.dirty.as_deref()) },
                        head_before: head_before.as_deref(),
                        since_ms,
                    };
                    crate::trace::add(&mut accesses, tracer.as_ref(), &call, &xctx, &policy);
                }
                self.known_writes(tool, input, existing.as_ref().is_some_and(|(_, f, _)| f.ts_pre.is_some()), &mut accesses, &xctx);
                // In an attached directory only its own files are the work's: a read outside it (the agent's memory,
                // a reference checkout, the repository's own checkouts) is not recorded, and makes no finding.
                if let Some(id) = self.workspace_id().filter(|_| self.attached()) {
                    accesses.retain(|a| a.resource.is_none() || a.workspace_id.as_deref() == Some(id));
                }
                Some(accesses)
            }
            _ => None,
        };
        Ok(Post { existing, pre, accesses, state })
    }

    /// A forwarded event of an attached work that carries its host's `state` (a work with no directory, on another
    /// host): kept as that work's state, against the base its workspace was recorded at.
    fn keep_reported_state(&self, db: &SqliteStore, now: i64) {
        let Some(ws) = self.here.workspace.as_ref().filter(|w| w.kind == mascc_stig_core::workspace::ATTACHED) else { return };
        let Some(files) = self.p.get(crate::generic::STATE_FIELD).and_then(|v| mascc_stig_git::hoststate::parse(v).ok()) else { return };
        // The attach's base: the workspace's, else (its row made from a hook entry) its open work's.
        let base = db.find_workspace(&ws.id).ok().flatten().and_then(|w| w.base_commit).or_else(|| db.list_txns(Some("open"), Some(&ws.id)).ok().and_then(|mut t| t.pop()).and_then(|t| t.base_commit));
        let Some(base) = base else { return };
        let s = mascc_stig_git::hoststate::WorkState { base, coordinator: self.ctx.cwd(), files, at: now };
        if let Err(e) = mascc_stig_git::hoststate::save(ws, &s) {
            log_error(Some(&self.ctx.data_dir), &format!("keeping the state of {}: {e}", ws.id));
        }
    }

    /// The reads, writes and searches of a call in a work with no directory (spec/hooks.md §12, "A work with no
    /// directory"): its reads and searches as the event names them, each read at the version the event gives
    /// (`versions`), else at the work's last reported state (else its base); its writes what its `state` changed
    /// against the state before, line by line (mascc-stig-git `hoststate::delta`). A write tool's post with no `state`
    /// writes its files, lines unknown. Returns them and the new state to keep.
    fn dirless_accesses(&self, tool: &str) -> (Vec<mascc_stig_core::types::AccessRecord>, Option<mascc_stig_git::hoststate::WorkState>) {
        use mascc_stig_core::types::{AccessMode, AccessRecord, ResourceKey};
        use mascc_stig_git::hoststate;
        let (Some(a), Some(ws)) = (self.dirless.as_ref(), self.here.workspace.as_ref()) else { return (vec![], None) };
        let empty = Value::Object(Map::new());
        let input = self.input().unwrap_or(&empty);
        let xctx = self.xctx();
        let mut accesses = capture_accesses(tool, input, self.p.get("tool_response").unwrap_or(&Value::Null), None, &xctx);
        // Only its own files are the work's; what it wrote is its host's to say.
        let named_writes: Vec<String> = accesses.iter().filter(|x| x.mode == AccessMode::Write && x.workspace_id.as_deref() == Some(ws.id.as_str())).filter_map(|x| x.resource.as_ref().map(|r| r.path.clone())).collect();
        accesses.retain(|x| x.mode != AccessMode::Write && (x.resource.is_none() || x.workspace_id.as_deref() == Some(ws.id.as_str())));
        let prev = hoststate::load(ws).filter(|s| s.base == a.base);
        let coord = self.ctx.cwd();
        let known = |rel: &str| match prev.as_ref().and_then(|s| s.file(rel)) {
            Some(f) => f.blob.clone(),
            None => mascc_stig_git::git::blob_at(&coord, &a.base, rel),
        };
        let given = self.p.get(crate::generic::VERSION_FIELD).and_then(Value::as_str).map(str::to_string);
        let offset = input.get("offset").and_then(Value::as_i64);
        let limit = input.get("limit").and_then(Value::as_i64).filter(|l| *l < crate::generic::WHOLE_FILE);
        for x in accesses.iter_mut().filter(|x| x.mode == AccessMode::Read) {
            let Some(rel) = x.resource.as_ref().filter(|r| r.kind == "file").map(|r| r.path.clone()) else { continue };
            x.version_before = if tool == "Read" { given.clone() } else { None }.or_else(|| known(&rel));
            if let (true, None, Some(o), Some(l)) = (tool == "Read", x.line_start, offset, limit) {
                (x.line_start, x.line_end) = (Some(o.max(1)), Some(o.max(1) + l - 1));
            }
        }
        let write = |rel: &str, detail: Map<String, Value>| {
            let mut w = AccessRecord::new(AccessMode::Write);
            w.resource = Some(ResourceKey::file("repo", rel));
            w.workspace_id = Some(ws.id.clone());
            w.detail = Some(detail);
            w
        };
        let via = if unseen(input) { "other" } else if tool == "Bash" { "shell" } else { tool };
        let sent = self.p.get(crate::generic::STATE_FIELD);
        let Some(files) = sent.and_then(|v| hoststate::parse(v).ok()) else {
            if sent.is_some() {
                return (accesses, None); // another part of the event carried the state, and its writes
            }
            // No state: the files it names, lines unknown.
            for rel in named_writes {
                let mut d = Map::new();
                d.insert("via".into(), json!(via));
                d.insert("ranges".into(), json!("whole"));
                d.insert("pre".into(), json!("none"));
                accesses.push(write(&rel, d));
            }
            return (accesses, None);
        };
        for dl in hoststate::delta(prev.as_ref().map(|s| s.files.as_slice()), &files) {
            let mut d = Map::new();
            d.insert("via".into(), json!(via));
            d.insert("pre".into(), json!("state"));
            let base = || {
                let mut w = write(&dl.path, d.clone());
                (w.version_before, w.version_after) = (dl.before.clone(), dl.after.clone());
                w
            };
            match (&dl.after, &dl.hunks) {
                (None, _) => {
                    let mut w = base();
                    w.detail.get_or_insert_with(Map::new).insert("deleted".into(), json!(true));
                    accesses.push(w);
                }
                (Some(_), Some(hs)) if !hs.is_empty() => {
                    for h in hs {
                        let mut w = base();
                        if h.new.1 >= h.new.0 {
                            (w.line_start, w.line_end) = (Some(h.new.0), Some(h.new.1));
                        }
                        (w.old_start, w.old_end) = (Some(h.old.0), Some(h.old.1));
                        w.detail.get_or_insert_with(Map::new).insert("source".into(), json!("state"));
                        accesses.push(w);
                    }
                }
                _ => {
                    let mut w = base();
                    let dd = w.detail.get_or_insert_with(Map::new);
                    dd.insert("ranges".into(), json!("whole"));
                    dd.insert("created".into(), json!(dl.before.is_none()));
                    accesses.push(w);
                }
            }
        }
        let now = mascc_stig_core::clock::now_ms();
        (accesses, Some(hoststate::WorkState { base: a.base.clone(), coordinator: coord, files, at: now }))
    }

    fn tool(&self) -> Option<&str> {
        s_of(self.p, "tool_name")
    }

    /// The writes of a call whose pre-image can't show them (spec/hooks.md §2 "A write with no pre-image"): a write
    /// with no PreToolUse (a host that sends only the post), a generic write whose pre came after the write, a shell
    /// command with no PreToolUse, a generic shell command mascc can't follow. Each file it changed is diffed against
    /// what the work had before the call as far as mascc knows: in an attached directory its last published state
    /// (else its base); elsewhere HEAD. Its changed lines replace a whole-file write. A file whose content is what the
    /// work's last recorded write of it left is not this call's.
    fn known_writes(&self, tool: &str, input: &Value, had_pre: bool, accesses: &mut Vec<mascc_stig_core::types::AccessRecord>, xctx: &ExtractCtx) {
        use mascc_stig_core::types::{AccessMode, AccessRecord};
        let (Some(root), Some(ws)) = (self.root(), self.here.workspace.as_ref()) else { return };
        let generic = self.agent == crate::generic::KIND;
        // A host's tool mascc knows nothing of is a shell command it can't follow, whatever its name.
        let other = unseen(input);
        let file_tool = !other && matches!(tool, "Write" | "Edit" | "MultiEdit" | "apply_patch");
        if !file_tool && tool != "Bash" && !other {
            return;
        }
        let path_of = |a: &AccessRecord| a.resource.as_ref().filter(|_| a.workspace_id.as_deref() == Some(ws.id.as_str())).map(|r| r.path.clone());
        let unresolved = |a: &AccessRecord| {
            a.mode == AccessMode::Write && path_of(a).is_some() && a.old_start.is_none() && !a.detail.as_ref().is_some_and(|d| d.get("deleted") == Some(&json!(true)))
        };
        let resolved: std::collections::HashSet<String> = accesses.iter().filter(|a| a.mode == AccessMode::Write && !unresolved(a)).filter_map(path_of).collect();
        let roots = self.ctx.roots();
        let rel_of = |abs: &str| locate(abs, &roots).filter(|l| l.workspace_root == Path::new(root)).map(|l| l.rel);
        // The files to look at (None: every file that differs from the known state).
        let wanted: Option<Vec<String>> = if file_tool {
            // With a PreToolUse its snapshot is the pre-image (a file it did not see was new).
            let mut rels: Vec<String> = if had_pre { vec![] } else { accesses.iter().filter(|a| unresolved(a)).filter_map(path_of).collect() };
            if generic && had_pre {
                // Its pre may have come after the write (a host's notice): a file it names with no write recorded.
                let written: std::collections::HashSet<String> = accesses.iter().filter(|a| a.mode == AccessMode::Write).filter_map(path_of).collect();
                rels.extend(write_targets(tool, input, &self.cwd).iter().filter_map(|a| rel_of(a)).filter(|r| !written.contains(r)));
            }
            if rels.is_empty() {
                return;
            }
            Some(rels)
        } else if !had_pre || (generic && watches(tool, input)) {
            None
        } else {
            return;
        };
        let attachment = if self.attached() { mascc_stig_git::attached::of(ws) } else { None };
        let (changed, from): (Vec<String>, (String, String)) = match &attachment {
            Some(a) => {
                let Some(tree) = mascc_stig_git::attached::known_tree(a) else { return };
                let Some(changed) = mascc_stig_git::attached::changed_since(a, &tree) else { return };
                (changed, (a.coordinator.clone(), tree))
            }
            None => {
                let Some(head) = self.here.head.clone() else { return };
                let changed = match &wanted {
                    Some(r) => r.clone(),
                    None if had_pre => return, // a shell command watched at its Pre: its watch says what it changed
                    None => {
                        let own: std::collections::HashSet<String> = self.own_writes().iter().filter_map(|a| rel_of(a)).collect();
                        mascc_stig_git::git::dirty_paths(root).unwrap_or_default().into_iter().filter(|r| !own.contains(r)).collect()
                    }
                };
                (changed, (root.to_string(), head))
            }
        };
        let mut seen = std::collections::HashSet::new();
        let files: Vec<String> = changed
            .into_iter()
            .filter(|r| wanted.as_ref().is_none_or(|w| w.contains(r)) && !resolved.contains(r) && seen.insert(r.clone()))
            .take(200)
            .collect();
        for rel in files {
            let abs = mascc_stig_lang::js::posix::join(&[root, &rel]);
            let now = mascc_stig_lang::extract::snapshot(&abs).0;
            if now.oid.is_some() && now.oid == self.last_written(&ws.id, &rel) {
                continue; // what the work's last recorded write of it left: not this call's
            }
            let mut st = PreState::default();
            mascc_stig_lang::extract::known_pre(&mut st, &abs, mascc_stig_git::git::blob_bytes(&from.0, &from.1, &rel).as_deref());
            // What the call's own record said of the file (a patch's operation, a move) stays.
            let mut d = accesses.iter().find(|a| unresolved(a) && path_of(a).as_deref() == Some(rel.as_str())).and_then(|a| a.detail.clone()).unwrap_or_default();
            for k in ["ranges", "created", "text"] {
                d.shift_remove(k);
            }
            d.entry("via").or_insert_with(|| json!(if other { "other" } else if tool == "Bash" { "shell" } else { tool }));
            d.insert("pre".into(), json!("known"));
            let writes = mascc_stig_lang::extract::diff_write(&abs, Some(&st), xctx, d);
            accesses.retain(|a| !(unresolved(a) && path_of(a).as_deref() == Some(rel.as_str())));
            accesses.extend(writes);
        }
    }

    /// The blob the work's latest recorded write of `rel` in workspace `ws` left, if any.
    fn last_written(&self, ws: &str, rel: &str) -> Option<String> {
        self.db
            .one::<Option<String>>(
                "SELECT a.version_after FROM access a JOIN resource r ON r.id = a.resource_id JOIN call c ON c.id = a.call_id JOIN txn t ON t.id = c.txn_id
                  WHERE t.workspace_id = ?1 AND t.status = 'open' AND a.workspace_id = ?1 AND a.mode = 'write' AND r.kind = 'file' AND r.path = ?2 ORDER BY a.id DESC LIMIT 1",
                params![ws, rel],
            )
            .ok()
            .flatten()
            .flatten()
    }

    fn input(&self) -> Option<&Value> {
        self.p.get("tool_input")
    }

    fn root(&self) -> Option<&str> {
        self.here.root()
    }

    /// Is this event's workspace an attached one (a directory its host manages)?
    fn attached(&self) -> bool {
        self.here.workspace.as_ref().is_some_and(|w| w.kind == mascc_stig_core::workspace::ATTACHED)
    }

    /// The task key of this event's work: `MASCC_TASK` (or what a forwarded event carries), else, in an attached
    /// workspace, the task it was attached for. A work begun without `MASCC_TASK` in its hooks has the attach's key, so
    /// its warnings name it (`other.task`) and their ids are the same on every host (spec/distributed.md §2).
    fn task_key(&self) -> Option<String> {
        self.task.clone().or_else(|| self.here.workspace.as_ref().filter(|_| self.attached()).and_then(mascc_stig_git::attached::of).map(|a| a.task))
    }

    /// The id of this event's workspace.
    fn workspace_id(&self) -> Option<&str> {
        self.here.workspace.as_ref().map(|w| w.id.as_str())
    }

    /// Would the TypeScript hook load its parsers for this event (src/hook.ts run): a PostToolUse of a tool that may
    /// touch code while more than one transaction is open, or a PostToolUse / PostToolBatch when a sync may be due.
    fn loads_parsers(&self) -> bool {
        let event = self.event.as_str();
        let tool = self.tool().unwrap_or("");
        let file = self.input().and_then(|i| i.get("file_path")).and_then(Value::as_str);
        let file_ok = match self.input().and_then(|i| i.get("file_path")) {
            Some(Value::String(f)) => mascc_stig_lang::lang_for(f).is_some(),
            _ => true,
        };
        if event == "PostToolUse" && !NO_FILE_TOOLS.contains(&tool) && !tool.starts_with("mcp__") && file_ok && self.others_open() {
            return true;
        }
        (event == "PostToolUse" || event == "PostToolBatch") && refresh_maybe_due(self.db, self.ctx, &self.cwd, file)
    }

    /// More than one open transaction: a tool call may concern another agent.
    fn others_open(&self) -> bool {
        self.db.one::<i64>("SELECT COUNT(*) FROM (SELECT 1 FROM txn WHERE status = 'open' LIMIT 2)", []).ok().flatten().unwrap_or(0) > 1
    }

    // ---- the event, handled here

    /// This session's work (the attached workspace `MASCC_WORKSPACE` names) is continued by another host now, or was
    /// released, and its session here was ended for it (spec/distributed.md "A work's current host"): the sentence that
    /// tells the agent, at its first event that can carry one (a session's start, a prompt, a tool's result); None
    /// otherwise, and after it was told.
    fn moved_away(&self, now: i64) -> StoreResult<Option<String>> {
        let db = self.db;
        if !matches!(self.event.as_str(), "SessionStart" | "UserPromptSubmit" | "PostToolUse") {
            return Ok(None);
        }
        let (Some(id), Some(sid)) = (env_nonempty("MASCC_WORKSPACE"), self.session_id.as_deref()) else { return Ok(None) };
        let key = format!("handoff-told:{sid}");
        // Its work joined the task's work another host began first (both hosts attached the task before either knew
        // of the other's work): any session in it is told, once (one that began after the join too).
        if let Some((joined, into)) = mascc_stig_store::join::joined_in_workspace(db, &id)? {
            if db.get_meta(&key)?.is_some() {
                return Ok(None);
            }
            db.with_tx(|db| db.set_meta(&key, Some(&now.to_string())))?;
            let t = db.get_txn(joined)?;
            let task = t.as_ref().and_then(|t| t.task_key.clone()).unwrap_or_else(|| into.clone());
            let other = mascc_stig_store::log::txn_of_global(db, &into)?.and_then(|o| db.get_txn(o).ok().flatten());
            let host = other.as_ref().and_then(|o| o.current().map(str::to_string)).filter(|h| !h.is_empty()).or_else(|| into.rsplit_once(':').map(|(h, _)| h.to_string())).unwrap_or_default();
            return Ok(Some(format!(
                "[mascc] The task {task} was attached on host {host} too, before this host knew of it, and its work there began first: that is the task's one work, and this session's work here joined it. What it did here is kept, and no longer recorded or checked, and other agents are not told of it. Stop here; attach the task again on this host to continue its work here."
            )));
        }
        let ended: Option<Option<String>> = db.one("SELECT end_reason FROM session WHERE id = ? AND workspace_id = ?", params![sid, id])?;
        if !matches!(ended.flatten().as_deref(), Some(mascc_stig_live::takeover::SUPERSEDED) | Some(mascc_stig_live::takeover::RELEASED)) {
            return Ok(None);
        }
        let Some(t) = db.list_txns(Some("open"), Some(&id))?.pop() else { return Ok(None) };
        let me = mascc_stig_store::log::store_host(db)?;
        let Some(cur) = t.current().map(str::to_string).filter(|c| *c != me) else { return Ok(None) };
        if db.get_meta(&key)?.is_some() {
            return Ok(None);
        }
        db.with_tx(|db| db.set_meta(&key, Some(&now.to_string())))?;
        let task = t.task_key.clone().unwrap_or_else(|| t.global_id());
        Ok(Some(if cur.is_empty() {
            format!("[mascc] The task {task}'s work was released on this host, for another host to continue it: this session's work here is no longer recorded or checked, and other agents are not told of it. Stop here; the work goes on where the task is attached next.")
        } else {
            format!("[mascc] The task {task}'s work continues on host {cur} now (the task was attached there): this session's work here is no longer recorded or checked, and other agents are not told of it. Stop here; the work goes on there.")
        }))
    }

    fn handle(&self, raw_text: &str) -> StoreResult<Option<Answer>> {
        let db = self.db;
        let now = mascc_stig_core::clock::now_ms();
        let event = self.event.as_str();
        if let Some(e) = &self.policy_error {
            log_error(Some(&self.ctx.data_dir), e); // an invalid policy must not break the agent: the defaults
        }
        // MASCC_REPO, and no workspace of it here (a cwd outside its workspaces, a closed attachment): nothing to record.
        // A session whose work another host continues now is told so, once.
        if self.here.workspace.is_none() && env_nonempty("MASCC_REPO").is_some() {
            return Ok(self.moved_away(now)?.map(|text| append_context(None, event, &text)));
        }
        // An attached workspace whose work joined its task's work of another host (its attachment closes at the next
        // sync, once its state is on the remote): nothing more is recorded, and its session is told once.
        if let Some(ws) = self.here.workspace.as_ref().filter(|_| self.attached()) {
            if mascc_stig_store::join::joined_in_workspace(db, &ws.id)?.is_some() {
                return Ok(self.moved_away(now)?.map(|text| append_context(None, event, &text)));
            }
        }
        // A clone's own copy of the target follows the coordinator's, before the tool call runs.
        if let (Some(ws), "PreToolUse") = (self.here.workspace.as_ref(), event) {
            if ws.kind != mascc_stig_core::workspace::GIT_WORKTREE && !self.attached() {
                if let Ok(Some(t)) = self.conflicts_target() {
                    crate::workspace::follow_target_soon(self.ctx, self.db, ws, &t, self.policy.as_ref(), self.started.wall_ms + HOOK_SPENT_MS as i64);
                }
            }
        }
        // A clone's writes reach the others only through what it publishes: before this event's analyses read them.
        if let Some(ws) = self.here.workspace.as_ref().filter(|_| self.attached()) {
            mascc_stig_git::clone::wip::set_timeout(std::time::Duration::from_millis(PUBLISH_TIMEOUT_MS));
            self.publish_attached(ws);
        } else if let Some(ws) = self.here.workspace.as_ref().filter(|_| PUBLISH_EVENTS.contains(&event)) {
            mascc_stig_git::clone::wip::set_timeout(std::time::Duration::from_millis(PUBLISH_TIMEOUT_MS));
            // The end of a turn publishes now and waits for it; a write inside a turn asks the background process.
            let closing = TURN_ENDS.contains(&event);
            crate::workspace::publish(self.ctx, ws, self.policy.as_ref(), closing);
        }
        let workspaces = self.ctx.workspace_strings();
        let xctx = ExtractCtx { cwd: self.cwd.clone(), workspaces, ids: self.ctx.workspace_ids() };
        // This session's work in this workspace (identity: the session, its MASCC_AGENT label, MASCC_TASK; in an
        // attached workspace without MASCC_TASK, the task it was attached for).
        let task = self.task_key();
        let work: Option<Work> = match (&self.session_id, &self.here.workspace) {
            (Some(sid), Some(ws)) => Some(Work::attach(db, self.ctx, ws, sid, task.as_deref())),
            _ => None,
        };
        if let Some(w) = &work {
            w.host_data.set(self.host_data);
        }
        let empty = Value::Object(Map::new());
        let input = self.input().unwrap_or(&empty);
        // Pre-state is captured before taking the write lock: it only reads the filesystem.
        let pre_state = match (event, self.tool()) {
            // A work with no directory: nothing here to look at before the call.
            ("PreToolUse", Some(_)) if self.dirless.is_some() => None,
            ("PreToolUse", Some(tool)) => self.watch_dirty(tool, input, watch_files(tool, input, capture_pre(tool, input, &xctx), || self.own_writes(), &xctx)),
            _ => None,
        };
        // Transactions whose session stopped renewing their lease are aborted by whoever notices first.
        if let Err(e) = mascc_stig_store::lease::expire_leases(db, now) {
            log_error(Some(&self.ctx.data_dir), &e.to_string());
        }
        // Attached works nothing was heard of for lease.abandon_attached_after are abandoned (not this event's own).
        if let Some(after) = self.lease_policy.lease_abandon_attached_ms.filter(|_| !self.ctx.attached.is_empty()) {
            let mine = self.workspace_id();
            let others = self.ctx.attached.iter().any(|(_, w)| Some(w.id.as_str()) != mine);
            if others {
                if let Err(e) = mascc_stig_check::attached::abandon_idle_except(db, self.ctx, after, now, mine) {
                    log_error(Some(&self.ctx.data_dir), &e.to_string());
                }
            }
        }
        // Syncs whose record the store refused (their message already shown): recorded before anything reads them.
        self.logged(record_deferred(db, &self.ctx.data_dir));
        let mut refresh: Option<(RefreshTarget, i64)> = None;
        // A subagent's workspace before this event (its on-done landing is of that workspace).
        let before_wt = match (&self.session_id, event) {
            (Some(sid), "SubagentStop") => match db.get_session(sid)?.and_then(|s| s.workspace_id) {
                Some(id) => db.find_workspace(&id)?.map(|w| w.workspace.locator),
                None => None,
            },
            _ => None,
        };
        let mut signal: Option<Signal> = None;
        // The workspace's git directory: where a sync marks its writes and background shells are kept (spec/hooks.md §4).
        let git_dir = || self.here.workspace.as_ref().and_then(|w| find_repo(&w.locator)).map(|r| r.git_dir);
        if matches!(event, "PostToolUse" | "SessionEnd") {
            if let Some(g) = git_dir() {
                crate::background::note(&g, self.p, self.session_id.as_deref());
            }
        }
        let pre_call = std::cell::Cell::new(None);
        let out = db.with_tx(|db| {
            if let Some(sid) = &self.session_id {
                self.touch_session(sid, now)?;
                if CLOSING_EVENTS.contains(&event) {
                    self.close_open_calls(sid, now)?;
                }
                // The end of a turn is a natural break: the digest comes at the session's next delivery.
                if event == "Stop" && self.session_id == self.base_session {
                    mascc_stig_live::signals::turn_ended(db, &mascc_stig_live::live::root_of(db, sid)?)?;
                }
            }
            let raw = db.get_meta(META_RAW_CAPTURE)?.as_deref() == Some("1") || mascc_stig_core::env::env_var("MASCC_DEBUG_CAPTURE").as_deref() == Some("1");
            let mut call_id: Option<i64> = None;
            let mut output: Option<Answer> = None;
            match event {
                "PreToolUse" => {
                    let txn_id = self.open_txn(now)?;
                    let id = db.insert_call_pre(&self.call_pre(txn_id, now, pre_state.as_ref().map(|s| mascc_stig_core::json::stringify(&serde_json::to_value(s).unwrap_or(Value::Null))))?)?;
                    call_id = Some(id);
                    pre_call.set(Some(id));
                    if let (Some(w), Some(policy)) = (&work, &self.policy) {
                        output = self.pre_tool_output(policy, w, txn_id, id, now)?;
                    }
                    // Another session started working in this checkout since this one started: say so once. A steered
                    // Codex session is told its workspace again at its first tool call.
                    let denied = output.as_ref().and_then(|o| o.get("permissionDecision")).and_then(Value::as_str) == Some("deny");
                    if let (Some(_), Some(base), Some(root), false) = (&work, &self.base_session, self.root(), denied) {
                        let note = match (&self.steered, self.agent) {
                            (Some(st), "codex") => steer_reminder(db, base, st, now)?,
                            _ => notice_shared(db, base, root, db.get_session(base)?.and_then(|s| s.started_at), now)?,
                        };
                        if let Some(n) = note {
                            let mut o = output.take().unwrap_or_default();
                            let prev = o.get("additionalContext").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
                            o.insert("hookEventName".into(), json!("PreToolUse"));
                            o.insert("additionalContext".into(), json!(match prev {
                                Some(p) => format!("{n}\n\n{p}"),
                                None => n,
                            }));
                            output = Some(o);
                        }
                    }
                }
                "PostToolUse" | "PostToolUseFailure" | "PermissionDenied" => {
                    let status = match event {
                        "PostToolUse" => "ok",
                        "PermissionDenied" => "denied",
                        _ => "failed",
                    };
                    let post = self.post.as_ref().expect("a Post event has its Post");
                    let existing = &post.existing;
                    let id = match existing {
                        Some((id, _, _)) => *id,
                        None => self.create_call_without_pre(now)?,
                    };
                    call_id = Some(id);
                    let ts_pre = existing.as_ref().and_then(|(_, f, _)| f.ts_pre);
                    let pre_v = &post.pre;
                    let duration: Sql = match self.p.get("duration_ms").and_then(Value::as_f64) {
                        Some(d) if d.fract() == 0.0 && d.abs() < 9e15 => Sql::Integer(d as i64),
                        Some(d) => Sql::Real(d),
                        None => ts_pre.map(|t| Sql::Integer(now - t)).unwrap_or(Sql::Null),
                    };
                    let error = if status == "ok" { None } else { stringify_error(self.p.get("error").filter(|v| !v.is_null()).or_else(|| self.p.get("reason").filter(|v| !v.is_null()))) };
                    db.conn().execute("UPDATE call SET status = ?, ts_post = ?, duration_ms = ?, error = ? WHERE id = ?", params![status, now, duration, error, id])?;
                    let mut at_break = false;
                    if let (Some(policy), false) = (&self.policy, event == "PermissionDenied") {
                        let head_before = existing.as_ref().and_then(|e| e.2.as_deref());
                        signal = self.signal(db, policy, head_before, db.call_txn(id)?, now)?;
                        at_break = signal.is_some() || self.natural_break(policy, head_before);
                    }
                    // A natural break (a commit, passing tests): warnings held for one (the digest) come now.
                    if let Some(w) = &work {
                        w.boundary.set(at_break);
                    }
                    // Pre-image texts (kept only so Post can diff unannotated writes) are transient: drop them now (D8).
                    // So is the list of files that differed from HEAD before a watched command; a pre-state made only to
                    // hold it is dropped whole.
                    if let Some(Value::Object(pre)) = pre_v {
                        if pre.get("texts").is_some_and(js_truthy) || pre.contains_key("dirty") {
                            let mut kept = pre.clone();
                            kept.shift_remove("texts");
                            kept.shift_remove("dirty");
                            let only_files = kept.len() == 1 && kept.get("files").and_then(Value::as_array).is_some_and(Vec::is_empty);
                            let v = (!only_files).then(|| js_json(&Value::Object(kept)));
                            db.conn().execute("UPDATE call SET pre_state_json = ? WHERE id = ?", params![v, id])?;
                        }
                    }
                    if let Some(accesses) = &post.accesses {
                        match &work {
                            None => {
                                mascc_stig_live::txn::see_access_workspaces(db, self.ctx, accesses)?;
                                for a in accesses {
                                    db.insert_access(id, a)?;
                                }
                            }
                            Some(w) => {
                                // The call's accesses are this work's observations; warnings for others are queued, and
                                // its own delivered.
                                w.record(id, accesses, self.policy.as_ref(), &self.here, now, vec![])?;
                                // The work's first read or search in a directory: who else changed files there
                                // (spec/hooks.md "Arrival notes"), for this call's own answer.
                                if let (true, Some(policy), Some(txn)) = (event == "PostToolUse", &self.policy, db.call_txn(id)?) {
                                    let root = mascc_stig_live::live::root_of(db, &w.session)?;
                                    let r = mascc_stig_live::arrival::Reader { session: &w.session, root: &root, txn, workspace_id: &w.workspace.id, dir: w.root() };
                                    mascc_stig_live::arrival::arrive(db, self.ctx, policy, &r, id, accesses, now)?;
                                }
                                // `mascc diff --uncommitted` in a shell call: a dirty read of the work it showed.
                                if event == "PostToolUse" && self.policy.as_ref().is_some_and(|p| p.warn.uncommitted) && self.tool() == Some("Bash") {
                                    if let Some(target) = peek_command_target(&shell_command(self.input()).unwrap_or_default()) {
                                        w.record_shell_peek(id, &target, &self.cwd, now)?;
                                    }
                                }
                                // automation.sync auto: when the target should be brought in, its warnings are delivered
                                // after the sync (outside this transaction). A Claude Code session that sends
                                // PostToolBatch is synced there; advice held for that sync waits.
                                let at_batch = event == "PostToolUse" && self.session_id.as_deref().is_some_and(|s| self.batches(s).unwrap_or(false));
                                if let (true, Some(policy), false) = (event == "PostToolUse", &self.policy, at_batch) {
                                    refresh = self.refresh_for(policy, id, now)?.map(|d| (d, id));
                                }
                                if let (Some(policy), None) = (&self.policy, &refresh) {
                                    let text = self.shown(w.take(policy, Some(id), now, at_batch)?);
                                    if !text.is_empty() {
                                        output = Some(append_context(None, "PostToolUse", &text));
                                    }
                                }
                            }
                        }
                        // A write after `mascc prepare`: the work is active again.
                        if event == "PostToolUse" {
                            if let Some(note) = unprepare_after_write(db, id, now, self.lease_policy.automation.lander)? {
                                output = Some(append_context(output.take(), "PostToolUse", &note));
                            }
                        }
                    }
                    if let (true, Some(command), Some(policy)) = (self.agent == "codex" && event == "PostToolUse" && self.tool() == Some("Bash"), shell_command(self.input()), &self.policy) {
                        let response = self.p.get("tool_response").unwrap_or(&Value::Null);
                        if is_green_command(policy, &command) && shell_outcome(event, response, self.input(), self.agent) == "unknown" {
                            let text = format!("Ran the tests (`{}`); result unknown.", short_text(&command, 80));
                            let prev = output.take().and_then(|o| o.get("additionalContext").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string));
                            let mut o = Answer::new();
                            o.insert("hookEventName".into(), json!("PostToolUse"));
                            o.insert("additionalContext".into(), json!(match prev {
                                Some(p) => format!("{p}\n\n{text}"),
                                None => text,
                            }));
                            output = Some(o);
                        }
                    }
                }
                "PostToolBatch" => {
                    // Every call of the assistant message has ended: the sync point of a Claude Code session, and a delivery.
                    if let Some(sid) = &self.session_id {
                        let key = format!("{META_BATCHES}{sid}");
                        if db.get_meta(&key)?.as_deref() != Some("1") {
                            db.set_meta(&key, Some("1"))?;
                            let n = self.p.get("tool_calls").and_then(Value::as_array).map(|a| json!(a.len())).unwrap_or(Value::Null);
                            self.lifecycle(Some(sid), event, now, &json!({ "tool_calls": n }))?;
                        }
                        call_id = self.last_call_of(sid)?;
                        if let (Some(w), Some(policy), Some(cid)) = (&work, &self.policy, call_id) {
                            refresh = self.refresh_for(policy, cid, now)?.map(|d| (d, cid));
                            if refresh.is_none() {
                                let text = self.shown(w.take(policy, Some(cid), now, false)?);
                                if !text.is_empty() {
                                    output = Some(append_context(None, "PostToolBatch", &text));
                                }
                            }
                        }
                    }
                }
                _ => {
                    let d = self.lifecycle_detail();
                    self.lifecycle(self.session_id.as_deref(), event, now, &d)?;
                    if let (Some(policy), true) = (&self.policy, BOUNDARY_EVENTS.contains(&event)) {
                        signal = self.signal(db, policy, None, None, now)?;
                    }
                    // A prompt delivers what interrupts (a woken session may answer without a tool call); the digest
                    // stays for its tool calls and natural breaks.
                    if let (Some(w), Some(policy), "UserPromptSubmit") = (&work, &self.policy, event) {
                        let o = mascc_stig_live::signals::TakeOptions { interrupt_only: true, ..Default::default() };
                        let text = self.shown(w.take_with(policy, None, now, true, &o)?);
                        if !text.is_empty() {
                            output = Some(append_context(None, "UserPromptSubmit", &text));
                        }
                    }
                }
            }
            // This session's event renews its work's lease (at most once per tenth of the TTL). An expired work
            // becomes active again: the agent is told, at this event or the next one that can carry text.
            let ttl = self.lease_policy.lease_ttl_ms;
            if let (Some(w), Some(sid)) = (&work, &self.session_id) {
                self.resume_held(w, ttl, now)?;
                if let Some((txn, "reactivated")) = w.renew(ttl, now)? {
                    // Only a session that worked in it before it lapsed is told: a session whose first event lands in
                    // another, idle work (a cd into the main checkout, a read of a file there) did not lose anything.
                    if mascc_stig_store::lease::worked_before_expiry(db, txn, sid)? {
                        db.set_meta(&format!("{META_LEASE_NOTE}{sid}"), Some(&format!("{txn}\t{ttl}\t{now}")))?;
                    }
                }
            }
            if raw {
                let json = if mascc_stig_lang::js::utf16_len(raw_text) > MAX_RAW_BYTES {
                    js_json(&json!({ "truncated": true, "head": js_slice(raw_text, MAX_RAW_BYTES) }))
                } else {
                    raw_text.to_string()
                };
                db.insert_raw(&RawPayload {
                    call_id,
                    session_id: self.session_id.clone(),
                    event: event.to_string(),
                    tool_name: self.tool().map(str::to_string),
                    ts: now,
                    json,
                })?;
            }
            // The event in this host's log (spec/distributed.md), in the forwarded-event format: what another host
            // needs to record it as this one did.
            if let Some(ws) = &self.here.workspace {
                let denied = (event == "PreToolUse").then(|| output.as_ref().filter(|o| o.get("permissionDecision").and_then(Value::as_str) == Some("deny"))).flatten();
                let reason = denied.map(|o| o.get("permissionDecisionReason").and_then(Value::as_str).unwrap_or("denied").to_string());
                crate::log::record_hook(
                    db,
                    &crate::log::HookEvent {
                        agent: self.agent,
                        payload: self.p,
                        workspace: ws,
                        head: self.here.head.as_deref(),
                        branch: self.here.branch.as_deref(),
                        pre_state: pre_state.as_ref().map(|s| serde_json::to_value(s).unwrap_or(Value::Null)),
                        accesses: self.post.as_ref().and_then(|p| p.accesses.as_deref()),
                        denied: reason.as_deref(),
                        label: self.label.as_deref(),
                        task: task.as_deref(),
                        call: call_id,
                        ts: now,
                    },
                )?;
            }
            Ok(output)
        })?;
        // A work with no directory: the state its host reported is its content from now on.
        if let (Some(s), Some(ws)) = (self.post.as_ref().and_then(|p| p.state.as_ref()), self.here.workspace.as_ref()) {
            if let Err(e) = mascc_stig_git::hoststate::save(ws, s) {
                log_error(Some(&self.ctx.data_dir), &format!("keeping the state of {}: {e}", ws.id));
            }
        }
        let mut out = out;
        // A call that may write, recorded now (so a sync about to write sees it), starts only after a sync's writes
        // that began before: it waits for them here, and its files before the call are taken again.
        let may_write = event == "PreToolUse" && crate::background::may_write(self.tool());
        if let (Some(id), Some(g)) = (pre_call.get().filter(|_| may_write), may_write.then(git_dir).flatten()) {
            let left = std::time::Duration::from_millis((store_deadline_ms() as f64 - self.started.elapsed_ms()).max(0.0) as u64);
            if crate::background::wait_for_sync(&g, self.tool(), left) {
                if let Some(tool) = self.tool() {
                    let again = self.watch_dirty(tool, input, watch_files(tool, input, capture_pre(tool, input, &xctx), || self.own_writes(), &xctx));
                    if let Some(st) = again {
                        let v = mascc_stig_core::json::stringify(&serde_json::to_value(&st).unwrap_or(Value::Null));
                        self.logged(db.conn().execute("UPDATE call SET pre_state_json = ? WHERE id = ?", params![v, id]).map_err(StoreError::from));
                    }
                }
            }
        }
        if let (Some(policy), Some(sid)) = (&self.policy, &self.session_id) {
            if event == "SessionStart" || event == "SubagentStart" {
                if let Some(Some(a)) = self.logged(self.arrive(policy, sid, now)) {
                    out = Some(a);
                }
            }
        }
        if event == "SessionEnd" && self.p.get("agent_id").is_none_or(|a| !js_truthy(a)) {
            if let Some(base) = &self.base_session {
                self.clean_after_session(base, now);
            }
        }
        // A sync (and the delivery it held back) before the boundary: what a boundary starts reaches the agent as before.
        if let (Some((due, cid)), Some(w), Some(policy)) = (refresh, &work, &self.policy) {
            let name = if event == "PostToolBatch" { "PostToolBatch" } else { "PostToolUse" };
            out = self.refresh_step(policy, w, &due, cid, out, now, name);
        }
        // The boundary: at a turn end, automation.boundaries autonomous commits the work, which can then land. Never in
        // an attached workspace: mascc commits nothing there, and its host lands it.
        if let (Some(sig), Some(policy), false) = (&signal, &self.policy, self.attached()) {
            if let Some(Some(taken)) = self.logged(boundary_step(db, self.ctx, policy, sig, event, work.as_ref(), now)) {
                out = Some(append_context(out, "PostToolUse", &self.shown(taken)));
            }
        }
        // A session or subagent ended (automation.landing on-done): land the committed work of its workspace.
        if let (Some(policy), Some(sid), false) = (&self.policy, &self.session_id, self.attached()) {
            // on-turn: the end of an agent's turn only (its Stop, or its session's end), not a subagent's.
            let turn_only = policy.automation.landing == "on-turn";
            if event == "Stop" || event == "SessionEnd" || (!turn_only && event == "SubagentStop" && self.session_id != self.base_session) {
                let wt = if event == "SubagentStop" { before_wt.as_deref().or(self.root()) } else { self.root() };
                let pol = if wt == self.root() { policy.clone() } else { policy_for(self.ctx, wt).0 };
                on_done_step(db, self.ctx, &pol, wt, sid, now);
            }
        }
        if let Some(sid) = &self.session_id {
            if CONTEXT_EVENTS.contains(&event) {
                out = self.lease_note(sid, out);
            }
        }
        // The outer level: fetch the other branches' news in the background, at most once per interval. Not from an
        // attached workspace: its host's hook calls start no process that outlives them.
        if let (Some(policy), false) = (&self.policy, self.attached()) {
            crate::automation::start_branch_fetch(&self.ctx.data_dir, policy, &self.ctx.cwd());
        }
        Ok(out)
    }

    /// An attached workspace publishes its state (spec/store.md §7.4) once per batch of tool calls, in the hook (its
    /// host's hook calls start no process that outlives them): a call that may have written, in a session that sends
    /// PostToolBatch, only marks the state unpublished, and the batch's PostToolBatch publishes it; without
    /// PostToolBatch (another harness, or the session's first batch) the call publishes. A call of a tool that can't
    /// write publishes nothing. A state left unpublished (a batch cut short) is published at the next event outside a
    /// batch's calls; the end of a turn or session always publishes (an unchanged state costs two git processes).
    fn publish_attached(&self, ws: &mascc_stig_core::Workspace) {
        let Some(a) = mascc_stig_git::attached::of(ws).filter(|a| !a.no_dir) else { return };
        let event = self.event.as_str();
        let batching = || self.session_id.as_deref().is_some_and(|s| self.batches(s).unwrap_or(false));
        let call_event = matches!(event, "PreToolUse" | "PostToolUse" | "PostToolUseFailure" | "PermissionDenied");
        // A host's tool mascc knows nothing of may write whatever its name says.
        let read_only = self.tool().is_some_and(|t| READ_ONLY_TOOLS.contains(&t)) && !self.input().is_some_and(unseen);
        let writes = matches!(event, "PostToolUse" | "PostToolUseFailure") && !read_only;
        let now = if writes {
            let later = batching();
            if later {
                mascc_stig_git::attached::mark_unpublished(&a);
            }
            !later
        } else if TURN_ENDS.contains(&event) {
            true
        } else {
            mascc_stig_git::attached::unpublished(&a) && !(call_event && batching())
        };
        if now {
            crate::workspace::publish(self.ctx, ws, self.policy.as_ref(), true);
        }
    }

    /// Does this session's agent send PostToolBatch (Claude Code with mascc's current hooks)?
    fn batches(&self, sid: &str) -> StoreResult<bool> {
        Ok(self.db.get_meta(&format!("{META_BATCHES}{sid}"))?.as_deref() == Some("1"))
    }

    /// PreToolUse: enforce write leases (deny/ask policies), then deliver queued notices.
    fn pre_tool_output(&self, policy: &Policy, w: &Work, txn_id: Option<i64>, call_id: i64, now: i64) -> StoreResult<Option<Answer>> {
        let who = w.who(txn_id, &self.here)?;
        let mut out = Answer::new();
        out.insert("hookEventName".into(), json!("PreToolUse"));
        let mut denied = false;
        if let Some(tool) = self.tool() {
            let empty = Value::Object(Map::new());
            // Every file this call will write (Edit/Write, Codex apply_patch, parsed shell writes) must be free of other leases.
            let roots = self.ctx.roots();
            let workspace_of = |x: &str| locate(x, &roots).map(|l| l.rel);
            for abs in write_targets(tool, self.input().unwrap_or(&empty), &self.cwd) {
                let Some(loc) = locate(&abs, &roots) else { continue };
                if let Some(lease) = check_lease(self.db, policy, &who, &loc.rel, now, &workspace_of)? {
                    out.insert("permissionDecision".into(), json!(lease.decision));
                    out.insert("permissionDecisionReason".into(), json!(lease.reason));
                    if lease.decision == "deny" {
                        denied = true;
                        self.db.complete_call(call_id, &CallEnd { status: "denied".into(), ts_post: now, duration_ms: Some(0), error: Some(lease.reason.clone()) })?;
                    }
                    break;
                }
            }
        }
        // A denied call's additionalContext may not reach the model: keep notices queued for the next call.
        if !denied {
            let text = self.shown(w.take(policy, Some(call_id), now, true)?);
            if !text.is_empty() {
                out.insert("additionalContext".into(), json!(text));
            }
        }
        Ok((out.contains_key("permissionDecision") || out.contains_key("additionalContext")).then_some(out))
    }

    /// The integration branch of this workspace's work (src/sdk.ts conflictsTarget).
    fn conflicts_target(&self) -> StoreResult<Option<String>> {
        let Some(root) = self.root() else { return Ok(None) };
        let _ = root;
        let recorded = match self.workspace_id() {
            Some(id) => self.db.get_workspace(id)?.and_then(|w| w.target),
            None => None,
        };
        let setup = self.db.get_meta("target")?;
        let configured = self.policy.as_ref().unwrap_or(&self.lease_policy).target.as_deref();
        Ok(mascc_stig_git::target::integration_target(
            &self.ctx.repo,
            &mascc_stig_git::target::TargetHints { recorded: recorded.as_deref(), configured, setup: setup.as_deref(), branch: self.here.branch.as_deref(), ..Default::default() },
        ))
    }

    /// automation.sync auto, at PostToolUse or PostToolBatch: is there a landing on the target to consider for this
    /// work? Only file reads here; the git work runs after the store transaction. Not when the hook has already used
    /// much of its time.
    fn refresh_for(&self, policy: &Policy, call_id: i64, now: i64) -> StoreResult<Option<RefreshTarget>> {
        // An attached workspace is never synced: its host manages its files.
        if self.attached() {
            return Ok(None);
        }
        let db = self.db;
        let Some(root) = self.root() else { return Ok(None) };
        let Some(txn) = db.call_txn(call_id)?.and_then(|t| db.get_txn(t).ok().flatten()).filter(|t| t.status == "open") else { return Ok(None) };
        let session = self.session_id.as_deref();
        // Not syncing at this step: advice that announced the sync says why, and what to run. Only advice held for the
        // sync, or a sync the agent was told would come, has anything to say: without them the target (git) isn't read.
        let to_explain = || -> StoreResult<bool> {
            Ok(!held_promises(db, txn.id)?.is_empty()
                || db
                    .one::<i64>(
                        "SELECT 1 FROM txn_event WHERE txn_id = ? AND kind = 'refresh_skip' AND json_extract(detail_json, '$.advised') = 1
                           AND id > COALESCE((SELECT MAX(id) FROM txn_event WHERE txn_id = ? AND kind = 'refresh'), 0) LIMIT 1",
                        params![txn.id, txn.id],
                    )?
                    .is_some())
        };
        let unkept = |why: &str, again: bool| -> StoreResult<Option<RefreshTarget>> {
            if !to_explain()? {
                return Ok(None);
            }
            if let Some(t) = self.conflicts_target()? {
                explain_unkept(db, &txn, &t, why, session, now, again)?;
            }
            Ok(None)
        };
        let mode = mascc_stig_live::refresh::refresh_mode(policy);
        if mode != mascc_stig_check::refresh::RefreshMode::Auto {
            return if held_promises(db, txn.id)?.is_empty() { Ok(None) } else { unkept(&format!("automation.sync is {} for this agent", mode.as_str()), false) };
        }
        let spent = self.started.elapsed_ms();
        if spent > ms_from_env("MASCC_HOOK_SPENT_MS", HOOK_SPENT_MS) {
            return unkept(&format!("this step's hook had already taken {:.1} s (the machine is busy), too long to merge within its time limit", spent / 1000.0), true);
        }
        // The main checkout is never synced (refresh_blocked's first reasons, which don't depend on the target).
        let checkout = match find_repo(root) {
            None => Some("not a git checkout"),
            Some(r) if mascc_stig_git::git_worktree::link::is_main_checkout(&r) && mascc_stig_git::kinds::here_at(root).is_none() => Some("the main checkout"),
            Some(_) => None,
        };
        if let Some(why) = checkout {
            if !to_explain()? || self.conflicts_target()?.is_none() {
                return Ok(None);
            }
            return unkept(why, false);
        }
        let Some(t) = self.conflicts_target()? else { return Ok(None) };
        let Some(ws) = self.here.workspace.as_ref() else { return Ok(None) };
        if let Some(blocked) = mascc_stig_check::refresh::refresh_blocked(db, mascc_stig_check::refresh::RefreshMode::Auto, ws, Some(&t), session, now).map_err(|e| StoreError::Other(e.to_string()))? {
            return unkept(&blocked, false);
        }
        let due = refresh_due(db, self.ctx, &txn, Some(&t), root)?;
        if due.is_none() {
            answered_by_head(db, &txn, &t, now)?;
        }
        Ok(due)
    }

    /// Bring the target in if it is safe, then deliver this call's warnings, the sync's among them. Never fails: what
    /// an earlier step of the event delivered is in `result`, and a step here that the store refuses (busy) is logged
    /// and left out, so `result` always reaches the agent (spec/hooks.md §5). A merge the store refused to record is
    /// said here, from the sync's own result: the workspace has the target whether or not the store knows.
    #[allow(clippy::too_many_arguments)]
    fn refresh_step(&self, policy: &Policy, w: &Work, due: &RefreshTarget, call_id: i64, result: Option<Answer>, now: i64, event_name: &str) -> Option<Answer> {
        let db = self.db;
        let session = self.session_id.as_deref();
        let Some(ws) = self.here.workspace.as_ref() else { return result };
        let budget = ms_from_env("MASCC_SYNC_BUDGET_MS", REFRESH_BUDGET_MS).min(store_deadline_ms() as f64 - self.started.elapsed_ms());
        let opts = RefreshOptions {
            workspace: ws,
            session,
            call_id: Some(call_id),
            mode: mascc_stig_check::refresh::RefreshMode::Auto,
            automatic: true,
            digest: policy.signals.sync_digest,
            now,
            deadline: mascc_stig_core::clock::wall_ms() + budget.max(0.0) as i64,
            elsewhere: None,
        };
        let mut out = result;
        // The queue as the sync finds it: advice held for a sync that is queued after this (a check that started
        // before the merge, and queues what it found when the merge is made) is not delivered with the sync's message.
        let seen = self.logged(db.one::<i64>("SELECT COALESCE(MAX(id), 0) FROM notification", [])).flatten().unwrap_or(i64::MAX);
        // A merge the store refused to record: the advice it answers is marked so when it is recorded; until then it
        // waits.
        let mut hold = false;
        match sync_work(db, self.ctx, due, &opts) {
            Ok((SyncResult::Skipped { reason, detail, text: None, .. }, _)) => {
                // A skip that said nothing itself: advice that announced the merge says why there was none.
                let why = match reason {
                    SkipReason::Budget => "it could not finish within the time limit of this step (the machine is busy)".to_string(),
                    SkipReason::Failed => format!("a git step failed ({detail})"),
                    _ => detail,
                };
                self.logged(db.with_tx(|db| explain_unkept(db, &due.txn, &due.target, &why, session, now, reason == SkipReason::Budget)));
            }
            Ok((_, Some(u))) => {
                log_error(Some(&self.ctx.data_dir), &format!("{} (the sync merged {} into the workspace; its message is in this answer, and it is recorded at a later event)", u.error, due.target));
                let notice = Notice { severity: &u.severity, message: &u.text, kind: Some("refresh"), head: vec![], extra: vec![] };
                out = Some(append_context(out, event_name, &format_notices(&[notice], 0)));
                hold = true;
                if let Err(e) = u.record.defer(&self.ctx.data_dir, now, Some(call_id), self.started.elapsed_ms().round() as i64) {
                    log_error(Some(&self.ctx.data_dir), &format!("the sync's record could not be kept for later: {e}"));
                }
            }
            Ok(_) => {}
            Err(e) => {
                log_error(Some(&self.ctx.data_dir), &e.to_string()); // a failed sync must not cost the agent its warnings
                let _ = db.with_tx(|db| explain_unkept(db, &due.txn, &due.target, &format!("mascc failed ({e})"), session, now, false));
            }
        }
        // Test only: a check may queue what it found between the sync and this delivery.
        if let Some(r) = find_repo(&ws.locator) {
            mascc_stig_git::git_worktree::sync::pause(&r.git_dir, mascc_stig_git::git_worktree::sync::PauseAt::Delivery, opts.deadline - mascc_stig_core::clock::wall_ms());
        }
        // A refused take marked nothing delivered (its transaction rolled back): those warnings come at a later event.
        let text = self.logged(db.with_tx(|_| w.take_after_sync(policy, Some(call_id), now, seen, hold))).map(|t| self.shown(t)).unwrap_or_default();
        if text.is_empty() {
            return out;
        }
        Some(append_context(out, event_name, &text))
    }

    /// The text of a delivery that goes into this answer; its warnings as data are kept for the answer
    /// (`MASCC_ANSWER=full`).
    fn shown(&self, w: mascc_stig_live::txn::Warnings) -> String {
        self.delivered.borrow_mut().extend(w.data.iter().cloned());
        w.format()
    }

    /// `r`'s value, or None with its error logged: for a step after the event's transaction, whose failure must cost
    /// the agent only what that step would have added.
    fn logged<T>(&self, r: StoreResult<T>) -> Option<T> {
        r.map_err(|e| log_error(Some(&self.ctx.data_dir), &e.to_string())).ok()
    }

    /// Is this event a natural break for the digest (a commit, passing tests), whatever the boundaries policy says?
    fn natural_break(&self, policy: &Policy, head_before: Option<&str>) -> bool {
        let input = SignalInput {
            event: self.event.as_str(),
            agent_kind: self.agent,
            tool_name: self.tool(),
            tool_input: self.input(),
            tool_response: self.p.get("tool_response").unwrap_or(&Value::Null),
            head_before,
            workspace_root: self.root(),
            branch: self.here.branch.as_deref(),
            head: self.here.head.as_deref(),
            session_id: self.session_id.as_deref(),
            is_subagent: false,
            txn_id: None,
        };
        crate::automation::natural_break(policy, &input)
    }

    /// The boundary signal of this event, if any (src/auto.ts detectSignal), recorded inside the event's transaction.
    fn signal(&self, db: &SqliteStore, policy: &Policy, head_before: Option<&str>, call_txn: Option<i64>, now: i64) -> StoreResult<Option<Signal>> {
        let event = self.event.as_str();
        let is_post = event == "PostToolUse" || event == "PostToolUseFailure";
        let first = |keys: [&str; 2]| keys.iter().find_map(|k| s_of(self.p, k).filter(|v| !v.is_empty()));
        let input = SignalInput {
            event,
            agent_kind: self.agent,
            tool_name: if is_post { self.tool() } else { None },
            tool_input: if is_post { self.input() } else { None },
            tool_response: if is_post { self.p.get("tool_response").unwrap_or(&Value::Null) } else { &Value::Null },
            head_before,
            workspace_root: self.root(),
            branch: self.here.branch.as_deref(),
            head: self.here.head.as_deref(),
            session_id: self.session_id.as_deref(),
            is_subagent: !is_post && self.session_id != self.base_session,
            txn_id: call_txn,
        };
        detect_signal(db, policy, &input, first(["agent_type", "agent_id"]), first(["task_subject", "task_id"]), now)
    }

    fn open_txn(&self, now: i64) -> StoreResult<Option<i64>> {
        match &self.here.workspace {
            Some(ws) => self.db.open_txn_for(ws, self.here.branch.as_deref(), self.here.head.as_deref(), now, self.task_key().as_deref()).map(Some),
            None => Ok(None),
        }
    }

    fn input_json(&self) -> Option<String> {
        self.input().filter(|v| js_truthy(v)).map(|v| js_json(&truncate_strings(v, MAX_INPUT_STRING)))
    }

    fn call_pre(&self, txn_id: Option<i64>, now: i64, pre_state_json: Option<String>) -> StoreResult<CallPre> {
        Ok(CallPre {
            call_key: self.call_key(now)?,
            tool_use_id: s_of(self.p, "tool_use_id").map(str::to_string),
            session_id: self.session_id.clone(),
            txn_id,
            tool_name: self.tool().map(str::to_string),
            workspace_id: self.workspace_id().map(str::to_string),
            branch: self.here.branch.clone(),
            head_commit: self.here.head.clone(),
            cwd: Some(self.cwd.clone()),
            ts_pre: now,
            input_json: self.input_json(),
            pre_state_json,
            prompt_id: s_of(self.p, "prompt_id").map(str::to_string),
        })
    }

    /// Post without a matching Pre (hooks installed mid-call, or Pre failed): record what we can.
    fn create_call_without_pre(&self, now: i64) -> StoreResult<i64> {
        let txn_id = self.open_txn(now)?;
        let id = self.db.insert_call_pre(&self.call_pre(txn_id, now, None)?)?;
        self.db.conn().execute("UPDATE call SET ts_pre = NULL WHERE id = ?", [id])?;
        Ok(id)
    }

    /// The key of the call this event begins or continues: its open call's (see [`Hook::open_call`]), else a new key;
    /// with no tool_use_id, a time-suffixed key matched by prefix.
    fn call_key(&self, now: i64) -> StoreResult<String> {
        let Some(id) = s_of(self.p, "tool_use_id").filter(|s| !s.is_empty()) else { return Ok(format!("{}:{now}", self.fallback_prefix())) };
        if let Some(key) = self.open_call(id)? {
            return Ok(key);
        }
        // A new call: its id as key when no call has it, else this session's (spec/hooks.md §2 "A call's id").
        let free = |k: &str| -> StoreResult<bool> { Ok(self.db.one::<i64>("SELECT 1 FROM call WHERE call_key = ?", [k])?.is_none()) };
        if free(id)? {
            return Ok(id.to_string());
        }
        let key = session_key(self.session_id.as_deref().unwrap_or("-"), id);
        let mut n = 1;
        let mut k = key.clone();
        while !free(&k)? {
            n += 1;
            k = format!("{key}::{n}");
        }
        Ok(k)
    }

    /// The open call `id` of this session (spec/hooks.md §2 "A call's id"): its pre seen, its post not yet. A call id
    /// names a call within its session, and only while it is open: a host may number its calls per session (`c-1`,
    /// `c-2`, …) and start again in a resumed session, so another session's call with the same id (of this store, or
    /// applied from another host's log) is never this one, nor is an ended call of this session. Without a session, the
    /// call whose key is the id, pending.
    fn open_call(&self, id: &str) -> StoreResult<Option<String>> {
        match self.session_id.as_deref() {
            Some(sid) => self.db.one::<String>(
                "SELECT call_key FROM call WHERE session_id = ? AND tool_use_id = ? AND status = 'pending' ORDER BY id DESC LIMIT 1",
                params![sid, id],
            ),
            None => self.db.one::<String>("SELECT call_key FROM call WHERE call_key = ? AND status = 'pending'", [id]),
        }
    }

    fn fallback_prefix(&self) -> String {
        let empty = Value::Object(Map::new());
        let input = self.input().filter(|v| !v.is_null()).unwrap_or(&empty);
        let hash = mascc_stig_git::hash::sha1_hex(&mascc_stig_git::hash::stable_json(input));
        format!("nokey:{}:{}:{hash}", self.session_id.as_deref().unwrap_or("-"), self.tool().unwrap_or("-"))
    }

    /// The pending call this Post event ends: (id, the call, its HEAD at Pre).
    fn find_pending(&self) -> StoreResult<Option<(i64, mascc_stig_core::types::FoundCall, Option<String>)>> {
        let db = self.db;
        let key = match s_of(self.p, "tool_use_id").filter(|s| !s.is_empty()) {
            // Its open call; else a late post of this session's call that its turn's end abandoned.
            Some(id) => match self.open_call(id)? {
                Some(k) => Some(k),
                None => db.one::<String>(
                    "SELECT call_key FROM call WHERE session_id IS ? AND tool_use_id = ? AND status = 'abandoned' ORDER BY id DESC LIMIT 1",
                    params![self.session_id, id],
                )?,
            },
            None => {
                let prefix = format!("{}:", self.fallback_prefix());
                db.one::<String>(
                    "SELECT call_key FROM call WHERE substr(call_key, 1, length(?)) = ? AND status = 'pending' ORDER BY ts_pre DESC LIMIT 1",
                    params![prefix, prefix],
                )?
            }
        };
        let Some(key) = key else { return Ok(None) };
        Ok(db.find_call(&key)?.map(|f| (f.id, f.clone(), f.head_commit.clone())))
    }

    /// Before a shell command mascc can't follow: note the workspace's files that differ from HEAD, so Post can tell
    /// which files the command changed that were HEAD's before it (extract::watch_clean). Unchanged when git fails.
    fn watch_dirty(&self, tool: &str, input: &Value, state: Option<PreState>) -> Option<PreState> {
        let Some(root) = self.root().filter(|_| watches(tool, input)) else { return state };
        let Some(dirty) = mascc_stig_git::git::dirty_paths(root) else { return state };
        let mut st = state.unwrap_or_default();
        st.dirty = Some(dirty);
        Some(st)
    }

    /// Files the open transaction of this workspace wrote, as absolute paths: what an unparsed shell command is watched for.
    fn own_writes(&self) -> Vec<String> {
        let (Some(root), Some(id)) = (self.root(), self.workspace_id()) else { return vec![] };
        let Ok(mut st) = self.db.conn().prepare(
            "SELECT DISTINCT r.path FROM access a JOIN call c ON c.id = a.call_id JOIN txn t ON t.id = c.txn_id JOIN resource r ON r.id = a.resource_id
             WHERE t.workspace_id = ? AND t.status = 'open' AND a.mode = 'write' AND r.kind = 'file' AND r.scope = 'repo' AND a.workspace_id = ?",
        ) else {
            return vec![];
        };
        let rows = st.query_map([id, id], |r| r.get::<_, String>(0)).map(|it| it.filter_map(Result::ok).collect::<Vec<_>>()).unwrap_or_default();
        rows.into_iter().map(|p| mascc_stig_lang::js::posix::join(&[root, &p])).collect()
    }

    /// Is HEAD now a commit made on top of `before` (brought::is_commit_of)? Making it leaves the workspace as it was.
    fn is_commit_of(&self, before: Option<&str>) -> bool {
        self.root().is_some_and(|root| crate::brought::is_commit_of(root, before, self.here.head.as_deref()))
    }

    fn touch_session(&self, sid: &str, now: i64) -> StoreResult<()> {
        let before = self.db.get_session(sid)?;
        self.touch_session_row(sid, now)?;
        // A top-level session's first event in its workspace (or its first after a re-attach): the work's queue follows
        // it (mascc_stig_live::takeover). Not for a session mascc superseded: it is the work's other live session again.
        if let (Some(ws), true) = (self.here.workspace.as_ref(), self.session_id == self.base_session && self.event != "SessionEnd") {
            let first = match &before {
                None => true,
                Some(b) => b.workspace_id.as_deref() != Some(ws.id.as_str()) || (b.ended_at.is_some() && b.end_reason.as_deref() == Some(mascc_stig_live::takeover::REATTACHED)),
            };
            if first {
                mascc_stig_live::takeover::take_over(self.db, sid, &ws.id, self.attached(), now)?;
            }
        }
        // The owner the harness names: the top-level session's (its subagents work for the same person).
        if let (Some(o), Some(base)) = (&self.owner, &self.base_session) {
            mascc_stig_store::shared::set_session_owner(self.db, base, o, self.here.workspace.as_ref(), now)?;
        }
        Ok(())
    }

    fn touch_session_row(&self, sid: &str, now: i64) -> StoreResult<()> {
        let db = self.db;
        let p = self.p;
        let event = self.event.as_str();
        let existing = db.get_session(sid)?;
        let ending = event == "SessionEnd" || (event == "SubagentStop" && self.session_id != self.base_session);
        let text = |v: Option<&str>| v.map(|s| Sql::Text(s.to_string())).unwrap_or(Sql::Null);
        let reason_any = p.get("reason").and_then(|r| match r {
            Value::String(s) => Some(Sql::Text(s.clone())),
            Value::Null => None,
            Value::Number(n) => Some(n.as_i64().map(Sql::Integer).unwrap_or_else(|| Sql::Real(n.as_f64().unwrap_or(0.0)))),
            Value::Bool(b) => Some(Sql::Integer(*b as i64)),
            _ => None,
        });
        let mut cols: Vec<(&str, Sql)> = Vec::new();
        // A generic session's harness, as its host names it (spec/hooks.md §12): the latest one it sent.
        if let Some(h) = s_of(p, crate::generic::HARNESS_FIELD).filter(|_| self.agent == crate::generic::KIND) {
            cols.push(("harness", Sql::Text(h.to_string())));
        }
        if existing.is_none() {
            let parent = if self.session_id != self.base_session { self.base_session.as_deref() } else { None };
            cols.push(("parent_id", text(parent)));
            cols.push(("agent_kind", Sql::Text(self.agent.into())));
            cols.push(("model", text(s_of(p, "model"))));
            cols.push(("agent_type", text(s_of(p, "agent_type"))));
            cols.push(("label", text(self.label.as_deref())));
            if let Some(ws) = &self.here.workspace {
                db.see_workspace(ws)?;
            }
            cols.push(("workspace_id", text(self.workspace_id())));
            cols.push(("branch", text(self.here.branch.as_deref())));
            cols.push(("base_commit", text(self.here.head.as_deref())));
            cols.push(("started_at", Sql::Integer(now)));
            cols.push(("last_seen_at", Sql::Integer(now)));
            if ending {
                cols.push(("ended_at", Sql::Integer(now)));
                cols.push(("end_reason", reason_any.unwrap_or(Sql::Null)));
            }
            return db.upsert_session(sid, &cols);
        }
        cols.push(("agent_kind", Sql::Text(self.agent.into())));
        cols.push(("last_seen_at", Sql::Integer(now)));
        if let Some(m) = s_of(p, "model") {
            cols.push(("model", Sql::Text(m.into())));
        }
        // Track the workspace the agent is working in now (CwdChanged, or hooks installed mid-session).
        if let Some(ws) = &self.here.workspace {
            db.see_workspace(ws)?;
            cols.push(("workspace_id", Sql::Text(ws.id.clone())));
        }
        if let Some(b) = &self.here.branch {
            cols.push(("branch", Sql::Text(b.clone())));
        }
        if ending {
            cols.push(("ended_at", Sql::Integer(now)));
            cols.push(("end_reason", text(s_of(p, "reason"))));
        }
        // A session mascc ended for a newer one (a re-attach, a newer session of its attached work) that is heard of
        // again is live again; so is any session that starts again.
        let revived = existing.as_ref().is_some_and(|e| e.ended_at.is_some() && mascc_stig_live::takeover::ended_by_mascc(e.end_reason.as_deref()));
        if event == "SessionStart" || (revived && !ending) {
            cols.retain(|(c, _)| *c != "ended_at" && *c != "end_reason");
            cols.push(("ended_at", Sql::Null));
            cols.push(("end_reason", Sql::Null));
        }
        db.upsert_session(sid, &cols)
    }

    /// Close the session's calls still pending at the end of their batch or turn (they never got a Post event). A
    /// PostToolBatch closes the calls it lists; the end of a top-level session closes its subagents' calls too.
    fn close_open_calls(&self, sid: &str, now: i64) -> StoreResult<()> {
        let db = self.db;
        let event = self.event.as_str();
        let set = "status = 'abandoned', ts_post = ?, duration_ms = CASE WHEN ts_pre IS NULL THEN NULL ELSE ? - ts_pre END, error = ?";
        let error = format!("no result before {event}");
        if event == "PostToolBatch" {
            if let Some(calls) = self.p.get("tool_calls").and_then(Value::as_array) {
                // The generic adapter's call with several paths is one call per path, `<call>#<n>` (crate::generic).
                // A call id names a call of this session (and its subagents) only (Hook::open_call).
                let parts = if self.agent == crate::generic::KIND { format!(" OR substr(tool_use_id, 1, length(?4) + 1) = ?4 || '{}'", crate::generic::PART) } else { String::new() };
                let mut st = db.conn().prepare(&format!(
                    "UPDATE call SET {set} WHERE (tool_use_id = ?4{parts}) AND (session_id = ?5 OR substr(session_id, 1, length(?5) + 1) = ?5 || '/') AND status = 'pending'"
                ))?;
                for id in calls.iter().filter_map(|c| c.get("tool_use_id").and_then(Value::as_str)) {
                    st.execute(params![now, now, error, id, sid])?;
                }
                return Ok(());
            }
        }
        let sub = event == "SessionEnd" && !sid.contains('/');
        let rev = db.current_revision()?;
        if sub {
            db.conn().execute(
                &format!("UPDATE call SET {set} WHERE status = 'pending' AND (session_id = ? OR substr(session_id, 1, length(?) + 1) = ? || '/') AND (rev_pre IS NULL OR rev_pre <= ?)"),
                params![now, now, error, sid, sid, sid, rev],
            )?;
        } else {
            db.conn().execute(&format!("UPDATE call SET {set} WHERE status = 'pending' AND (session_id = ?) AND (rev_pre IS NULL OR rev_pre <= ?)"), params![now, now, error, sid, rev])?;
        }
        Ok(())
    }

    /// The session's latest call in the workspace: what a PostToolBatch delivery is attached to.
    fn last_call_of(&self, sid: &str) -> StoreResult<Option<i64>> {
        let Some(id) = self.workspace_id() else { return Ok(None) };
        self.db.one("SELECT id FROM call WHERE session_id = ? AND workspace_id = ? ORDER BY id DESC LIMIT 1", params![sid, id])
    }

    /// The payload without the fields a lifecycle row doesn't keep, strings cut to 512.
    fn lifecycle_detail(&self) -> Value {
        let mut rest = self.p.as_object().cloned().unwrap_or_default();
        for k in ["session_id", "hook_event_name", "transcript_path", "tool_input", "tool_response"] {
            rest.shift_remove(k);
        }
        truncate_strings(&Value::Object(rest), 512)
    }

    fn lifecycle(&self, sid: Option<&str>, event: &str, now: i64, detail: &Value) -> StoreResult<()> {
        self.db.conn().execute("INSERT INTO lifecycle (session_id, event, ts, detail_json) VALUES (?, ?, ?, ?)", params![sid, event, now, js_json(detail)])?;
        Ok(())
    }

    /// SessionStart, SubagentStart: record a workspace mascc doesn't know yet, and for a top-level session, enter shared
    /// mode or steer it, and tell it about a rejected automatic landing. Outside the store transaction.
    fn arrive(&self, policy: &Policy, sid: &str, now: i64) -> StoreResult<Option<Answer>> {
        let Some(root) = self.root() else { return Ok(None) };
        // An attached directory is its host's: nothing to adopt, no shared mode, no steering.
        if self.attached() {
            return Ok(None);
        }
        if let Err(e) = adopt_workspace(self.ctx, self.db, policy, Path::new(root), Some(sid), now, false) {
            log_error(Some(&self.ctx.data_dir), &e); // recording is a convenience: never fail the session over it
        }
        if self.event != "SessionStart" || self.p.get("agent_id").is_some_and(js_truthy) {
            return Ok(None);
        }
        let mut texts = Vec::new();
        let arrival = on_arrival(self.ctx, self.db, policy, sid, root, now)?;
        if let Some(t) = arrival.text {
            texts.push(t);
        }
        if let Some(r) = self.rejected_landing(arrival.steered.as_deref().unwrap_or(root))? {
            texts.push(r);
        }
        if texts.is_empty() {
            return Ok(None);
        }
        Ok(Some(append_context(None, "SessionStart", &texts.join("\n\n"))))
    }

    /// The last automatic landing of the open work in `workspace_root`, if it was rejected and nothing changed since.
    fn rejected_landing(&self, workspace_root: &str) -> StoreResult<Option<String>> {
        let txn = self.db.open_txn_in(&id_at(workspace_root)).ok().flatten();
        let Some((id, branch)) = txn.map(|t| (t.id, t.branch)) else { return Ok(None) };
        let Some((last, kind, _)) = crate::autoland_event::last_auto(self.db, id, |_| {})? else { return Ok(None) };
        let result = last.get("result").and_then(Value::as_str);
        if kind != "auto" || !(result == Some("rejected") || result == Some("partial")) {
            return Ok(None);
        }
        let Some(repo) = find_repo(workspace_root) else { return Ok(None) };
        if read_head(&repo).commit.as_deref() != last.get("tip").and_then(Value::as_str) || !last.get("tip").is_some_and(Value::is_string) {
            return Ok(None);
        }
        let js = |v: Option<&Value>| v.map(mascc_stig_lang::js::to_js_string).unwrap_or_else(|| "undefined".into());
        let what = if result == Some("partial") {
            let held = last.get("held");
            let one = held.and_then(Value::as_f64) == Some(1.0);
            format!("landed part of it, and held {} commit{} back", js(held), if one { "" } else { "s" })
        } else {
            "the landing check rejected it".to_string()
        };
        let reason = last.get("reason").filter(|r| !r.is_null()).map(mascc_stig_lang::js::to_js_string).unwrap_or_else(|| "see `mascc status`".into());
        let mut lines = vec![format!(
            "[mascc] When the last session in this workspace ended, mascc tried to land its committed work{} into {}, and {what}: {reason}.",
            branch.map(|b| format!(" (branch {b})")).unwrap_or_default(),
            js(last.get("target"))
        )];
        if let Some(Value::Array(fs)) = last.get("findings") {
            lines.extend(fs.iter().map(|f| format!("- {}", mascc_stig_lang::js::to_js_string(f))));
        }
        lines.push("Fix this and commit; mascc tries again when your session ends.".into());
        Ok(Some(lines.join("\n")))
    }

    /// Claude Code sends no WorktreeRemove for the workspaces its WorktreeCreate hook made for subagents: mascc removes
    /// the clean ones when their session ends, each recorded in the lifecycle table, removed or kept, with the reason.
    fn clean_after_session(&self, sid: &str, now: i64) {
        let r = clean_session_workspaces(self.ctx, self.db, sid, now);
        match r {
            Ok(cs) => {
                for c in cs {
                    let d = json!({ "workspace_path": c.path, "branch": c.branch, "removed": c.removed, "reason": c.reason });
                    if let Err(e) = self.db.with_tx(|_| self.lifecycle(Some(sid), "WorkspaceCleanup", now, &d)) {
                        log_error(Some(&self.ctx.data_dir), &e.to_string());
                    }
                }
            }
            Err(e) => log_error(Some(&self.ctx.data_dir), &e),
        }
    }

    /// A held work (`mascc workspace hold`) is resumed by the next event of its sessions that shows its agent working
    /// (not the end of a turn, nor an event that says it waits): spec/store.md §5.2 "Held".
    fn resume_held(&self, w: &Work, ttl: i64, now: i64) -> StoreResult<()> {
        if WAITING_EVENTS.contains(&self.event.as_str()) {
            return Ok(());
        }
        if let Some(t) = w.open()?.pop() {
            mascc_stig_store::lease::resume(self.db, t.id, now, ttl, &json!({ "explicit": false, "event": self.event }))?;
        }
        Ok(())
    }

    /// The note for an agent whose work was idle past its lease and that its event made active again (spec/hooks.md
    /// "After a pause"): held until the work's next call that may write, it names what other works changed meanwhile in
    /// the files this one had read or edited, and nothing at all when they changed none.
    /// Never fails (as [`Hook::refresh_step`]): a store that refuses to clear the note keeps it for a later event.
    fn lease_note(&self, sid: &str, out: Option<Answer>) -> Option<Answer> {
        let key = format!("{META_LEASE_NOTE}{sid}");
        let Some(Some(held)) = self.logged(self.db.get_meta(&key)) else { return out };
        if held.is_empty() {
            return out;
        }
        // At a write only, and not one a lease denied (its context may not reach the model).
        let denied = out.as_ref().is_some_and(|a| a.contains_key("permissionDecision"));
        if self.event != "PreToolUse" || !crate::background::may_write(self.tool()) || denied {
            return out;
        }
        let mut parts = held.split('\t');
        let txn: Option<i64> = parts.next().and_then(|t| t.parse().ok());
        let until: Option<i64> = parts.nth(1).and_then(|t| t.parse().ok());
        let note = match txn {
            Some(t) => self.logged(idle_note(self.db, sid, t, until.unwrap_or(i64::MAX))).flatten(),
            None => None,
        };
        if self.logged(self.db.with_tx(|db| db.set_meta(&key, None))).is_none() {
            return out;
        }
        match note {
            Some(n) => Some(append_context(out, &self.event, &n)),
            None => out,
        }
    }
}

/// One hook event of a clone on a machine without the coordinator, as its forwarding process sent it (spec/grpc.md
/// "The forwarding process"): the harness's payload, and what only the clone's machine could work out.
#[derive(Debug, Clone, Default)]
pub struct Forwarded {
    pub seq: i64,
    pub args: Vec<String>,
    pub input: String,
    pub head: Option<String>,
    pub branch: Option<String>,
    /// PreToolUse: the files before the call (stored as the call's pre-state).
    pub pre_state: Option<PreState>,
    /// PostToolUse: the call's reads, writes and searches.
    pub accesses: Option<Vec<mascc_stig_core::types::AccessRecord>>,
    /// PreToolUse: the clone's hook denied the call for a write lock (the reason it gave).
    pub denied: Option<String>,
    /// PostToolUse, PostToolBatch: the automatic sync the clone's hook made, as the coordinator asked (its news).
    pub sync: Option<ReportedSync>,
    /// The notifications the clone's hook showed the agent at this event.
    pub shown: Vec<i64>,
    /// Another host's log entry: the warnings its hook showed, as every host can find them (crate::log); found in this
    /// store once the event's own warnings are queued.
    pub shown_keys: Vec<Value>,
    /// What they cost (`capture.shownSizes`: `items` [id, characters, tokens], `whole` [characters, tokens]).
    pub shown_sizes: Option<Value>,
    pub label: Option<String>,
    pub task: Option<String>,
    /// When its host recorded it (ms): the time of what it records. None: now (a clone's event, applied as it comes).
    pub at: Option<i64>,
}

/// An automatic sync a clone of another machine made in place (spec/grpc.md "The forwarding process"): the
/// coordinator judged it due (`tip` of `target` for the work at `head`), and the clone's hook merged at its next step.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportedSync {
    pub target: String,
    pub tip: String,
    /// The clone's HEAD before the merge.
    pub head: Option<String>,
    pub outcome: mascc_stig_core::workspace::SyncOutcome,
    /// The clone has uncommitted changes after it (tracked files).
    pub dirty: bool,
}

fn skip_reason(s: &str) -> SkipReason {
    match s {
        "not_clean" => SkipReason::NotClean,
        "in_progress_op" => SkipReason::InProgressOp,
        "budget" => SkipReason::Budget,
        "policy" => SkipReason::Policy,
        "no_change" => SkipReason::NoChange,
        "not_relevant" => SkipReason::NotRelevant,
        _ => SkipReason::Failed,
    }
}

impl ReportedSync {
    /// As the event's capture carries it (`capture.sync`).
    pub fn to_json(&self) -> Value {
        use mascc_stig_core::workspace::SyncOutcome as O;
        let outcome = match &self.outcome {
            O::Merged { from, head, fast_forward, files } => json!({ "merged": { "from": from, "head": head, "fastForward": fast_forward, "files": files } }),
            O::Skipped { reason, files, detail } => json!({ "skipped": { "reason": reason.as_str(), "files": files, "detail": detail } }),
        };
        json!({ "target": self.target, "tip": self.tip, "head": self.head, "outcome": outcome, "dirty": self.dirty })
    }

    pub fn from_json(v: &Value) -> Option<ReportedSync> {
        use mascc_stig_core::workspace::SyncOutcome as O;
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let list = |v: &Value| v.get("files").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        let o = v.get("outcome")?;
        let outcome = if let Some(m) = o.get("merged") {
            O::Merged { from: s(m, "from")?, head: s(m, "head")?, fast_forward: m.get("fastForward").and_then(Value::as_bool).unwrap_or(false), files: list(m) }
        } else {
            let k = o.get("skipped")?;
            O::Skipped { reason: skip_reason(&s(k, "reason").unwrap_or_default()), files: list(k), detail: s(k, "detail").unwrap_or_default() }
        };
        Some(ReportedSync { target: s(v, "target")?, tip: s(v, "tip")?, head: s(v, "head"), outcome, dirty: v.get("dirty").and_then(Value::as_bool).unwrap_or(false) })
    }
}

/// The store's meta key of a clone's sync the coordinator judged due: the clone's hook makes it at its next step.
pub const META_SYNC_ELSEWHERE: &str = "sync-elsewhere:";

/// What applying a forwarded event gives back: its session, and the text its agent should be shown besides warnings
/// (shown by the clone's hook at the session's next event).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub session: Option<String>,
    pub text: Option<String>,
}

/// Apply one forwarded event of the clone `ws` (on another machine) to the coordinator's store: what its hook would
/// record, from what the clone's machine worked out, never reading the clone's directory; and, in the same store
/// transaction, the event's sequence number (so it is applied once). The clone's machine has already answered the
/// agent: warnings are not taken here (the clone's hook shows them from its cache, and the event says which it
/// showed: they are delivered now). Not done for a clone on another machine (spec/grpc.md): write locks (deny/ask),
/// the automatic sync, boundaries' commits and the on-done landing, arrival steering, and removing its workspace.
pub fn apply_forwarded(ctx: &RepoContext, db: &SqliteStore, ws: &mascc_stig_core::Workspace, f: &Forwarded) -> Result<Applied, String> {
    let harness = harness_from_args(&f.args, None);
    let payload = match parse_payload(&f.input) {
        Ok(v @ Value::Object(_)) => v,
        Ok(_) | Err(_) => {
            // Nothing to record, but the event is applied: the next one follows it.
            db.with_tx(|db| match mascc_stig_store::log::applying() {
                Some(e) => mascc_stig_store::log::record_applied(db, &e),
                None => db.set_forward_seq(&ws.id, f.seq),
            })
            .map_err(|e| e.to_string())?;
            return Ok(Applied::default());
        }
    };
    let mut payload = payload;
    // Only replicated calls can carry the internal SDK label.
    let sdk = harness.unknown.as_deref() == Some("sdk") && mascc_stig_store::log::applying().is_some();
    let mut agent = if sdk { "sdk" } else { harness.kind.unwrap_or("claude-code") };
    if !sdk && harness.kind.is_none() {
        agent = agent_from_payload(&payload, agent);
    }
    normalize_payload(&mut payload, agent);
    if harness.kind.is_none() {
        if let Some(sid) = s_of(&payload, "session_id") {
            if db.get_session(sid).map_err(|e| e.to_string())?.is_some_and(|s| s.agent_kind == "codex") {
                agent = "codex";
            }
        }
    }
    let started = Started::now();
    let h = Hook::forwarded(db, ctx, &payload, agent, ws, f, &started);
    mascc_stig_live::symbols::set_ready(h.others_open());
    mascc_stig_store::inject_busy(false);
    let out = h.handle_forwarded(f);
    mascc_stig_store::inject_busy(false);
    mascc_stig_live::symbols::set_ready(true);
    let out = out.map_err(|e| e.to_string())?;
    Ok(Applied { session: h.session_id.clone(), text: out.and_then(|a| a.get("additionalContext").and_then(Value::as_str).map(str::to_string)).filter(|t| !t.is_empty()) })
}

impl<'a> Hook<'a> {
    /// A forwarded event of the clone `ws`: where it is comes from the event (its HEAD and branch), not from a directory.
    fn forwarded(db: &'a SqliteStore, ctx: &'a RepoContext, p: &'a Value, agent: &'static str, ws: &mascc_stig_core::Workspace, f: &Forwarded, started: &'a Started) -> Hook<'a> {
        let event = s_of(p, "hook_event_name").unwrap_or("unknown").to_string();
        let base_session = s_of(p, "session_id").filter(|s| !s.is_empty()).map(str::to_string);
        let session_id = match (&base_session, s_of(p, "agent_id").filter(|s| !s.is_empty())) {
            (Some(b), Some(a)) => Some(format!("{b}/{a}")),
            (b, _) => b.clone(),
        };
        let cwd = s_of(p, "cwd").map(str::to_string).unwrap_or_else(|| ws.locator.clone());
        let here = Where { workspace: Some(ws.clone()), branch: f.branch.clone(), head: f.head.clone() };
        // The coordinator's policy (its checkout's committed policy and the local one): the clone's files are not read.
        let (lease_policy, policy_error) = policy_for(ctx, Some(&ctx.cwd()));
        let uses_policy = ["PreToolUse", "PostToolUse", "PostToolBatch"].contains(&event.as_str()) || BOUNDARY_EVENTS.contains(&event.as_str()) || SESSION_EVENTS.contains(&event.as_str());
        let policy = uses_policy.then(|| lease_policy.clone());
        let mut h = Hook {
            db,
            ctx,
            p,
            agent,
            event,
            base_session,
            session_id,
            cwd,
            here,
            steered: None,
            policy,
            lease_policy,
            policy_error,
            started,
            post: None,
            label: f.label.clone(),
            task: f.task.clone(),
            owner: None, // a clone of another machine forwards no owner yet
            host_data: false,
            delivered: Default::default(),
            dirless: None,
        };
        if ["PostToolUse", "PostToolUseFailure", "PermissionDenied"].contains(&h.event.as_str()) {
            let existing = h.find_pending().ok().flatten();
            let pre = existing.as_ref().and_then(|(_, c, _)| c.pre_state_json.as_deref()).and_then(|t| serde_json::from_str::<Value>(t).ok()).filter(|v| !v.is_null());
            let accesses = if h.event == "PostToolUse" && h.tool().is_some() { Some(f.accesses.clone().unwrap_or_default()) } else { None };
            h.post = Some(Post { existing, pre, accesses, state: None });
        }
        h
    }

    /// [`Hook::handle`] for a forwarded event (see [`apply_forwarded`]).
    fn handle_forwarded(&self, f: &Forwarded) -> StoreResult<Option<Answer>> {
        let db = self.db;
        let now = f.at.unwrap_or_else(mascc_stig_core::clock::now_ms);
        // Another host's log entry: what its host decided for its work comes in its log, not decided here.
        let from_log = mascc_stig_store::log::applying().is_some();
        let event = self.event.as_str();
        if let Some(e) = &self.policy_error {
            log_error(Some(&self.ctx.data_dir), e);
        }
        // Another host's work with no directory: the state its host reported is its content here too (before the
        // event's analyses read it; applying the entry again keeps the same state).
        self.keep_reported_state(db, now);
        let work: Option<Work> = match (&self.session_id, &self.here.workspace) {
            (Some(sid), Some(ws)) => Some(Work::attach(db, self.ctx, ws, sid, self.task_key().as_deref())),
            _ => None,
        };
        if let Err(e) = mascc_stig_store::lease::expire_leases(db, now) {
            log_error(Some(&self.ctx.data_dir), &e.to_string());
        }
        // Syncs whose record the store refused: recorded before anything reads them (their message is news).
        self.logged(record_deferred(db, &self.ctx.data_dir));
        let ws_id = self.workspace_id().unwrap_or_default().to_string();
        let out = db.with_tx(|db| {
            if let Some(sid) = &self.session_id {
                self.touch_session(sid, now)?;
                if CLOSING_EVENTS.contains(&event) {
                    self.close_open_calls(sid, now)?;
                }
            }
            let mut call_id: Option<i64> = None;
            let mut output: Option<Answer> = None;
            match event {
                "PreToolUse" => {
                    let txn_id = self.open_txn(now)?;
                    let pre = f.pre_state.as_ref().map(|s| mascc_stig_core::json::stringify(&serde_json::to_value(s).unwrap_or(Value::Null)));
                    let id = db.insert_call_pre(&self.call_pre(txn_id, now, pre)?)?;
                    if let Some(reason) = &f.denied {
                        db.complete_call(id, &CallEnd { status: "denied".into(), ts_post: now, duration_ms: Some(0), error: Some(reason.clone()) })?;
                    }
                    call_id = Some(id);
                }
                "PostToolUse" | "PostToolUseFailure" | "PermissionDenied" => {
                    let status = match event {
                        "PostToolUse" => "ok",
                        "PermissionDenied" => "denied",
                        _ => "failed",
                    };
                    let post = self.post.as_ref().expect("a Post event has its Post");
                    let id = match &post.existing {
                        Some((id, _, _)) => *id,
                        None => self.create_call_without_pre(now)?,
                    };
                    call_id = Some(id);
                    let ts_pre = post.existing.as_ref().and_then(|(_, c, _)| c.ts_pre);
                    let duration: Sql = match self.p.get("duration_ms").and_then(Value::as_f64) {
                        Some(d) if d.fract() == 0.0 && d.abs() < 9e15 => Sql::Integer(d as i64),
                        Some(d) => Sql::Real(d),
                        None => ts_pre.map(|t| Sql::Integer(now - t)).unwrap_or(Sql::Null),
                    };
                    let error = if status == "ok" { None } else { stringify_error(self.p.get("error").filter(|v| !v.is_null()).or_else(|| self.p.get("reason").filter(|v| !v.is_null()))) };
                    db.conn().execute("UPDATE call SET status = ?, ts_post = ?, duration_ms = ?, error = ? WHERE id = ?", params![status, now, duration, error, id])?;
                    if let Some(accesses) = &post.accesses {
                        match &work {
                            None => {
                                for a in accesses {
                                    db.insert_access(id, a)?;
                                }
                            }
                            Some(w) => w.record(id, accesses, self.policy.as_ref(), &self.here, now, vec![])?,
                        }
                        if event == "PostToolUse" {
                            if let Some(note) = unprepare_after_write(db, id, now, self.lease_policy.automation.lander)? {
                                output = Some(append_context(output.take(), "PostToolUse", &note));
                            }
                        }
                    }
                }
                "PostToolBatch" => {
                    if let Some(sid) = &self.session_id {
                        let key = format!("{META_BATCHES}{sid}");
                        if db.get_meta(&key)?.as_deref() != Some("1") {
                            db.set_meta(&key, Some("1"))?;
                            let n = self.p.get("tool_calls").and_then(Value::as_array).map(|a| json!(a.len())).unwrap_or(Value::Null);
                            self.lifecycle(Some(sid), event, now, &json!({ "tool_calls": n }))?;
                        }
                        call_id = self.last_call_of(sid)?;
                    }
                }
                _ => {
                    let d = self.lifecycle_detail();
                    self.lifecycle(self.session_id.as_deref(), event, now, &d)?;
                }
            }
            let ttl = self.lease_policy.lease_ttl_ms;
            if let (Some(w), Some(sid)) = (&work, &self.session_id) {
                self.resume_held(w, ttl, now)?;
                if let Some((txn, "reactivated")) = w.renew(ttl, now)? {
                    if mascc_stig_store::lease::worked_before_expiry(db, txn, sid)? {
                        db.set_meta(&format!("{META_LEASE_NOTE}{sid}"), Some(&format!("{txn}\t{ttl}\t{now}")))?;
                    }
                }
            }
            // What the clone's hook showed at this event is delivered with it, before anything that follows it.
            if let (Some(w), Some(policy)) = (&work, &self.policy) {
                let found;
                let shown = if f.shown_keys.is_empty() {
                    &f.shown
                } else {
                    found = crate::log::shown_here(db, &f.shown_keys)?;
                    &found
                };
                w.shown(policy, shown, call_id, now)?;
                if let Some(s) = &f.shown_sizes {
                    let pair = |v: &Value, i: usize| v.get(i).and_then(Value::as_i64).unwrap_or(0);
                    let items: Vec<(i64, (i64, i64))> = s
                        .get("items")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|x| Some((x.get(0)?.as_i64()?, (pair(x, 1), pair(x, 2)))))
                        .filter(|(id, _)| f.shown.contains(id))
                        .collect();
                    let whole = s.get("whole").map(|w| (pair(w, 0), pair(w, 1)));
                    mascc_stig_live::signals::record_delivered(db, &items, whole)?;
                }
            }
            if !from_log {
                db.set_forward_seq(&ws_id, f.seq)?;
            }
            if let Some(ws) = &self.here.workspace {
                crate::log::record_hook(
                    db,
                    &crate::log::HookEvent {
                        agent: self.agent,
                        payload: self.p,
                        workspace: ws,
                        head: f.head.as_deref(),
                        branch: f.branch.as_deref(),
                        pre_state: f.pre_state.as_ref().map(|s| serde_json::to_value(s).unwrap_or(Value::Null)),
                        accesses: self.post.as_ref().and_then(|p| p.accesses.as_deref()),
                        denied: f.denied.as_deref(),
                        label: f.label.as_deref(),
                        task: f.task.as_deref(),
                        call: call_id,
                        ts: now,
                    },
                )?;
            }
            Ok((output, call_id))
        })?;
        // Kept again now that the event is recorded: a post with no pre opened the work (and its base) only now.
        self.keep_reported_state(db, now);
        let (mut out, call_id) = out;
        // What the clone's machine does for its work, decided here: the automatic sync (judged now, made by the clone's
        // hook at its next step) and the on-done landing (the runner lands from the published state).
        if let (Some(policy), Some(sid), Some(ws), false) = (&self.policy, &self.session_id, &self.here.workspace, from_log) {
            if event == "PostToolUse" || event == "PostToolBatch" {
                if let Err(e) = self.sync_elsewhere(policy, ws, f, call_id, now) {
                    log_error(Some(&self.ctx.data_dir), &e.to_string());
                }
            }
            let turn_only = policy.automation.landing == "on-turn";
            if event == "Stop" || event == "SessionEnd" || (!turn_only && event == "SubagentStop" && self.session_id != self.base_session) {
                crate::automation::on_done_elsewhere_step(db, self.ctx, policy, ws, self.here.branch.as_deref(), sid, now);
            }
        }
        if let Some(sid) = &self.session_id {
            if CONTEXT_EVENTS.contains(&event) {
                out = self.lease_note(sid, out);
            }
        }
        Ok(out)
    }
}

impl Hook<'_> {
    /// automation.sync auto for a clone of another machine, at a forwarded PostToolUse or PostToolBatch: record the
    /// merge its hook made, or judge (from its published state) whether one is due now; a due merge is left in the
    /// store for the clone's news ([`META_SYNC_ELSEWHERE`]).
    fn sync_elsewhere(&self, policy: &Policy, ws: &mascc_stig_core::Workspace, f: &Forwarded, call_id: Option<i64>, now: i64) -> StoreResult<()> {
        use mascc_stig_live::refresh::{refresh_due_at, Elsewhere, MERGE_ELSEWHERE};
        let db = self.db;
        let key = format!("{META_SYNC_ELSEWHERE}{}", ws.id);
        let clear = || db.with_tx(|db| db.set_meta(&key, None));
        let txn = match call_id {
            Some(cid) => db.call_txn(cid)?.and_then(|t| db.get_txn(t).ok().flatten()).filter(|t| t.status == "open"),
            None => None,
        };
        let Some(txn) = txn else { return clear() };
        if mascc_stig_live::refresh::refresh_mode(policy) != mascc_stig_check::refresh::RefreshMode::Auto {
            return clear();
        }
        // The sync is judged by symbols, as the hook on this machine does when one may be due (loads_parsers): without
        // them, a landing that added calls of code this work changes was judged not relevant whenever no other work
        // was open, and never judged again (the bench's feature-first case in sandboxes).
        mascc_stig_live::symbols::set_ready(true);
        let session = self.session_id.as_deref();
        let deadline = mascc_stig_core::clock::wall_ms() + ms_from_env("MASCC_SYNC_BUDGET_MS", REFRESH_BUDGET_MS).max(1000.0) as i64;
        let opts = |elsewhere| RefreshOptions { workspace: ws, session, call_id, mode: mascc_stig_check::refresh::RefreshMode::Auto, automatic: true, digest: policy.signals.sync_digest, now, deadline, elsewhere: Some(elsewhere) };
        if let Some(rep) = &f.sync {
            let due = RefreshTarget { txn, target: rep.target.clone(), tip: rep.tip.clone(), head: rep.head.clone() };
            // The clone's hook made the merge: a store that refuses its record (busy) must not lose it. The record
            // (the message for the clone's agent among it) is kept, and recorded at a later event.
            let (r, unqueued) = sync_work(db, self.ctx, &due, &opts(Elsewhere::Merged { outcome: rep.outcome.clone(), dirty: rep.dirty }))?;
            if let Some(u) = unqueued {
                let why = match u.record.keep(&self.ctx.data_dir) {
                    Ok(()) => "its record and its message are kept, and recorded at a later event".to_string(),
                    Err(e) => format!("its record could not be kept for later: {e}"),
                };
                log_error(Some(&self.ctx.data_dir), &format!("{} (the clone's hook merged {} into it; {why})", u.error, due.target));
            }
            // Another call of the clone was running: recorded, and still due (the clone's hook tries again at its
            // next step, as on this machine). Every other outcome is final.
            let again = matches!(rep.outcome, mascc_stig_core::workspace::SyncOutcome::Skipped { reason: SkipReason::InProgressOp, .. })
                && matches!(r, SyncResult::Skipped { reason: SkipReason::InProgressOp, .. });
            return if again { Ok(()) } else { clear() };
        }
        let Some(t) = self.conflicts_target()? else { return clear() };
        if mascc_stig_check::refresh::refresh_blocked(db, mascc_stig_check::refresh::RefreshMode::Auto, ws, Some(&t), session, now).map_err(|e| StoreError::Other(e.to_string()))?.is_some() {
            return clear();
        }
        let Some(due) = refresh_due_at(db, self.ctx, &txn, Some(&t), f.head.clone())? else {
            answered_by_head(db, &txn, &t, now)?;
            return clear();
        };
        match refresh_work(db, self.ctx, &due, &opts(Elsewhere::Judge))? {
            SyncResult::Skipped { reason: SkipReason::InProgressOp, detail, .. } if detail == MERGE_ELSEWHERE => {
                let v = json!({ "txn": due.txn.id, "target": due.target, "tip": due.tip, "head": due.head, "session": session });
                db.with_tx(|db| db.set_meta(&key, Some(&v.to_string())))
            }
            _ => clear(),
        }
    }
}

fn stringify_error(e: Option<&Value>) -> Option<String> {
    let s = match e? {
        Value::String(s) => s.clone(),
        v => js_json(v),
    };
    if mascc_stig_lang::js::utf16_len(&s) > MAX_INPUT_STRING {
        Some(format!("{}…", js_slice(&s, MAX_INPUT_STRING)))
    } else {
        Some(s)
    }
}

/// Claude Code's WorktreeCreate / WorktreeRemove (`mascc setup --workspaces`): these *replace* Claude Code's own workspace
/// handling, so they can't be a silent no-op. WorktreeCreate prints the new workspace's path as its last line; a
/// non-zero exit fails the creation (or removal). Where mascc isn't enabled, the workspace is still created (on a new
/// branch at HEAD's branch), just not recorded.
fn workspace_hook(ctx: Option<&RepoContext>, p: &Value, event: &str) -> i32 {
    let r = (|| -> Result<(), String> {
        let Some(ctx) = ctx else {
            let cwd = match p.get("cwd") {
                Some(v) => mascc_stig_lang::js::to_js_string(v),
                None => "undefined".into(),
            };
            return Err(format!("not inside a git repository: {cwd}"));
        };
        let enabled = ctx.is_enabled();
        let db = if enabled { Some(SqliteStore::open(&ctx.db_path, StoreOptions::default()).map_err(|e| e.to_string())?) } else { None };
        let at = s_of(p, "cwd").map(str::to_string).unwrap_or_else(|| ctx.repo.workspace_root.to_string_lossy().into_owned());
        let here = locate(&at, &ctx.workspaces).map(|l| l.workspace_root.to_string_lossy().into_owned());
        let policy = if enabled {
            let (pol, err) = policy_for(ctx, here.as_deref());
            if let Some(e) = err {
                log_error(Some(&ctx.data_dir), &e);
            }
            pol
        } else {
            default_policy()
        };
        let session = s_of(p, "session_id").filter(|s| !s.is_empty()).map(|s| match s_of(p, "agent_id").filter(|a| !a.is_empty()) {
            Some(a) => format!("{s}/{a}"),
            None => s.to_string(),
        });
        let now = mascc_stig_core::clock::now_ms();
        let lifecycle = |db: &SqliteStore, ev: &str, d: Map<String, Value>| -> Result<(), String> {
            db.conn()
                .execute("INSERT INTO lifecycle (session_id, event, ts, detail_json) VALUES (?, ?, ?, ?)", params![session, ev, now, js_json(&Value::Object(d))])
                .map(|_| ())
                .map_err(|e| e.to_string())
        };
        let mut d = Map::new();
        if let Some(c) = p.get("cwd") {
            d.insert("cwd".into(), c.clone());
        }
        if event == "WorktreeRemove" {
            let Some(wp) = s_of(p, "worktree_path") else { return Err("WorktreeRemove without worktree_path".into()) };
            let r = remove_workspace(ctx, db.as_ref(), Path::new(wp), now)?;
            if let Some(db) = &db {
                d.insert("workspace_path".into(), json!(r.path));
                d.insert("removed".into(), json!(r.removed));
                d.insert("branch_deleted".into(), json!(r.branch_deleted));
                d.insert("branch_kept".into(), json!(r.branch_kept));
                lifecycle(db, "WorktreeRemove", d)?;
            }
            return Ok(());
        }
        let head_branch = if enabled { None } else { read_head(&ctx.repo).branch };
        let task = env_nonempty("MASCC_TASK");
        let o = NewWorkspace {
            name: s_of(p, "name"),
            task: task.as_deref(),
            session_id: session.as_deref(),
            origin: "claude-code",
            now,
            target: head_branch.as_deref(),
            dir: None,
        };
        let created = create_workspace(ctx, db.as_ref(), &policy, &o)?;
        if let Some(db) = &db {
            if let Some(n) = p.get("name") {
                d.insert("name".into(), n.clone());
            }
            d.insert("workspace_path".into(), json!(created.path));
            d.insert("branch".into(), json!(created.branch));
            d.insert("base".into(), json!(created.base));
            d.insert("target".into(), json!(created.target));
            lifecycle(db, "WorktreeCreate", d)?;
        }
        println!("{}", created.path);
        Ok(())
    })();
    match r {
        Ok(()) => 0,
        Err(m) => {
            if let Some(c) = ctx.filter(|c| c.is_enabled()) {
                log_error(Some(&c.data_dir), &m);
            }
            eprintln!("mascc: {event}: {m}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_from_env() {
        assert_eq!(ms_from_env("MASCC_TEST_UNSET_BUDGET", 4000.0), 4000.0);
        assert_eq!(HOOK_STORE_DEADLINE_MS, 8000);
    }

    #[test]
    fn payloads_as_json_parse_reads_them() {
        assert_eq!(parse_payload(r#"{"a":"x"}"#).unwrap(), json!({ "a": "x" }));
        // A lone surrogate (JSON.parse takes it) reads as U+FFFD; a pair is the character it encodes.
        assert_eq!(parse_payload(r#"{"a":"x\ud800y"}"#).unwrap(), json!({ "a": "x\u{fffd}y" }));
        assert_eq!(parse_payload(r#"{"a":"\udc00","b":"\ud83d\ude00"}"#).unwrap(), json!({ "a": "\u{fffd}", "b": "😀" }));
        // An escaped backslash before `u` is not an escape.
        assert_eq!(parse_payload(r#"{"a":"\\ud800"}"#).unwrap(), json!({ "a": "\\ud800" }));
        assert!(parse_payload("{not json").is_err());
        assert_eq!(parse_payload("[1]").unwrap(), json!([1]));
    }

    #[test]
    fn non_objects_spread_as_javascript_spreads_them() {
        assert_eq!(Value::Object(spread(&json!("xy"))), json!({ "0": "x", "1": "y" }));
        assert_eq!(Value::Object(spread(&json!([true, { "a": 1 }]))), json!({ "0": true, "1": { "a": 1 } }));
        assert_eq!(Value::Object(spread(&json!("😀"))), json!({ "0": "\u{fffd}", "1": "\u{fffd}" }));
        assert!(spread(&json!(5)).is_empty());
    }

    #[test]
    fn errors_are_cut() {
        assert_eq!(stringify_error(Some(&json!("boom"))).unwrap(), "boom");
        assert_eq!(stringify_error(Some(&json!({ "a": 1 }))).unwrap(), "{\"a\":1}");
        assert_eq!(stringify_error(Some(&json!("x".repeat(5000)))).unwrap(), format!("{}…", "x".repeat(4096)));
        assert!(stringify_error(None).is_none());
    }
}
