//! Agent transcripts (--keep-transcripts): what the model saw. Codex's rollout files and
//! Claude's stream-json output are kept in the results directory (transcripts/), and read back for two questions: was a
//! delivered warning in the model's context, and what did the agent say next.
//!
//! Codex 0.163 writes a rollout (CODEX_HOME/sessions/YYYY/MM/DD/rollout-*.jsonl) unless run with --ephemeral. A hook's
//! additionalContext becomes its own line, a model input (a `developer` message whose
//! `internal_chat_message_metadata_passthrough.content_item_kinds` is `["hooks.additional_context"]`). Codex exec does
//! not persist hook start or end events, and a hook that ran past its timeout leaves nothing in the rollout.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::live_agent::Agent;
use crate::live_report::{js_len, js_slice, js_slice_end};

/// Codex's rollout files under a CODEX_HOME, oldest first (their paths start with the date and time).
pub fn rollout_files(home: &Path) -> Vec<PathBuf> {
    let dir = home.join("sessions");
    let mut rels: Vec<String> = Vec::new();
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                walk(&e.path(), &rel, out);
            }
            out.push(rel);
        }
    }
    walk(&dir, "", &mut rels);
    let re = Regex::new(r"^rollout-.*\.jsonl$").expect("regex");
    let mut files: Vec<String> = rels.into_iter().filter(|r| re.is_match(r.rsplit('/').next().unwrap_or(r))).collect();
    files.sort();
    files.into_iter().map(|f| dir.join(f)).collect()
}

/// The credentials a transcript must never contain: every long string in the auth.json of these CODEX_HOMEs (the
/// user's, and the run's private copy, which a token refresh may have changed), and API keys in the environment.
pub fn auth_secrets(homes: &[Option<&Path>]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) if js_len(s) >= 16 => {
                if !out.contains(s) {
                    out.push(s.clone());
                }
            }
            Value::Array(xs) => xs.iter().for_each(|x| walk(x, out)),
            Value::Object(m) => m.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    for home in homes.iter().flatten() {
        if let Ok(text) = fs::read_to_string(home.join("auth.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                walk(&v, &mut out);
            }
        }
    }
    for k in ["CODEX_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY"] {
        let v = std::env::var(k).unwrap_or_default();
        if js_len(&v) >= 16 && !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

/// Replace each secret with a marker. Rollouts hold no credentials; this checks that, and keeps a leak out of the
/// results. Returns the text and how many were redacted.
pub fn scrub(text: &str, secrets: &[String]) -> (String, usize) {
    let mut text = text.to_string();
    let mut redacted = 0;
    for s in secrets.iter().filter(|s| !s.is_empty()) {
        redacted += text.matches(s.as_str()).count();
        text = text.replace(s.as_str(), "[auth redacted]");
    }
    (text, redacted)
}

/// Write a transcript (scrubbed) to dest: (saved, redacted); not saved if there was nothing to write.
pub fn save_transcript(dest: &Path, text: &str, secrets: &[String]) -> std::io::Result<(bool, usize)> {
    if text.trim().is_empty() {
        return Ok((false, 0));
    }
    let (s, redacted) = scrub(text, secrets);
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(dest, s)?;
    Ok((true, redacted))
}

fn parse(transcript: &str) -> Vec<Option<Value>> {
    transcript
        .split('\n')
        .map(|l| if l.trim().is_empty() { None } else { serde_json::from_str::<Value>(l).ok().filter(Value::is_object) })
        .collect()
}

/// The strings of a message's content: each item's `keys` that are strings, and its own content (nested items, or a
/// string).
fn texts(content: Option<&Value>, keys: &[&str]) -> Vec<String> {
    match content {
        Some(Value::Array(items)) => items
            .iter()
            .flat_map(|c| {
                let mut out: Vec<String> = keys.iter().filter_map(|k| c.get(*k).and_then(Value::as_str).map(str::to_string)).collect();
                match c.get("content") {
                    Some(inner @ Value::Array(_)) => out.extend(texts(Some(inner), keys)),
                    Some(Value::String(s)) => out.push(s.clone()),
                    _ => {}
                }
                out
            })
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// The text given to the model as input, line by line. Codex: developer and user messages (hook additionalContext is a
/// developer message). Claude: the user turns of its stream-json (tool results and what hooks add to them).
fn input_text(agent: Agent, l: Option<&Value>) -> Option<String> {
    let l = l?;
    let p = l.get("payload");
    if agent == Agent::Codex {
        let p = p?;
        let ok = str_of(l, "type") == Some("response_item")
            && str_of(p, "type") == Some("message")
            && matches!(str_of(p, "role"), Some("developer") | Some("user"));
        return ok.then(|| texts(p.get("content"), &["text"]).join("\n"));
    }
    // Claude's session file: a hook's additionalContext is an attachment the model reads with the tool's result.
    if str_of(l, "type") == Some("attachment") {
        let a = l.get("attachment")?;
        let strings = |c: Option<&Value>| match c {
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>(),
            Some(Value::String(s)) => vec![s.clone()],
            _ => vec![],
        };
        return (str_of(a, "type") == Some("hook_additional_context")).then(|| strings(a.get("content")).join("\n"));
    }
    (str_of(l, "type") == Some("user")).then(|| texts(l.get("message").and_then(|m| m.get("content")), &["text"]).join("\n"))
}

/// The kept copy of a Claude run's session file (`~/.claude/projects/…/<session>.jsonl`), next to its transcript:
/// `transcripts/x.jsonl` → `transcripts/x.session.jsonl`.
pub fn session_file_of(transcript: &str) -> String {
    format!("{}.session.jsonl", transcript.strip_suffix(".jsonl").unwrap_or(transcript))
}

/// Claude's session file for the session of a stream-json output (its `init` line names the session), under `home`.
pub fn claude_session_file(home: &Path, stream_json: &str) -> Option<PathBuf> {
    let sid = stream_json.lines().find_map(|l| {
        let v: Value = serde_json::from_str(l).ok()?;
        (str_of(&v, "type") == Some("system")).then(|| str_of(&v, "session_id").map(str::to_string)).flatten()
    })?;
    let projects = home.join(".claude").join("projects");
    fs::read_dir(projects).ok()?.flatten().map(|d| d.path().join(format!("{sid}.jsonl"))).find(|p| p.is_file())
}

/// What the agent said: Codex's assistant messages and reasoning summaries; Claude's assistant text and thinking.
fn agent_text(agent: Agent, l: Option<&Value>) -> Option<String> {
    let l = l?;
    if agent == Agent::Codex {
        if str_of(l, "type") != Some("response_item") {
            return None;
        }
        let p = l.get("payload")?;
        if str_of(p, "type") == Some("message") && str_of(p, "role") == Some("assistant") {
            return Some(texts(p.get("content"), &["text"]).join("\n"));
        }
        if str_of(p, "type") == Some("reasoning") {
            return Some(texts(p.get("summary"), &["text"]).join("\n"));
        }
        return None;
    }
    (str_of(l, "type") == Some("assistant")).then(|| texts(l.get("message").and_then(|m| m.get("content")), &["text", "thinking"]).join("\n"))
}

/// Was a delivered warning given to the model? `(inContext, line)`: true when its text (or its first 80 characters) is
/// in a model input of the transcript; `nth`: the delivery's rank among this transcript's deliveries of the same text
/// (0 for the first), so a repeat delivery needs its own occurrence. False when Codex's transcript lacks it; None when
/// unknown (no transcript, or Claude's stream-json without it).
pub fn find_warning(agent: Agent, transcript: Option<&str>, message: &str, nth: usize) -> (Option<bool>, Option<usize>) {
    let Some(transcript) = transcript else { return (None, None) };
    let needle = js_slice(message, 0, 80);
    let mut seen = 0;
    for (i, l) in parse(transcript).iter().enumerate() {
        let Some(t) = input_text(agent, l.as_ref()) else { continue };
        let mut from = 0;
        while let Some(at) = t[from..].find(&needle).map(|k| k + from) {
            if seen == nth {
                return (Some(true), Some(i));
            }
            seen += 1;
            // indexOf(needle, at + 1): the next code point
            from = at + t[at..].chars().next().map(char::len_utf8).unwrap_or(1);
            if from > t.len() {
                break;
            }
        }
    }
    // Codex's rollout and Claude's session file have every model input: not there means not given.
    let session_file = || parse(transcript).iter().flatten().any(|l| l.get("sessionId").is_some() && str_of(l, "type").is_some());
    (if agent == Agent::Codex || session_file() { Some(false) } else { None }, None)
}

/// The agent's next message or reasoning summary after a transcript line, at most `max` characters; None if none.
pub fn next_agent_text(agent: Agent, transcript: &str, line: usize, max: usize) -> Option<String> {
    let ws = ws_re();
    for l in parse(transcript).iter().skip(line + 1) {
        let Some(t) = agent_text(agent, l.as_ref()) else { continue };
        let t = ws.replace_all(&t, " ").trim().to_string();
        if !t.is_empty() {
            return Some(if js_len(&t) > max { format!("{}…", js_slice(&t, 0, max - 1)) } else { t });
        }
    }
    None
}

fn ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").expect("regex"))
}

/// The hooks' configured timeout (ms) in a hooks.json: the shortest one of the events that deliver warnings; None if
/// none is set.
pub fn hook_timeout_ms(settings: &str) -> Option<f64> {
    let j: Value = serde_json::from_str(settings).ok()?;
    let mut ts: Vec<f64> = Vec::new();
    for e in ["PreToolUse", "PostToolUse", "SessionStart"] {
        for m in j.get("hooks").and_then(|h| h.get(e)).and_then(Value::as_array).into_iter().flatten() {
            for h in m.get("hooks").and_then(Value::as_array).into_iter().flatten() {
                if let Some(t) = h.get("timeout").and_then(Value::as_f64).filter(|t| *t > 0.0) {
                    ts.push(t);
                }
            }
        }
    }
    ts.into_iter().reduce(f64::min).map(|t| t * 1000.0)
}

/// Did the delivering hook reach its timeout (so the agent dropped its output)? None when either time is unknown.
pub fn hook_timed_out(hook_ms: Option<f64>, timeout_ms: Option<f64>) -> Option<bool> {
    Some(hook_ms? >= timeout_ms?)
}

/// A git command that the agent's sandbox did not let write: the command, and the error line it printed.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SandboxDenial {
    /// The transcript line of the command's output.
    pub line: usize,
    pub command: String,
    pub error: String,
}

/// The shell commands of a Codex tool call: `cmd` of exec_command (custom "exec" tool's script, or function arguments).
fn commands_of(p: &Value) -> Vec<String> {
    static CMD: OnceLock<Regex> = OnceLock::new();
    let cmd = CMD.get_or_init(|| Regex::new(r#"\bcmd\s*:\s*("(?:[^"\\]|\\.)*")"#).expect("regex"));
    match (str_of(p, "type"), p.get("input").and_then(Value::as_str), p.get("arguments").and_then(Value::as_str)) {
        (Some("custom_tool_call"), Some(input), _) => {
            let cmds: Vec<String> = cmd
                .captures_iter(input)
                .map(|m| serde_json::from_str::<String>(&m[1]).unwrap_or_else(|_| m[1].to_string()))
                .collect();
            if cmds.is_empty() {
                vec![input.to_string()]
            } else {
                cmds
            }
        }
        (Some("function_call"), _, Some(args)) => match serde_json::from_str::<Value>(args) {
            Ok(a) => {
                let c = a.get("cmd").filter(|c| !c.is_null()).or_else(|| a.get("command"));
                vec![match c {
                    Some(Value::Array(xs)) => xs.iter().map(js_string).collect::<Vec<_>>().join(" "),
                    Some(Value::String(s)) => s.clone(),
                    _ => args.to_string(),
                }]
            }
            Err(_) => vec![args.to_string()],
        },
        _ => Vec::new(),
    }
}

/// `String(v)` of a JSON value, as `Array.prototype.join` writes an element.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Number(n) => mascc_stig_core::json::js_number(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => b.to_string(),
        Value::Array(xs) => xs.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// Git commands that the sandbox denied in a Codex transcript: tool calls running git whose output has a sandbox error
/// ("Operation not permitted", "unable to lock", "denied locking"). Codex's workspace-write sandbox does this to git in
/// a linked workspace unless its git directories are writable (live_agent::git_writable_dirs). Empty for Claude.
pub fn sandbox_denials(agent: Agent, transcript: &str) -> Vec<SandboxDenial> {
    if agent != Agent::Codex {
        return Vec::new();
    }
    static DENIED: OnceLock<Regex> = OnceLock::new();
    static GIT: OnceLock<Regex> = OnceLock::new();
    static GITDIR: OnceLock<Regex> = OnceLock::new();
    let denied = DENIED.get_or_init(|| Regex::new(r"(?i)operation not permitted|unable to lock|denied locking").expect("regex"));
    let git = GIT.get_or_init(|| Regex::new(r"\bgit\b").expect("regex"));
    let gitdir = GITDIR.get_or_init(|| Regex::new(r"\.git/").expect("regex"));
    let mut calls: HashMap<String, Vec<String>> = HashMap::new();
    let mut out = Vec::new();
    for (i, l) in parse(transcript).iter().enumerate() {
        let Some(l) = l else { continue };
        if str_of(l, "type") != Some("response_item") {
            continue;
        }
        let Some(p) = l.get("payload") else { continue };
        let Some(call_id) = str_of(p, "call_id") else { continue };
        match str_of(p, "type") {
            Some("custom_tool_call") | Some("function_call") => {
                calls.insert(call_id.to_string(), commands_of(p));
            }
            Some("custom_tool_call_output") | Some("function_call_output") => {
                let output = match p.get("output") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(xs)) => texts(Some(&Value::Array(xs.clone())), &["text", "content"]).join("\n"),
                    Some(o) => texts(Some(&Value::Array(vec![o.clone()])), &["text", "content"]).join("\n"),
                    None => texts(Some(&Value::Array(vec![Value::Null])), &["text", "content"]).join("\n"),
                };
                let error = output.split('\n').find(|t| denied.is_match(t));
                let cmds = calls.get(call_id).cloned().unwrap_or_default();
                let gits: Vec<&String> = cmds.iter().filter(|c| git.is_match(c)).collect();
                if let Some(error) = error {
                    if !gits.is_empty() || gitdir.is_match(error) {
                        let joined = if gits.is_empty() { cmds.join("; ") } else { gits.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("; ") };
                        out.push(SandboxDenial { line: i, command: js_slice(&joined, 0, 200), error: js_slice(error.trim(), 0, 300) });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The last `n` UTF-16 units of a text (`text.slice(-n)`), re-exported for the agent runners.
pub fn tail(text: &str, n: usize) -> String {
    js_slice_end(text, n)
}

/// Distinct strings, in first-seen order (a JavaScript `Set` of strings).
pub fn distinct(xs: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    xs.into_iter().filter(|x| seen.insert(x.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(x: Value) -> String {
        serde_json::to_string(&x).unwrap()
    }
    fn developer(text: &str) -> String {
        line(json!({"type": "response_item", "payload": {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": text}],
            "internal_chat_message_metadata_passthrough": {"content_item_kinds": ["hooks.additional_context"]}}}))
    }
    const WARNING: &str = "pkg/h0.py: t1 changed h0 (renamed to h0_v2), uncommitted; your code calls h0 in pkg/m3.py. Bring main in once it lands.";
    const HEADER: &str = "mascc: changes by other agents that affect your work:";

    fn rollout() -> String {
        [
            line(json!({"type": "session_meta", "payload": {"id": "s1", "cwd": "/wt"}})),
            line(json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Add feat0 to pkg/m3.py"}]}})),
            line(json!({"type": "response_item", "payload": {"type": "function_call", "name": "exec_command", "arguments": "{\"cmd\":\"cat pkg/m3.py\"}", "call_id": "c1"}})),
            developer(&format!("{HEADER}\n- [warn] {WARNING}")),
            line(json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "c1", "output": "def f(x): ..."}})),
            line(json!({"type": "response_item", "payload": {"type": "reasoning", "summary": [], "encrypted_content": "x"}})),
            line(json!({"type": "response_item", "payload": {"type": "reasoning", "summary": [{"type": "summary_text", "text": format!("**Noting the rename**\n\nh0 is being renamed; I will keep calling h0 until it lands. {}", "x".repeat(400))}]}})),
            line(json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Continuing with the feature."}]}})),
        ]
        .join("\n")
            + "\n"
    }

    // TS: 'a warning is in context when its text is a model input in the Codex rollout, and not when only the hook saw it'
    #[test]
    fn a_warning_is_in_context_when_its_text_is_a_model_input() {
        let r = rollout();
        assert_eq!(find_warning(Agent::Codex, Some(&r), WARNING, 0), (Some(true), Some(3)));
        let other = format!("{} and then a different ending", js_slice(WARNING, 0, 80));
        assert_eq!(find_warning(Agent::Codex, Some(&r), &other, 0).0, Some(true), "the first 80 characters suffice");
        assert_eq!(find_warning(Agent::Codex, Some(&r), "pkg/h1.py: t2 changed h1 (a new parameter)", 0), (Some(false), None));
        let elsewhere = [
            line(json!({"type": "event_msg", "payload": {"type": "hook_completed", "run": {"entries": [{"text": WARNING}]}}})),
            line(json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "c1", "output": WARNING}})),
        ]
        .join("\n");
        assert_eq!(find_warning(Agent::Codex, Some(&elsewhere), WARNING, 0).0, Some(false));
        assert_eq!(find_warning(Agent::Codex, Some(&r), WARNING, 1).0, Some(false));
        let twice = format!("{r}{}\n", developer(WARNING));
        assert_eq!(find_warning(Agent::Codex, Some(&twice), WARNING, 1).0, Some(true));
        assert_eq!(find_warning(Agent::Codex, None, WARNING, 0).0, None);
        let cl = line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "ok"}]}}));
        assert_eq!(find_warning(Agent::Claude, Some(&cl), WARNING, 0).0, None);
        let cl = line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": [{"type": "text", "text": WARNING}]}]}}));
        assert_eq!(find_warning(Agent::Claude, Some(&cl), WARNING, 0).0, Some(true));
    }

    /// Claude's session file has what the hooks gave the model (an attachment per additionalContext): in context, or,
    /// when it is not there, not in context (stream-json alone cannot tell).
    #[test]
    fn a_warning_is_in_context_when_claudes_session_file_has_it() {
        let session = |content: &str| {
            [
                line(json!({"type": "user", "sessionId": "s1", "message": {"content": [{"type": "tool_result", "content": "ok"}]}})),
                line(json!({"type": "attachment", "sessionId": "s1", "attachment": {"type": "hook_additional_context", "content": [content], "hookEvent": "PostToolUse"}})),
                line(json!({"type": "assistant", "sessionId": "s1", "message": {"content": [{"type": "text", "text": "I'll merge main first."}]}})),
            ]
            .join("\n")
        };
        let with = session(&format!("[mascc] Warnings about parallel work in this repository:\n- [high] {WARNING}"));
        assert_eq!(find_warning(Agent::Claude, Some(&with), WARNING, 0), (Some(true), Some(1)));
        assert_eq!(next_agent_text(Agent::Claude, &with, 1, 300).as_deref(), Some("I'll merge main first."));
        assert_eq!(find_warning(Agent::Claude, Some(&session("something else")), WARNING, 0), (Some(false), None));
        assert_eq!(session_file_of("transcripts/warn+sync-seed1-t0-0.jsonl"), "transcripts/warn+sync-seed1-t0-0.session.jsonl");
        let dir = std::env::temp_dir().join(format!("mascc-bench-session-{}", std::process::id()));
        let proj = dir.join(".claude/projects/-tmp-wt");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("abc.jsonl"), &with).unwrap();
        let out = line(json!({"type": "system", "subtype": "init", "session_id": "abc"}));
        assert_eq!(claude_session_file(&dir, &out), Some(proj.join("abc.jsonl")));
        assert_eq!(claude_session_file(&dir, "{}"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    // TS: 'after the warning: the next reasoning summary or message, at most 300 characters'
    #[test]
    fn after_the_warning_the_next_reasoning_summary_or_message() {
        let r = rollout();
        let next = next_agent_text(Agent::Codex, &r, 3, 300).unwrap();
        assert!(next.starts_with("**Noting the rename** h0 is being renamed; I will keep calling h0 until it lands."), "{next}");
        assert_eq!(js_len(&next), 300);
        assert!(next.ends_with('…'));
        assert_eq!(next_agent_text(Agent::Codex, &r, 6, 300).as_deref(), Some("Continuing with the feature."));
        assert_eq!(next_agent_text(Agent::Codex, &r, 7, 300), None);
        let claude = [
            line(json!({"type": "user", "message": {"content": [{"type": "text", "text": WARNING}]}})),
            line(json!({"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": "The helper is renamed."}, {"type": "tool_use", "name": "Read"}]}})),
        ]
        .join("\n");
        assert_eq!(next_agent_text(Agent::Claude, &claude, 0, 300).as_deref(), Some("The helper is renamed."));
    }

    // TS: 'hook timeouts: from the hooks.json timeout (seconds), compared with the hook's own run time'
    #[test]
    fn hook_timeouts() {
        let hooks = |t: u32| {
            line(json!({"hooks": {"PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "mascc hook", "timeout": t}]}],
                "PostToolUse": [{"hooks": [{"type": "command", "command": "x", "timeout": 30}]}]}}))
        };
        assert_eq!(hook_timeout_ms(&hooks(10)), Some(10_000.0));
        assert_eq!(hook_timeout_ms("{\"hooks\":{}}"), None);
        assert_eq!(hook_timeout_ms("not json"), None);
        assert_eq!(hook_timed_out(Some(10_000.0), Some(10_000.0)), Some(true));
        assert_eq!(hook_timed_out(Some(9_999.0), Some(10_000.0)), Some(false));
        assert_eq!(hook_timed_out(None, Some(10_000.0)), None);
        assert_eq!(hook_timed_out(Some(50.0), None), None);
    }

    // TS: 'rollout files are found under sessions/, oldest first; credentials are scrubbed'
    #[test]
    fn rollout_files_and_credentials() {
        let home = tempfile::Builder::new().prefix("mascc-transcripts-test-").tempdir().unwrap();
        let h = home.path();
        assert!(rollout_files(h).is_empty());
        for d in ["2026/11/07", "2026/11/06"] {
            fs::create_dir_all(h.join("sessions").join(d)).unwrap();
        }
        fs::write(h.join("sessions/2026/11/07/rollout-2026-11-07T10-00-00-b.jsonl"), "").unwrap();
        fs::write(h.join("sessions/2026/11/06/rollout-2026-11-06T10-00-00-a.jsonl"), "").unwrap();
        fs::write(h.join("sessions/2026/11/06/other.jsonl"), "").unwrap();
        let names: Vec<String> = rollout_files(h).iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["rollout-2026-11-06T10-00-00-a.jsonl", "rollout-2026-11-07T10-00-00-b.jsonl"]);
        fs::write(h.join("auth.json"), line(json!({"auth_mode": "chatgpt", "tokens": {"id_token": "eyJ-id-token-0123456789", "refresh_token": "rt-0123456789abcdef"}}))).unwrap();
        let secrets = auth_secrets(&[Some(h), None]);
        assert!(secrets.contains(&"eyJ-id-token-0123456789".to_string()) && secrets.contains(&"rt-0123456789abcdef".to_string()));
        assert!(!secrets.contains(&"chatgpt".to_string()));
        assert_eq!(scrub("a eyJ-id-token-0123456789 b rt-0123456789abcdef", &secrets), ("a [auth redacted] b [auth redacted]".to_string(), 2));
        let r = rollout();
        assert_eq!(scrub(&r, &secrets), (r.clone(), 0));
    }

    // TS: 'sandboxDenials: git commands whose output has a sandbox error, from a Codex transcript'
    #[test]
    fn sandbox_denials_from_a_codex_transcript() {
        let text = include_str!("../tests/fixtures/codex-sandbox-denial.jsonl");
        let found = sandbox_denials(Agent::Codex, text);
        let got: Vec<(usize, &str)> = found.iter().map(|d| (d.line, d.command.as_str())).collect();
        assert_eq!(got, [(7, "git merge --autostash main"), (9, "git commit -qm feat")]);
        assert!(Regex::new(r"^fatal: update_ref failed for ref 'ORIG_HEAD'.*worktrees/wt-t2/ORIG_HEAD\.lock': Operation not permitted$").unwrap().is_match(&found[0].error), "{}", found[0].error);
        assert!(Regex::new(r"index\.lock': Operation not permitted$").unwrap().is_match(&found[1].error));
        assert!(sandbox_denials(Agent::Claude, text).is_empty());
        assert!(sandbox_denials(Agent::Codex, &rollout()).is_empty());
    }
}
