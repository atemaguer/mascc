//! A clone on a machine without the coordinator (`mascc workspace join`; spec/grpc.md "The forwarding process",
//! spec/hooks.md §9).
//!
//! **The hook** never waits for the network. It works out what only this machine can (the
//! files before a call, the reads, writes and searches after it), writes the event to the clone's local queue with the
//! next sequence number, answers the agent from the local cache of news, and asks the clone's background process to
//! publish and to forward. Its state is in the clone's git directory (`<git dir>/mascc-remote/`).
//!
//! **The forwarding process** (the clone's background process, `mascc workspace publish --background`): it publishes
//! the clone's state (its work-in-progress ref on the shared remote), sends the queued events to the coordinator in
//! order (`Forward`; at least once: the coordinator applies each sequence number once), keeps the news cache (the
//! coordinator's `News`, asked again whenever its `Watch` says a warning was queued or a landing happened), and
//! fetches the target after a landing. While the coordinator does not answer, events wait in the queue and the hook
//! answers from the cache as it was, telling the agent once that news may be missing.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mascc_stig_core::types::PreState;
use mascc_stig_git::git_worktree::inflight;
use mascc_stig_git::clone::background::{self as bg, Flock, Job};
use mascc_stig_git::clone::joined::Joined;
use mascc_stig_git::gitinfo::{find_repo, read_head};
use mascc_stig_lang::extract::{capture_accesses, capture_pre, rewrites_from_git, unseen, watch_clean, watch_files, watches, ExtractCtx};
use mascc_proto::v1 as pb;
use serde_json::{json, Map, Value};

use crate::payload::{adapt_output, append_context, answer_text, Answer};
use crate::serve::HookOutput;

/// Events whose answer can carry text for the agent.
const CONTEXT_EVENTS: &[&str] = &["PreToolUse", "PostToolUse", "PostToolBatch", "UserPromptSubmit", "SessionStart"];
/// Events after which the clone publishes its state.
const PUBLISH_EVENTS: &[&str] = &["PostToolUse", "PostToolUseFailure", "PostToolBatch", "Stop", "SubagentStop", "SessionEnd"];
/// Events that end a turn or a session: the state is published before they are sent, whatever the interval.
const CLOSING_EVENTS: &[&str] = &["Stop", "SubagentStop", "SessionEnd"];
/// How many events one `Forward` call carries at most.
const BATCH: usize = 200;

/// The clone's local state for its coordinator on another machine: `<git dir>/mascc-remote/`.
#[derive(Debug, Clone)]
pub struct Dir(PathBuf);

impl Dir {
    pub fn of(j: &Joined) -> Dir {
        Dir(j.git_dir.join("mascc-remote"))
    }
    fn queue(&self) -> PathBuf {
        self.0.join("queue")
    }
    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    fn event_file(&self, seq: i64) -> PathBuf {
        self.queue().join(format!("{seq:012}.json"))
    }
    /// The highest sequence number the coordinator said it applied.
    pub fn acked(&self) -> i64 {
        read_i64(&self.file("acked"))
    }
    /// The highest sequence number given to an event.
    pub fn last_seq(&self) -> i64 {
        read_i64(&self.file("seq"))
    }
    /// The events waiting to be sent (above the acknowledged one), in order.
    pub fn pending(&self) -> Vec<(i64, PathBuf)> {
        let acked = self.acked();
        let mut out: Vec<(i64, PathBuf)> = fs::read_dir(self.queue())
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let seq = name.strip_suffix(".json")?.parse::<i64>().ok()?;
                        Some((seq, e.path()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.retain(|(s, _)| *s > acked);
        out.sort_by_key(|(s, _)| *s);
        out
    }
}

fn read_i64(p: &Path) -> i64 {
    fs::read_to_string(p).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0)
}

fn write_atomic(p: &Path, text: &str) -> std::io::Result<()> {
    let tmp = p.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, p)
}

/// Make the state directory, only inside a git directory that is there: a process that outlives its clone (the clone
/// was removed or moved) must not make it again.
fn ensure_dir(d: &Dir) -> bool {
    d.0.parent().is_some_and(Path::is_dir) && fs::create_dir_all(&d.0).is_ok()
}

fn lock(d: &Dir, name: &str) -> Option<Flock> {
    if !ensure_dir(d) {
        return None;
    }
    // The queue and the cache are held for a moment; a turn to forward lasts a `Forward` call, which a busy coordinator
    // may take long to answer (a command that sends everything waits for it).
    let wait = if name == "forward.lock" { Duration::from_secs(60) } else { Duration::from_secs(5) };
    Flock::take(&d.file(name), wait)
}

// ---------------------------------------------------------------- the hook

fn s_of<'a>(p: &'a Value, k: &str) -> Option<&'a str> {
    p.get(k).and_then(Value::as_str)
}

/// The key a Pre event's state is kept under until its Post (the tool use id; else the session, tool and input).
fn call_key(p: &Value) -> String {
    match s_of(p, "tool_use_id").filter(|s| !s.is_empty()) {
        Some(id) => id.to_string(),
        None => {
            let input = p.get("tool_input").cloned().unwrap_or(Value::Null);
            format!("nokey:{}:{}:{}", s_of(p, "session_id").unwrap_or("-"), s_of(p, "tool_name").unwrap_or("-"), mascc_stig_git::hash::sha1_hex(&mascc_stig_git::hash::stable_json(&input)))
        }
    }
}

fn pre_file(d: &Dir, key: &str) -> PathBuf {
    d.file("pre").join(format!("{}.json", mascc_stig_core::home::sha1_hex(key.as_bytes())))
}

/// The files the clone's work wrote (absolute), as the hook recorded them: what a shell command it can't follow is
/// watched for.
fn own_writes(d: &Dir) -> Vec<String> {
    fs::read_to_string(d.file("written")).map(|t| t.lines().filter(|l| !l.is_empty()).map(str::to_string).collect()).unwrap_or_default()
}

fn note_writes(d: &Dir, root: &str, accesses: &[mascc_stig_core::types::AccessRecord]) {
    let mut known: BTreeSet<String> = own_writes(d).into_iter().collect();
    let before = known.len();
    for a in accesses.iter().filter(|a| a.mode == mascc_stig_core::types::AccessMode::Write) {
        if let Some(r) = a.resource.as_ref().filter(|r| r.kind == "file" && r.scope == "repo") {
            known.insert(format!("{}/{}", root.trim_end_matches('/'), r.path));
        }
    }
    if known.len() != before {
        let _ = write_atomic(&d.file("written"), &(known.into_iter().collect::<Vec<_>>().join("\n") + "\n"));
    }
}

/// The capture of an event: what only this machine can work out (spec/grpc.md, `ForwardedEvent.capture`).
fn capture(d: &Dir, j: &Joined, event: &str, p: &Value, head: Option<&str>) -> Value {
    let root = j.root.to_string_lossy().into_owned();
    let cwd = s_of(p, "cwd").map(str::to_string).unwrap_or_else(|| root.clone());
    let xctx = ExtractCtx { cwd, workspaces: vec![root.clone()], ids: [(root.clone(), j.workspace.id.clone())].into_iter().collect() };
    let Some(tool) = s_of(p, "tool_name") else { return Value::Null };
    let empty = Value::Object(Map::new());
    let input = p.get("tool_input").unwrap_or(&empty);
    let key = call_key(p);
    match event {
        "PreToolUse" => {
            let mut state = watch_files(tool, input, capture_pre(tool, input, &xctx), || own_writes(d), &xctx);
            if watches(tool, input) {
                if let Some(dirty) = mascc_stig_git::git::dirty_paths(&root) {
                    let mut st = state.unwrap_or_default();
                    st.dirty = Some(dirty);
                    state = Some(st);
                }
            }
            let Some(st) = state else { return Value::Null };
            if ensure_dir(d) {
                let _ = fs::create_dir_all(d.file("pre"));
            }
            let kept = json!({ "head": head, "state": st, "session": session_of(p), "tool": tool });
            let _ = write_atomic(&pre_file(d, &key), &kept.to_string());
            // The coordinator keeps the call's pre-state without its transient parts (texts, the dirty list).
            let mut sent = st.clone();
            sent.texts = None;
            sent.dirty = None;
            json!({ "preState": sent })
        }
        "PostToolUse" => {
            let kept: Option<Value> = fs::read_to_string(pre_file(d, &key)).ok().and_then(|t| serde_json::from_str(&t).ok());
            let _ = fs::remove_file(pre_file(d, &key));
            let head_before = kept.as_ref().and_then(|k| k.get("head")).and_then(Value::as_str).map(str::to_string);
            let mut st: Option<PreState> = kept.as_ref().and_then(|k| k.get("state")).and_then(|s| serde_json::from_value(s.clone()).ok());
            let traced_pre = st.clone();
            // HEAD moved under the call (other than by a commit): the watched files' changes may be git's.
            let moved = kept.is_some() && head_before.as_deref() != head && !crate::brought::is_commit_of(&root, head_before.as_deref(), head);
            if let Some(s) = st.as_mut() {
                if moved && s.watched.is_some() {
                    s.watched = Some(vec![]);
                }
                if s.dirty.is_some() {
                    match (moved, head_before.as_deref()) {
                        (false, Some(h)) => {
                            let now = mascc_stig_git::git::dirty_paths(&root).unwrap_or_default();
                            watch_clean(s, &root, &now, |rel| mascc_stig_git::git::blob_bytes(&root, h, rel));
                        }
                        _ => s.dirty = None,
                    }
                }
            }
            let mut accesses = capture_accesses(tool, input, p.get("tool_response").unwrap_or(&Value::Null), st.as_ref(), &xctx);
            // What git brought in under the call (a rebase, a merge of main) is not the work's writing.
            if kept.is_some() && (tool == "Bash" || unseen(input)) && crate::brought::git_moved_files(&root, head_before.as_deref(), head, rewrites_from_git(input)) {
                crate::brought::drop_git_brought(&mut accesses, &root, Some(&j.workspace.id));
            }
            if let Some(tracer) = crate::trace::tracer(Some(&j.workspace)) {
                let call = crate::trace::Call {
                    tool,
                    payload: p,
                    input,
                    pre: traced_pre.as_ref(),
                    dirty_before: if moved { None } else { traced_pre.as_ref().and_then(|s| s.dirty.as_deref()) },
                    head_before: head_before.as_deref(),
                    since_ms: None,
                };
                crate::trace::add(&mut accesses, tracer.as_ref(), &call, &xctx, &crate::trace::policy_at(&root, &j.workspace.kind));
            }
            note_writes(d, &root, &accesses);
            json!({ "accesses": accesses })
        }
        _ => Value::Null,
    }
}

/// The news cache (`news.json`): per root session, the warnings one delivery would take (`items`: notification,
/// line, severity) and how many more wait; per session, other text to show (`texts`).
fn read_news(d: &Dir) -> Value {
    fs::read_to_string(d.file("news.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({ "sessions": {}, "texts": {} }))
}

fn read_shown(d: &Dir) -> BTreeSet<i64> {
    fs::read_to_string(d.file("shown")).map(|t| t.split_whitespace().filter_map(|x| x.parse().ok()).collect()).unwrap_or_default()
}

/// What the hook shows at an event of `session` (its root session `root`): the cached warnings it has not shown yet,
/// the texts the coordinator left for it, and a note when the coordinator has not answered for a while. The shown
/// warnings are recorded as shown (the event's record says which; the coordinator delivers them then), with what they
/// cost: the size of each one's lines and of the whole warnings text ([`shown_sizes`]).
fn take_cached(d: &Dir, j: &Joined, session: &str, root: &str) -> (Option<String>, Vec<i64>, Value) {
    let Some(_l) = lock(d, "news.lock") else { return (None, vec![], Value::Null) };
    let mut news = read_news(d);
    let mut shown = read_shown(d);
    let mut parts: Vec<String> = Vec::new();
    let mut ids = Vec::new();
    let mut sizes = Value::Null;
    if let Some(entry) = news.get("sessions").and_then(|s| s.get(root)) {
        let items: Vec<&Value> = entry.get("items").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
        let mut lines = Vec::new();
        for it in items {
            let Some(id) = it.get("notification").and_then(Value::as_i64) else { continue };
            if shown.contains(&id) {
                continue;
            }
            ids.push(id);
            lines.push(it.get("line").and_then(Value::as_str).unwrap_or_default().to_string());
        }
        if !lines.is_empty() {
            let shown = lines.len();
            let more = entry.get("more").and_then(Value::as_i64).unwrap_or(0);
            if more > 0 {
                lines.push(format!("- …and {more} more (they follow at your next steps)."));
            }
            let whole = format!("{}\n{}", mascc_stig_live::live::header(shown), lines.join("\n"));
            sizes = shown_sizes(&ids, &lines, &whole);
            parts.push(whole);
        }
    }
    let mut changed = false;
    if let Some(texts) = news.get_mut("texts").and_then(Value::as_object_mut) {
        if let Some(Value::Array(list)) = texts.remove(session) {
            changed = true;
            parts.extend(list.iter().filter_map(Value::as_str).map(str::to_string));
        }
    }
    if let Some(note) = outage_note(d, j) {
        parts.push(note);
    }
    if !ids.is_empty() {
        shown.extend(ids.iter().copied());
        // Ids only grow: the newest thousand are enough to never show one twice.
        let keep: Vec<String> = shown.iter().rev().take(1000).map(|i| i.to_string()).collect();
        let _ = write_atomic(&d.file("shown"), &(keep.join("\n") + "\n"));
    }
    if changed {
        let _ = write_atomic(&d.file("news.json"), &news.to_string());
    }
    ((!parts.is_empty()).then(|| parts.join("\n\n")), ids, sizes)
}

/// What the warnings shown at an event cost (`capture.shownSizes`): `items`, [id, characters, tokens] of each one's
/// lines; `whole`, [characters, tokens] of the warnings text. The coordinator records them with the warnings.
fn shown_sizes(ids: &[i64], lines: &[String], whole: &str) -> Value {
    let items: Vec<Value> = ids.iter().zip(lines).map(|(id, l)| {
        let (c, t) = mascc_stig_live::signals::size(l);
        json!([id, c, t])
    }).collect();
    let (c, t) = mascc_stig_live::signals::size(whole);
    json!({ "items": items, "whole": [c, t] })
}

/// The forwarding process's view of the coordinator (`status.json`): since when it has not answered, and why.
fn read_status(d: &Dir) -> Value {
    fs::read_to_string(d.file("status.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

/// How long the coordinator may not answer before the agent is told: the forwarding process tries again every second.
const OUTAGE_MS: i64 = 3000;

/// Once per outage: the coordinator has not answered for a while.
fn outage_note(d: &Dir, j: &Joined) -> Option<String> {
    let st = read_status(d);
    let since = st.get("failingSince").and_then(Value::as_i64)?;
    let now = mascc_stig_core::clock::wall_ms();
    if now - since < OUTAGE_MS || read_i64(&d.file("outage-told")) == since {
        return None;
    }
    let _ = write_atomic(&d.file("outage-told"), &format!("{since}\n"));
    let waiting = d.pending().len();
    let why = st.get("error").and_then(Value::as_str).map(|e| format!(" ({})", short(e, 160))).unwrap_or_default();
    Some(format!(
        "[mascc] mascc's coordinator ({}) has not answered for {} s{why}. Your work is recorded on this machine ({waiting} event{} waiting) and is sent when it answers again. Until then you are not told about other agents' changes: check with them, or wait, before you change code they may be using.",
        j.server(),
        (now - since) / 1000,
        if waiting == 1 { "" } else { "s" }
    ))
}

fn short(s: &str, n: usize) -> String {
    let line = s.lines().next().unwrap_or("");
    if line.chars().count() <= n { line.to_string() } else { format!("{}…", line.chars().take(n).collect::<String>()) }
}

/// The session of an event (`<session>/<agent>` for a subagent's).
fn session_of(p: &Value) -> Option<String> {
    let base = s_of(p, "session_id").filter(|s| !s.is_empty())?;
    Some(match s_of(p, "agent_id").filter(|a| !a.is_empty()) {
        Some(a) => format!("{base}/{a}"),
        None => base.to_string(),
    })
}

/// The calls kept until their Post: each file's path and what it keeps (its session and tool).
fn kept_calls(d: &Dir) -> Vec<(PathBuf, Value, Option<Duration>)> {
    let Ok(rd) = fs::read_dir(d.file("pre")) else { return vec![] };
    rd.flatten()
        .map(|e| {
            let age = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok());
            let kept = fs::read_to_string(e.path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
            (e.path(), kept, age)
        })
        .collect()
}

/// Another tool call of the clone is still running (its tool, when known): its files before the call are kept until
/// it ends. As on the coordinator's machine, a call of a short tool still pending after 30 s, or of another after 10
/// minutes, lost its end.
fn call_in_flight(d: &Dir) -> Option<Option<String>> {
    kept_calls(d).into_iter().find_map(|(_, kept, age)| {
        let tool = kept.get("tool").and_then(Value::as_str).map(str::to_string);
        let limit = mascc_stig_live::refresh::lost_after_ms(tool.as_deref()).max(0) as u64;
        age.is_some_and(|a| a < Duration::from_millis(limit)).then_some(tool)
    })
}

/// The calls an event ends without their PostToolUse, as the coordinator's hook closes them: a failed or denied call
/// (PostToolUseFailure, PermissionDenied); the calls a PostToolBatch lists (Claude Code lists there a call its
/// permission settings refused, which gets no other event); every call of the session at the end of its turn or
/// batch otherwise (a session's end: its subagents' too). Their files before the call are dropped, so that they no
/// longer count as a call in flight (which holds back the automatic sync).
fn end_calls(d: &Dir, event: &str, p: &Value) {
    match event {
        "PostToolUseFailure" | "PermissionDenied" => {
            let _ = fs::remove_file(pre_file(d, &call_key(p)));
            return;
        }
        "PostToolBatch" => {
            if let Some(calls) = p.get("tool_calls").and_then(Value::as_array) {
                for c in calls {
                    let mut c = c.clone();
                    if let (Some(o), Some(sid)) = (c.as_object_mut(), p.get("session_id")) {
                        o.entry("session_id").or_insert(sid.clone());
                    }
                    let _ = fs::remove_file(pre_file(d, &call_key(&c)));
                }
                return;
            }
        }
        "Stop" | "SubagentStop" | "UserPromptSubmit" | "SessionEnd" => {}
        _ => return,
    }
    let Some(session) = session_of(p) else { return };
    let subagents = event == "SessionEnd" && !session.contains('/');
    for (path, kept, _) in kept_calls(d) {
        let Some(s) = kept.get("session").and_then(Value::as_str) else { continue };
        if s == session || (subagents && s.strip_prefix(session.as_str()).is_some_and(|r| r.starts_with('/'))) {
            let _ = fs::remove_file(path);
        }
    }
}

/// The automatic sync of a clone whose coordinator is on another machine (spec/grpc.md "The forwarding process"): the
/// coordinator judged from the published state that `tip` of `target` concerns the work at `head`, and said so in the
/// news; the hook merges it here, in place, keeping uncommitted changes, as the hook on the coordinator's machine
/// does, and says what it did with its event (`capture.sync`). Never the network: a tip the clone does not have yet
/// is asked of the forwarding process (it fetches the target), and the merge waits for the next step. While another
/// tool call runs, it says so (the coordinator records the skip, tells the agent, and the merge is tried again at the
/// next step, as on its machine).
fn sync_step(d: &Dir, j: &Joined, head: Option<&str>) -> Option<Value> {
    let due = read_news(d).get("sync").filter(|v| v.is_object()).cloned()?;
    let s = |k: &str| due.get(k).and_then(Value::as_str).map(str::to_string);
    let (target, tip) = (s("target")?, s("tip")?);
    if s("head").as_deref() != head {
        return None; // judged for another HEAD: the coordinator judges again at this event
    }
    let root = j.root.to_string_lossy().into_owned();
    if !mascc_stig_git::git::has_object(&root, &format!("{tip}^{{commit}}")) {
        bg::request(&j.git_dir, Job::Fetch, &target);
        return None;
    }
    // Another call in flight, else a background shell (looked at after the calls: the hook notes a shell before it
    // drops its call).
    let busy = || match call_in_flight(d) {
        Some(_) => Some(IN_FLIGHT.to_string()),
        None => inflight::running_shell(&j.git_dir, mascc_stig_core::clock::wall_ms()).map(|_| inflight::BACKGROUND_SHELL.to_string()),
    };
    if let Some(detail) = busy() {
        let outcome = mascc_stig_core::workspace::SyncOutcome::Skipped { reason: mascc_stig_core::workspace::SkipReason::InProgressOp, files: vec![], detail };
        return Some(crate::hook::ReportedSync { target, tip, head: head.map(str::to_string), outcome, dirty: false }.to_json());
    }
    let budget = mascc_stig_core::env::env_var("MASCC_SYNC_BUDGET_MS").and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(crate::hook::REFRESH_BUDGET_MS);
    let deadline = mascc_stig_core::clock::wall_ms() + budget.max(0.0) as i64;
    let outcome = mascc_stig_git::git_worktree::sync::bring_in(&root, &tip, &target, deadline, &busy, None);
    let dirty = mascc_stig_git::git::git_maybe(&root, &["status", "--porcelain", "--untracked-files=no"]).is_some_and(|o| !o.trim().is_empty());
    if let Some(_l) = lock(d, "news.lock") {
        let mut news = read_news(d);
        news["sync"] = Value::Null;
        let _ = write_atomic(&d.file("news.json"), &news.to_string());
    }
    Some(crate::hook::ReportedSync { target, tip, head: head.map(str::to_string), outcome, dirty }.to_json())
}

/// The detail of the skip a clone's hook reports when another of its tool calls still runs (as on one machine).
pub const IN_FLIGHT: &str = mascc_stig_live::refresh::IN_FLIGHT;

/// A write's lock, as the clone's hook knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Lock {
    /// No lock on the files it writes (or none known).
    Free,
    /// Another workspace's work holds one (from the cache), or it can't be checked and `lease.unreachable` says ask or
    /// deny.
    Held { decision: &'static str, reason: String },
    /// It can't be checked and `lease.unreachable` is `allow`: the write goes ahead, and the agent is told.
    Unchecked(String),
}

/// The policy that locks paths, as the coordinator sent it (`lockRules`), as a policy: None when none locks a path.
fn lock_policy(news: &Value) -> Option<mascc_stig_core::Policy> {
    let rules = news.get("lockRules").filter(|r| r.is_object())?;
    let mut raw = json!({ "version": 1, "default_action": rules.get("default_action").cloned().unwrap_or(json!("warn")), "path_rules": rules.get("path_rules").cloned().unwrap_or(json!([])) });
    if let Some(u) = rules.get("unreachable").filter(|u| u.is_string()) {
        raw["lease"] = json!({ "unreachable": u });
    }
    let mut p = mascc_stig_core::policy::default_policy();
    mascc_stig_core::policy::layer_policy(&mut p, &raw, "the coordinator's policy").ok()?;
    mascc_stig_live::live::locks_any(&p).then_some(p)
}

/// A path of the clone (absolute, as the agent names it) relative to its root.
fn clone_rel(j: &Joined, abs: &str) -> Option<String> {
    let strip = |root: &str, p: &str| p.strip_prefix(root.trim_end_matches('/')).and_then(|r| r.strip_prefix('/')).filter(|r| !r.is_empty()).map(str::to_string);
    let root = j.root.to_string_lossy();
    strip(&root, abs).or_else(|| {
        let real_root = mascc_stig_git::gitinfo::real_path_loose(&j.root).to_string_lossy().into_owned();
        let real = mascc_stig_git::gitinfo::real_path_loose(abs).to_string_lossy().into_owned();
        strip(&real_root, &real)
    })
}

/// Does a write of this call hit a lock? From the cache: the locks the coordinator listed for this workspace, and its
/// rules. When the coordinator has not answered for [`OUTAGE_MS`], the locks can't be checked: `lease.unreachable`
/// decides (spec/grpc.md "The forwarding process").
fn lock_check(d: &Dir, j: &Joined, p: &Value) -> Lock {
    let Some(tool) = s_of(p, "tool_name") else { return Lock::Free };
    let empty = Value::Object(Map::new());
    let input = p.get("tool_input").unwrap_or(&empty);
    let root = j.root.to_string_lossy().into_owned();
    let cwd = s_of(p, "cwd").map(str::to_string).unwrap_or_else(|| root.clone());
    let targets = mascc_stig_lang::extract::write_targets(tool, input, &cwd);
    if targets.is_empty() {
        return Lock::Free;
    }
    let news = read_news(d);
    let Some(policy) = lock_policy(&news) else { return Lock::Free };
    let st = read_status(d);
    let now = mascc_stig_core::clock::wall_ms();
    let down = st.get("failingSince").and_then(Value::as_i64).filter(|since| now - since >= OUTAGE_MS);
    let mut unchecked: Vec<(String, String)> = Vec::new();
    for abs in targets {
        let Some(rel) = clone_rel(j, &abs) else { continue };
        let rule = policy.rule_for(&rel);
        if rule.action != "deny" && rule.action != "ask" {
            continue;
        }
        let rule_desc = match rule.rule_index {
            None => "the default action".to_string(),
            Some(i) => format!("path rule #{i} ({})", policy.path_rules.get(i).map(|r| r.paths.join(", ")).unwrap_or_default()),
        };
        if down.is_none() {
            if let Some(l) = news.get("locks").and_then(|l| l.get(&rel)) {
                let decision = if l.get("decision").and_then(Value::as_str) == Some("deny") { "deny" } else { "ask" };
                return Lock::Held { decision, reason: l.get("reason").and_then(Value::as_str).unwrap_or_default().to_string() };
            }
            continue;
        }
        unchecked.push((rel, rule_desc));
    }
    let Some(since) = down else { return Lock::Free };
    let Some((rel, rule_desc)) = unchecked.into_iter().next() else { return Lock::Free };
    let secs = (now - since) / 1000;
    let server = j.server();
    match policy.lease_unreachable {
        "allow" => Lock::Unchecked(format!(
            "[mascc] {rel} may be locked: the repository policy ({rule_desc}) allows one writer at a time for it, and mascc's coordinator ({server}) has not answered for {secs} s, so the lock could not be checked. The write goes ahead (lease.unreachable: allow). If another agent may be changing {rel}, check with them before you go on."
        )),
        other => Lock::Held {
            decision: if other == "deny" { "deny" } else { "ask" },
            reason: format!(
                "[mascc] {rel} may be locked by another agent: the repository policy ({rule_desc}) allows one writer at a time for this path, and mascc's coordinator ({server}) has not answered for {secs} s, so the lock can't be checked (lease.unreachable: {other}). Work on something else until it answers again."
            ),
        },
    }
}

/// Add an event to the queue with the next sequence number.
fn enqueue(d: &Dir, mut record: Value) -> Result<i64, String> {
    if !ensure_dir(d) {
        return Err("the clone's git directory is gone".into());
    }
    let _ = fs::create_dir_all(d.queue());
    let _l = lock(d, "queue.lock").ok_or("the clone's queue stayed locked")?;
    let seq = d.last_seq().max(d.acked()) + 1;
    record["seq"] = json!(seq);
    write_atomic(&d.event_file(seq), &record.to_string()).map_err(|e| e.to_string())?;
    write_atomic(&d.file("seq"), &format!("{seq}\n")).map_err(|e| e.to_string())?;
    Ok(seq)
}

/// The hook of a joined clone: record the event locally, answer from the cache, and leave the network to the
/// forwarding process (started if none runs).
pub fn hook(j: &Joined, args: &[String], agent: &'static str, payload: &Value, text: &str) -> HookOutput {
    let d = Dir::of(j);
    let event = s_of(payload, "hook_event_name").unwrap_or("unknown").to_string();
    let base = s_of(payload, "session_id").filter(|s| !s.is_empty()).map(str::to_string);
    let session = match (&base, s_of(payload, "agent_id").filter(|s| !s.is_empty())) {
        (Some(b), Some(a)) => Some(format!("{b}/{a}")),
        (b, _) => b.clone(),
    };
    let head = find_repo(&j.root).map(|r| read_head(&r)).unwrap_or_default();
    // Background shells: noted before the call that started one ends (its file before the call is dropped below).
    crate::background::note(&j.git_dir, payload, session.as_deref());
    let mut capture = capture(&d, j, &event, payload, head.commit.as_deref());
    // A call that may write, kept now as in flight (so a sync about to write sees it), starts only after a sync's
    // writes that began before; its files before the call are taken again.
    if event == "PreToolUse" && crate::background::wait_for_sync(&j.git_dir, s_of(payload, "tool_name"), mascc_stig_git::git_worktree::inflight::WAIT_MAX) {
        capture = self::capture(&d, j, &event, payload, head.commit.as_deref());
    }
    // Write locks, from the cache the coordinator fills: a denied call's text may not reach the model, so its warnings
    // wait for the next call (as on the coordinator's machine).
    let lock = if event == "PreToolUse" { lock_check(&d, j, payload) } else { Lock::Free };
    let (decision, reason, note) = match lock {
        Lock::Free => (None, None, None),
        Lock::Unchecked(n) => (None, None, Some(n)),
        Lock::Held { decision, reason } => (Some(decision), Some(reason), None),
    };
    let denied = decision == Some("deny");
    if denied {
        // The call does not run, so no Post consumes its files before it: they must not count as a call in flight
        // (which holds back the automatic sync).
        let _ = fs::remove_file(pre_file(&d, &call_key(payload)));
    }
    end_calls(&d, &event, payload);
    // The automatic sync the coordinator judged due: made here, in place, between two tool calls (as on its machine).
    if event == "PostToolUse" || event == "PostToolBatch" {
        if let Some(done) = sync_step(&d, j, head.commit.as_deref()) {
            if !capture.is_object() {
                capture = json!({});
            }
            capture["sync"] = done;
        }
    }
    if CLOSING_EVENTS.contains(&event.as_str()) {
        // What follows the end of a session (the on-done landing) reads the state published before this event.
        let _ = write_atomic(&d.file("publish-now"), "1\n");
    }
    if denied {
        if !capture.is_object() {
            capture = json!({});
        }
        capture["denied"] = json!(reason);
    }
    let (mut shown_text, shown, sizes) = match (&session, &base, CONTEXT_EVENTS.contains(&event.as_str()) && !denied) {
        (Some(s), Some(b), true) => take_cached(&d, j, s, b),
        _ => (None, vec![], Value::Null),
    };
    if !sizes.is_null() {
        if !capture.is_object() {
            capture = json!({});
        }
        capture["shownSizes"] = sizes;
    }
    if let Some(n) = note {
        shown_text = Some(match shown_text {
            Some(t) => format!("{n}\n\n{t}"),
            None => n,
        });
    }
    let record = json!({
        "args": args,
        "input": text,
        "head": head.commit,
        "branch": head.branch,
        "capture": if capture.is_null() { String::new() } else { capture.to_string() },
        "shown": shown,
        "agentLabel": std::env::var("MASCC_AGENT").ok().filter(|v| !v.is_empty()),
        "task": std::env::var("MASCC_TASK").ok().filter(|v| !v.is_empty()),
        "ts": mascc_stig_core::clock::wall_ms(),
    });
    if let Err(e) = enqueue(&d, record) {
        log(j, &format!("the hook could not queue its event: {e}"));
    }
    if PUBLISH_EVENTS.contains(&event.as_str()) {
        bg::request(&j.git_dir, Job::Publish, "");
    }
    bg::ensure(&j.root.to_string_lossy(), &j.git_dir);
    let mut answer: Option<Answer> = None;
    if let (Some(dec), Some(why)) = (decision, &reason) {
        let mut a = Answer::new();
        a.insert("hookEventName".into(), json!("PreToolUse"));
        a.insert("permissionDecision".into(), json!(dec));
        a.insert("permissionDecisionReason".into(), json!(why));
        answer = Some(a);
    }
    if let Some(text) = shown_text {
        let name = if event == "PostToolUseFailure" { "PostToolUse" } else { event.as_str() };
        answer = Some(append_context(answer, name, &text));
    }
    if answer.is_none() {
        return HookOutput::default();
    }
    match adapt_output(answer, agent) {
        Some(a) => HookOutput { stdout: answer_text(&a), ..Default::default() },
        None => HookOutput::default(),
    }
}

/// Errors a joined clone's processes swallow: `<git dir>/mascc-remote/errors.log` (no state directory here).
pub fn log(j: &Joined, msg: &str) {
    let d = Dir::of(j);
    if !ensure_dir(&d) {
        return;
    }
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(d.file("errors.log")) {
        let _ = writeln!(f, "{} {msg}", mascc_stig_core::clock::iso(mascc_stig_core::clock::now_ms()));
    }
}

// ---------------------------------------------------------------- the forwarding process

type Stub = pb::mascc_client::MasccClient<tonic::codegen::InterceptedService<tonic::transport::Channel, Auth>>;

/// The token on every call.
#[derive(Clone)]
pub struct Auth(Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>);

impl tonic::service::Interceptor for Auth {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        if let Some(t) = &self.0 {
            req.metadata_mut().insert(mascc_proto::AUTHORIZATION, t.clone());
        }
        Ok(req)
    }
}

/// A connection to the clone's coordinator.
pub async fn connect(j: &Joined, timeout: Duration) -> Result<Stub, String> {
    let ca = match j.ca() {
        Some(p) => Some(fs::read(&p).map_err(|e| format!("the CA file {}: {e}", p.display()))?),
        None => None,
    };
    connect_to(&j.server(), j.token().as_deref(), ca.as_deref(), timeout).await
}

/// A connection to the coordinator at `server` (TCP, TLS), with `token`, trusting `ca` (PEM; None: the web roots). Or,
/// in a sandbox, through its gateway's socket (`unix:<path>`; spec/grpc.md "Gateways"): no TLS there, and the gateway
/// puts its own token on each call.
pub async fn connect_to(server: &str, token: Option<&str>, ca: Option<&[u8]>, timeout: Duration) -> Result<Stub, String> {
    let address = mascc_proto::Address::parse(server).map_err(|e| format!("the coordinator's address {server}: {e}"))?;
    let channel = match &address {
        mascc_proto::Address::Unix(path) => {
            let path = path.clone();
            let connect = move || crate::serve::connect(&path);
            let endpoint = mascc_proto::unix_endpoint().connect_timeout(timeout);
            tokio::time::timeout(timeout, mascc_proto::connect_unix(endpoint, connect))
                .await
                .map_err(|_| format!("{server}: no answer within {} s", timeout.as_secs()))?
                .map_err(|e| format!("the gateway at {server} does not answer: {}", source_chain(&e)))?
        }
        mascc_proto::Address::Tcp { .. } => {
            tokio::time::timeout(timeout, mascc_proto::connect_tls(&address, ca, timeout)).await.map_err(|_| format!("{server}: no answer within {} s", timeout.as_secs()))??
        }
    };
    let token = match token {
        Some(t) => Some(format!("Bearer {t}").parse().map_err(|_| "the token is not printable ASCII".to_string())?),
        None => None,
    };
    Ok(pb::mascc_client::MasccClient::with_interceptor(channel, Auth(token)))
}

/// How long one call to the coordinator (`Forward`, `News`) may take: 30 s, or `MASCC_FORWARD_CALL_MS`. A coordinator
/// (or gateway) that keeps the connection and never answers must not hold the forwarding process for ever (one waited
/// for days while its clone was still there): past it the call failed, and is tried again on a new connection. A
/// `Forward` abandoned this way may still have been applied; sending it again is safe (each sequence number is applied
/// once).
pub fn call_deadline() -> Duration {
    Duration::from_millis(mascc_stig_core::env::env_var("MASCC_FORWARD_CALL_MS").and_then(|v| v.trim().parse::<u64>().ok()).filter(|&ms| ms > 0).unwrap_or(30_000))
}

/// `call`'s answer within `d` (the coordinator's calls: [`call_deadline`]), or why there is none (`what`: the call's
/// name, for the message).
async fn within<T>(what: &str, d: Duration, call: impl std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>) -> Result<T, String> {
    match tokio::time::timeout(d, call).await {
        Ok(r) => r.map(tonic::Response::into_inner).map_err(|s| status_text(&s)),
        Err(_) => Err(format!("{what}: no answer within {} ms", d.as_millis())),
    }
}

/// An error and its causes, on one line.
fn source_chain(e: &dyn std::error::Error) -> String {
    let mut msg = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        msg = format!("{msg}: {s}");
        src = s.source();
    }
    msg
}

/// What `mascc workspace join` is given.
#[derive(Debug, Clone, Default)]
pub struct JoinOptions {
    /// The clone's directory: an existing clone of the shared remote, or a new one made from `remote`.
    pub dir: PathBuf,
    /// The coordinator's address (`<host>:<port>`).
    pub server: String,
    /// The shared remote, as this machine reaches it (to make the clone).
    pub remote: Option<String>,
    /// The branch to work on (default: the directory's name), made from `from` (default: the target) if new.
    pub branch: Option<String>,
    pub from: Option<String>,
    pub token: Option<String>,
    pub ca: Option<PathBuf>,
    /// The harnesses whose hooks to install in the clone.
    pub agents: Vec<String>,
    /// The kind the clone must be (`sandbox`: joined through a gateway, which the coordinator must have recognised;
    /// None: whatever the coordinator registers, `clone` or, through a gateway, `sandbox`).
    pub kind: Option<String>,
}

/// What `mascc workspace join` did.
#[derive(Debug, Clone)]
pub struct JoinedClone {
    pub joined: Joined,
    pub branch: String,
    pub target: String,
    pub user: String,
    pub hooks: Vec<String>,
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    mascc_stig_git::git::git(cwd, args).map_err(|e| e.to_string())
}

/// Join a clone of this machine to a coordinator on another machine (spec/grpc.md "Workspaces on other machines"):
/// make the clone if needed, register it with the coordinator (the token's user owns it), put it on its branch, write
/// its `[mascc]` config, token and CA, install the agents' hooks, and publish its first state.
pub fn join(o: &JoinOptions) -> Result<JoinedClone, String> {
    let dir = mascc_stig_core::home::resolve(&o.dir);
    let exists = dir.join(".git").exists();
    if !exists {
        let remote = o.remote.as_deref().ok_or("the directory is not a clone yet: give the shared remote (--remote) to make it")?;
        if dir.exists() && fs::read_dir(&dir).map(|mut d| d.next().is_some()).unwrap_or(true) {
            return Err(format!("{} exists and is not a git clone", dir.display()));
        }
        let parent = dir.parent().unwrap_or(Path::new("/"));
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        git(parent, &["clone", "-q", "--origin", "origin", remote, &dir.to_string_lossy()])?;
    }
    let repo = find_repo(&dir).ok_or_else(|| format!("{} is not a git clone", dir.display()))?;
    if repo.git_dir != repo.common_dir {
        return Err(format!("{} is a git worktree: a workspace on another machine is a clone", dir.display()));
    }
    let root = repo.workspace_root.clone();
    if let Some(j) = mascc_stig_git::clone::joined::joined_at(&root) {
        return Err(format!("{} is joined already (workspace {}, coordinator {})", root.display(), j.workspace.id, j.server));
    }
    let ca = match &o.ca {
        Some(p) => Some(fs::read(p).map_err(|e| format!("the CA file {}: {e}", p.display()))?),
        None => None,
    };
    let clone_id = mascc_stig_git::clone::joined::new_clone_id(&root);
    let machine = mascc_stig_core::workspace::this_machine().to_string();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    let ws = rt.block_on(async {
        let mut stub = connect_to(&o.server, o.token.as_deref(), ca.as_deref(), Duration::from_secs(10)).await?;
        let req = pb::RegisterWorkspaceRequest {
            workspace: Some(pb::WorkspaceLocator { kind: o.kind.clone().unwrap_or_else(|| mascc_stig_core::workspace::CLONE.into()), locator: root.to_string_lossy().into_owned() }),
            owner: None,
            machine: Some(machine.clone()),
            clone_id: Some(clone_id.clone()),
        };
        stub.register_workspace(req).await.map(|r| r.into_inner()).map_err(|s| status_text(&s))
    })?;
    let target = ws.target.clone().ok_or("the coordinator did not say which branch work lands on")?;
    if !mascc_stig_core::workspace::is_clone_kind(&ws.kind) {
        return Err(format!("the coordinator registered the clone as a workspace of kind {}, not a clone", ws.kind));
    }
    if let Some(k) = o.kind.as_deref().filter(|k| *k != ws.kind) {
        return Err(format!("the coordinator registered the clone as a {}, not a {k} (a sandbox joins through its gateway's socket)", ws.kind));
    }
    let at = root.to_string_lossy().into_owned();
    let _ = mascc_stig_git::git::git_maybe(&at, &["fetch", "-q", "--no-tags", "origin", &format!("+refs/heads/{target}:refs/remotes/origin/{target}")]);
    let branch = o.branch.clone().unwrap_or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| format!("work-{}", &clone_id[..6])));
    let current = read_head(&repo).branch;
    if current.as_deref() != Some(branch.as_str()) {
        if mascc_stig_git::git::git_maybe(&at, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_some() {
            git(&root, &["checkout", "-q", &branch])?;
        } else {
            let from = o.from.clone().unwrap_or_else(|| format!("origin/{target}"));
            git(&root, &["checkout", "-q", "-b", &branch, &from])?;
        }
    }
    mascc_stig_git::clone::joined::write(
        &root,
        &mascc_stig_git::clone::joined::JoinConfig {
            workspace: &ws.id,
            clone_id: &clone_id,
            repository: &ws.repository,
            machine: &ws.machine,
            target: &target,
            server: &o.server,
            token: o.token.as_deref(),
            ca_pem: ca.as_deref(),
            kind: &ws.kind,
        },
    )?;
    mascc_stig_git::clone::follow_local_target(&at, &target);
    let mut hooks = Vec::new();
    for agent in &o.agents {
        let agent = agent.as_str();
        let rel = crate::settings::hook_file(agent);
        let command = crate::settings::hook_command(&crate::settings::current_exe(), agent);
        let file = root.join(rel);
        let _ = crate::workspace::exclude_agent_files(&repo.common_dir, &root, agent);
        crate::settings::update_settings_file(&file, |st| crate::settings::merge_hooks(st, &command, agent, Some(false)), false)?;
        hooks.push(file.to_string_lossy().into_owned());
    }
    // mascc's git hooks: a commit, merge or rebase here publishes, and the coordinator, seeing the HEAD moved, checks
    // (`check --coalesce` in a joined clone). Not where core.hooksPath points elsewhere: another tool manages that.
    if let Ok(Some(dir)) = mascc_stig_git::githooks::clone_hooks_dir(&root, None) {
        let o = mascc_stig_git::githooks::InstallOpts { dry_run: false, invocation: None, checkout: false };
        mascc_stig_git::githooks::install_git_hooks(&dir, &o).map_err(|e| format!("mascc's git hooks in {}: {e}", dir.display()))?;
    }
    let joined = mascc_stig_git::clone::joined::joined_at(&root).ok_or("the clone's config could not be read back")?;
    // The news cache starts with the coordinator's locks and rules, so the first write is checked too.
    let _ = rt.block_on(async {
        let mut stub = connect(&joined, Duration::from_secs(10)).await?;
        let news = within("News", call_deadline(), stub.news(pb::NewsRequest { workspace_id: joined.workspace.id.clone() })).await?;
        store_news(&Dir::of(&joined), Some(&news), &[]);
        Ok::<_, String>(())
    });
    if let mascc_stig_core::workspace::Published::Failed(e) = mascc_stig_git::clone::wip::publish_now(&joined.workspace) {
        return Err(format!("joined, but its first state could not be pushed to the shared remote: {e}"));
    }
    Ok(JoinedClone { joined, branch, target, user: ws.user.unwrap_or_default(), hooks })
}

fn status_text(s: &tonic::Status) -> String {
    let e = mascc_proto::error_of(s);
    format!("{}: {}", e.code, e.message)
}

/// Write the news the coordinator gave into the cache (the texts for sessions are added to those not shown yet).
fn store_news(d: &Dir, news: Option<&pb::NewsResponse>, texts: &[pb::SessionText]) {
    let Some(_l) = lock(d, "news.lock") else { return };
    let mut cache = read_news(d);
    if let Some(n) = news {
        let mut sessions = Map::new();
        for s in &n.sessions {
            let items: Vec<Value> = s.items.iter().map(|i| json!({ "notification": i.notification, "line": i.line, "severity": i.severity })).collect();
            sessions.insert(s.session.clone(), json!({ "items": items, "more": s.more }));
        }
        cache["sessions"] = Value::Object(sessions);
        let locks: Map<String, Value> = n.locks.iter().map(|l| (l.path.clone(), json!({ "decision": l.decision, "reason": l.reason }))).collect();
        cache["locks"] = Value::Object(locks);
        cache["lockRules"] = serde_json::from_str::<Value>(&n.lock_rules).unwrap_or(Value::Null);
        cache["sync"] = n.sync.as_ref().map(|x| json!({ "txn": x.txn, "target": x.target, "tip": x.tip, "head": x.head })).unwrap_or(Value::Null);
    }
    if !texts.is_empty() {
        let t = cache.as_object_mut().and_then(|o| {
            o.entry("texts").or_insert_with(|| json!({}));
            o.get_mut("texts")?.as_object_mut()
        });
        if let Some(t) = t {
            for st in texts {
                let list = t.entry(st.session.clone()).or_insert_with(|| json!([]));
                if let Some(a) = list.as_array_mut() {
                    a.push(json!(st.text));
                }
            }
        }
    }
    cache["updated"] = json!(mascc_stig_core::clock::wall_ms());
    let _ = write_atomic(&d.file("news.json"), &cache.to_string());
}

fn set_status(d: &Dir, ok: bool, error: Option<&str>) {
    let mut st = read_status(d);
    if !st.is_object() {
        st = json!({});
    }
    let now = mascc_stig_core::clock::wall_ms();
    if ok {
        st["okAt"] = json!(now);
        st["failingSince"] = Value::Null;
        st["error"] = Value::Null;
    } else {
        if st.get("failingSince").and_then(Value::as_i64).is_none() {
            st["failingSince"] = json!(now);
        }
        st["error"] = json!(error.unwrap_or("no answer"));
    }
    let _ = write_atomic(&d.file("status.json"), &st.to_string());
}

/// The event of a queued record, as the wire sends it.
fn event_of(v: &Value, published: Option<&str>) -> Option<pb::ForwardedEvent> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    Some(pb::ForwardedEvent {
        seq: v.get("seq")?.as_i64()?,
        args: v.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default(),
        input: s("input").unwrap_or_default(),
        head: s("head"),
        branch: s("branch"),
        capture: s("capture").unwrap_or_default(),
        shown: v.get("shown").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default(),
        published: published.map(str::to_string),
        agent_label: s("agentLabel"),
        task: s("task"),
        ts: v.get("ts").and_then(Value::as_i64).unwrap_or(0),
    })
}

/// Send the queued events, in order, in batches, until the queue is empty: true when it is. The coordinator applies
/// each once and answers the highest it applied, which is recorded (`acked`) and the files up to it removed.
pub async fn send(stub: &mut Stub, j: &Joined, d: &Dir) -> Result<bool, String> {
    let _turn = lock(d, "forward.lock").ok_or("another process of the clone is forwarding")?;
    loop {
        let pending = d.pending();
        // A session ended (its hook left the mark before it queued the event, so the mark is seen here when the event
        // is): what follows it on the coordinator (the on-done landing) reads the state as it is now.
        let at_once = d.file("publish-now");
        if at_once.exists() {
            let _ = fs::remove_file(&at_once);
            if let mascc_stig_core::workspace::Published::Failed(e) = mascc_stig_git::clone::wip::publish_now(&j.workspace) {
                log(j, &format!("publishing the clone's state: {e}"));
            }
        }
        let published = mascc_stig_git::clone::wip::last_oid(&j.git_dir);
        // A state published after the last event sent is announced too, with no event.
        let told = fs::read_to_string(d.file("told-published")).ok().map(|t| t.trim().to_string());
        if pending.is_empty() && (published.is_none() || published == told) {
            return Ok(true);
        }
        let mut events = Vec::new();
        for (_, p) in pending.iter().take(BATCH) {
            let Some(v) = fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
            if let Some(e) = event_of(&v, published.as_deref()) {
                events.push(e);
            }
        }
        let first = events.first().map(|e| e.seq).unwrap_or(0);
        let r = within("Forward", call_deadline(), stub.forward(pb::ForwardRequest { workspace_id: j.workspace.id.clone(), events, published: published.clone() })).await?;
        if let Some(p) = &published {
            let _ = write_atomic(&d.file("told-published"), &format!("{p}\n"));
        }
        let acked = r.applied;
        store_news(d, r.news.as_ref(), &r.texts);
        if acked > d.acked() {
            let _ = write_atomic(&d.file("acked"), &format!("{acked}\n"));
        }
        for (seq, p) in &pending {
            if *seq <= acked {
                let _ = fs::remove_file(p);
            }
        }
        if first > 0 && acked < first {
            // The coordinator has a gap before our first event (its state was lost?): nothing more can be applied.
            return Err(format!("the coordinator applied events up to {acked} only; the next it can take is {}, which this clone no longer has", acked + 1));
        }
    }
}

/// Publish the clone's state when a request waits and the interval allows: before events are sent, so that what
/// they name was published.
fn publish_due(j: &Joined, interval: i64) -> bool {
    if !bg::pending(&j.git_dir, Job::Publish) {
        return false;
    }
    let now = mascc_stig_core::clock::wall_ms();
    let at_once = Dir::of(j).file("publish-now");
    if mascc_stig_git::clone::wip::last_pushed(&j.git_dir) + interval > now && !at_once.exists() {
        return false;
    }
    let _ = fs::remove_file(at_once);
    if let mascc_stig_core::workspace::Published::Failed(e) = mascc_stig_git::clone::wip::publish_now(&j.workspace) {
        log(j, &format!("publishing the clone's state: {e}"));
    }
    true
}

/// The publish interval of a joined clone (ms): `MASCC_TEST_PUBLISH_INTERVAL_MS`, else the default (the coordinator's
/// policy is not read here).
fn interval() -> i64 {
    mascc_stig_core::env::env_var("MASCC_TEST_PUBLISH_INTERVAL_MS").and_then(|v| v.trim().parse::<i64>().ok()).map(|v| v.max(0)).unwrap_or(mascc_stig_core::policy::DEFAULT_PUBLISH_INTERVAL_MS)
}

/// How often the forwarding process asks for the locks again while the policy locks paths.
const LOCK_POLL: Duration = Duration::from_secs(1);

/// How long the forwarding process stays after its last request (it keeps the news cache meanwhile): 10 minutes, or
/// `MASCC_FORWARD_LINGER_MS`.
fn linger() -> Duration {
    Duration::from_millis(mascc_stig_core::env::env_var("MASCC_FORWARD_LINGER_MS").and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(600_000))
}

/// Publish now and send every queued event now, waiting for it (a command run in the clone before it reads the
/// coordinator's facts: `mascc land`, `mascc workspace publish`). Errors: the coordinator did not answer or refused.
pub fn flush(j: &Joined) -> Result<(), String> {
    if let mascc_stig_core::workspace::Published::Failed(e) = mascc_stig_git::clone::wip::publish_now(&j.workspace) {
        return Err(format!("publishing the clone's state: {e}"));
    }
    let d = Dir::of(j);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    let r = rt.block_on(async {
        let mut stub = connect(j, Duration::from_secs(10)).await?;
        send(&mut stub, j, &d).await?;
        let news = within("News", call_deadline(), stub.news(pb::NewsRequest { workspace_id: j.workspace.id.clone() })).await?;
        store_news(&d, Some(&news), &[]);
        Ok::<_, String>(())
    });
    set_status(&d, r.is_ok(), r.as_ref().err().map(String::as_str));
    r
}

/// The clone's background process when its coordinator is on another machine: publish, forward, keep the news, fetch
/// the target after a landing; until no request came for [`linger`] and nothing waits, or the clone is gone. Returns
/// at once when another process serves the clone.
pub fn forwarder(j: &Joined) {
    let d = Dir::of(j);
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
    // Registered in the clone's state (`mascc status` there lists it), watching the clone's git directory.
    let life = std::cell::RefCell::new(crate::detached::Detached::start(Some(&d.0), "forward", &[&j.root.join(".git"), &j.git_dir]));
    life.borrow().exit_when_gone(crate::detached::GRACE);
    let gone = || life.borrow_mut().gone().is_some() || !j.root.join(".git").exists();
    let interval = interval();
    loop {
        let Some(lock) = bg::take_lock(&j.git_dir) else { return };
        rt.block_on(serve(j, &d, interval, &gone));
        drop(lock);
        if gone() || (!bg::pending(&j.git_dir, Job::Publish) && d.pending().is_empty()) {
            return;
        }
    }
}

async fn serve(j: &Joined, d: &Dir, interval: i64, gone: &dyn Fn() -> bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let mut stub: Option<Stub> = None;
    let news_due = Arc::new(AtomicBool::new(true));
    let fetch_due = Arc::new(AtomicBool::new(false));
    let mut watch: Option<tokio::task::JoinHandle<()>> = None;
    let mut idle = std::time::Instant::now();
    let mut pause = Duration::from_millis(200);
    let mut ok_written: Option<bool> = None;
    let mut last_seen_request = (bg::request_of(&j.git_dir, Job::Publish).0, d.last_seq());
    // Write locks change with every write of another workspace, which no watch event announces: while the policy locks
    // paths, the news (with the locks) is asked for again every LOCK_POLL.
    let mut last_news = std::time::Instant::now();
    while !gone() {
        if last_news.elapsed() >= LOCK_POLL {
            last_news = std::time::Instant::now();
            if read_news(d).get("lockRules").is_some_and(Value::is_object) {
                news_due.store(true, Ordering::Relaxed);
            }
        }
        // New requests (a hook ran) keep the process alive.
        let seen = (bg::request_of(&j.git_dir, Job::Publish).0, d.last_seq());
        if seen != last_seen_request {
            last_seen_request = seen;
            idle = std::time::Instant::now();
        }
        let published = publish_due(j, interval);
        if published {
            idle = std::time::Instant::now();
        }
        if stub.is_none() {
            match connect(j, Duration::from_secs(5)).await {
                Ok(s) => {
                    stub = Some(s);
                    pause = Duration::from_millis(200);
                }
                Err(e) => {
                    set_status(d, false, Some(&e));
                    ok_written = Some(false);
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(Duration::from_secs(1));
                    if idle.elapsed() >= linger() && d.pending().is_empty() {
                        return;
                    }
                    continue;
                }
            }
        }
        let s = stub.as_mut().expect("connected");
        // The watch: any event that may change this clone's news makes it ask again; a landing, fetch the target.
        if watch.as_ref().is_none_or(|w| w.is_finished()) {
            let mut ws = s.clone();
            let (nd, fd) = (news_due.clone(), fetch_due.clone());
            watch = Some(tokio::spawn(async move {
                let Ok(r) = ws.watch(pb::WatchRequest { from_revision: None, txns: vec![], events: vec!["invalidate".into(), "land".into(), "abort".into(), "expire".into()], filter: None }).await else { return };
                let mut stream = r.into_inner();
                while let Ok(Some(m)) = stream.message().await {
                    if let Some(pb::watch_response::Kind::Event(e)) = m.kind {
                        if e.event == "land" {
                            fd.store(true, Ordering::Relaxed);
                        }
                        nd.store(true, Ordering::Relaxed);
                    }
                }
            }));
            news_due.store(true, Ordering::Relaxed);
        }
        let mut failed: Option<String> = None;
        if !d.pending().is_empty() || published {
            match send(s, j, d).await {
                Ok(_) => news_due.store(false, Ordering::Relaxed),
                Err(e) => failed = Some(e),
            }
            idle = std::time::Instant::now();
        }
        if failed.is_none() && news_due.swap(false, Ordering::Relaxed) {
            match within("News", call_deadline(), s.news(pb::NewsRequest { workspace_id: j.workspace.id.clone() })).await {
                Ok(r) => store_news(d, Some(&r), &[]),
                Err(e) => failed = Some(e),
            }
        }
        // After a landing (the watch), or when the hook asked (an automatic sync waits for the target's tip).
        if fetch_due.swap(false, Ordering::Relaxed) || bg::pending(&j.git_dir, Job::Fetch) {
            bg::fetch_starts(&j.git_dir, mascc_stig_core::clock::wall_ms());
            if let Some(t) = &j.target {
                let deadline = mascc_stig_core::clock::wall_ms() + 30_000;
                if let Ok(_turn) = mascc_stig_git::clone::fetch_turn(&j.root.to_string_lossy(), deadline) {
                    if let Err(e) = mascc_stig_git::clone::fetch_target(&j.root.to_string_lossy(), t, deadline) {
                        log(j, &format!("fetching {t} after a landing: {e}"));
                    }
                }
            }
        }
        match failed {
            Some(e) => {
                set_status(d, false, Some(&e));
                ok_written = Some(false);
                stub = None;
                if let Some(w) = watch.take() {
                    w.abort();
                }
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(Duration::from_secs(1));
                continue;
            }
            None if ok_written != Some(true) => {
                set_status(d, true, None);
                ok_written = Some(true);
            }
            None => {}
        }
        if idle.elapsed() >= linger() && d.pending().is_empty() && !bg::pending(&j.git_dir, Job::Publish) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if let Some(w) = watch.take() {
        w.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A coordinator that takes the connection and never answers: `News` and `Forward` fail at their deadline, and the
    /// next try (a new connection, as the forwarding process makes after a failure) fails the same way, not for ever.
    #[test]
    fn a_call_to_a_coordinator_that_never_answers_fails_at_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("hung.sock");
        let listener = crate::serve::bind(&sock).unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = accepted.clone();
        std::thread::spawn(move || {
            let mut held = vec![];
            for c in listener.incoming().flatten() {
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                held.push(c); // kept open, never read nor answered
            }
        });
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let d = Duration::from_millis(300);
        let server = format!("unix:{}", sock.display());
        let connect = || connect_to(&server, None, None, Duration::from_secs(5));
        let started = std::time::Instant::now();
        let news = rt.block_on(async { within("News", d, connect().await?.news(pb::NewsRequest { workspace_id: "w".into() })).await });
        assert_eq!(news.expect_err("no answer"), "News: no answer within 300 ms");
        let forward = rt.block_on(async {
            within("Forward", d, connect().await?.forward(pb::ForwardRequest { workspace_id: "w".into(), events: vec![], published: None })).await
        });
        assert_eq!(forward.expect_err("no answer"), "Forward: no answer within 300 ms");
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2, "each try on a connection of its own");
    }
}
