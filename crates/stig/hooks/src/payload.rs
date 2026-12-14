//! The hook's payloads and answers: which harness sent an event (spec/hooks.md §8), the Codex adapter
//! (its payload mapped onto Claude Code's shape, and the answer adapted to what Codex accepts), and the JSON text the
//! store keeps (`JSON.stringify` of truncated values: UTF-16 lengths, lone surrogates written as `\uXXXX`).

use mascc_stig_core::types::HOOK_KINDS;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::OnceLock;

/// The harness named by `--agent <kind>` / `--agent=<kind>`, else `MASCC_HARNESS`. `kind` is None when neither is
/// given (the payload is guessed); `unknown` names a value that is not a harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Harness {
    pub kind: Option<&'static str>,
    pub unknown: Option<String>,
}

pub fn harness_from_args(args: &[String], env_harness: Option<&str>) -> Harness {
    let v: Option<String> = match args.iter().position(|a| a == "--agent") {
        Some(i) => Some(args.get(i + 1).cloned().unwrap_or_default()),
        None => args.iter().find_map(|a| a.strip_prefix("--agent=").map(str::to_string)).or_else(|| env_harness.map(str::to_string)),
    };
    match v {
        None => Harness { kind: None, unknown: None },
        Some(v) if v.is_empty() => Harness { kind: None, unknown: Some(String::new()) },
        Some(v) => match HOOK_KINDS.iter().find(|k| **k == v) {
            Some(k) => Harness { kind: Some(k), unknown: None },
            None => Harness { kind: None, unknown: Some(v) },
        },
    }
}

/// The harness from the command line alone, Claude Code when not given.
pub fn agent_from_args(args: &[String]) -> &'static str {
    harness_from_args(args, None).kind.unwrap_or("claude-code")
}

/// The fallback guess for hook commands without `--agent`: Codex payloads have a null transcript_path, a turn_id,
/// `exec-` tool ids or apply_patch.
pub fn agent_from_payload(p: &Value, fallback: &'static str) -> &'static str {
    let codex = fallback == "codex"
        || p.get("transcript_path") == Some(&Value::Null)
        || p.get("turn_id").is_some_and(Value::is_string)
        || p.get("tool_use_id").and_then(Value::as_str).is_some_and(|t| t.starts_with("exec-"))
        || p.get("tool_name").and_then(Value::as_str) == Some("apply_patch");
    if codex {
        "codex"
    } else {
        fallback
    }
}

/// Map an agent's payload onto the canonical (Claude-Code-shaped) one: Codex's `turn_id` is the `prompt_id`.
pub fn normalize_payload(p: &mut Value, agent: &str) {
    if agent != "codex" {
        return;
    }
    let Some(o) = p.as_object_mut() else { return };
    let has_prompt = o.get("prompt_id").is_some_and(js_truthy);
    if let Some(Value::String(t)) = o.get("turn_id").cloned() {
        if !has_prompt {
            o.insert("prompt_id".into(), Value::String(t));
        }
    }
}

/// JavaScript truthiness of a JSON value.
pub fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// The answer's `hookSpecificOutput` (key order as the TypeScript build builds it).
pub type Answer = Map<String, Value>;

/// `{ ...prev, hookEventName: event, additionalContext: prev's text, a blank line, then text }` (or text alone).
pub fn append_context(prev: Option<Answer>, event: &str, text: &str) -> Answer {
    let mut out = prev.unwrap_or_default();
    let joined = match out.get("additionalContext").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(p) => format!("{p}\n\n{text}"),
        None => text.to_string(),
    };
    out.insert("hookEventName".into(), Value::String(event.into()));
    out.insert("additionalContext".into(), Value::String(joined));
    out
}

fn bring_in() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"git merge --autostash|\brebase onto\b|\binto your workspace\b").unwrap())
}

/// Codex's sandbox can deny git its own data in a workspace: then the agent must say so, not go on.
pub const CODEX_GIT_DENIED: &str =
    "If git cannot write here (a sandbox error such as \"Operation not permitted\" or \"unable to lock\"), tell the user, and do not continue against the old code.";

/// Adapt the answer to what the agent accepts. Codex fails a hook run that answers `ask` (it becomes a deny); Codex
/// warnings that ask the agent to bring the target in also say what to do when its sandbox stops git.
pub fn adapt_output(o: Option<Answer>, agent: &str) -> Option<Answer> {
    let mut h = o?;
    if agent != "codex" {
        return Some(h);
    }
    if h.get("permissionDecision").and_then(Value::as_str) == Some("ask") {
        h.insert("permissionDecision".into(), Value::String("deny".into()));
        let reason = h.get("permissionDecisionReason").and_then(Value::as_str).unwrap_or("").to_string();
        let text = format!(
            "Approval required by the repository's mascc policy (Codex hooks can't ask, so this is a deny; ask the user to approve). {reason}"
        );
        h.insert("permissionDecisionReason".into(), Value::String(mascc_stig_lang::js::trim(&text).to_string()));
    }
    if let Some(ctx) = h.get("additionalContext").and_then(Value::as_str).filter(|c| !c.is_empty()) {
        if bring_in().is_match(ctx) && !ctx.contains(CODEX_GIT_DENIED) {
            let t = format!("{ctx}\n{CODEX_GIT_DENIED}");
            h.insert("additionalContext".into(), Value::String(t));
        }
    }
    Some(h)
}

/// The answer as the hook prints it: `{"hookSpecificOutput": …}`, no newline.
pub fn answer_text(a: &Answer) -> String {
    let mut o = Map::new();
    o.insert("hookSpecificOutput".into(), Value::Object(a.clone()));
    mascc_stig_core::json::stringify(&Value::Object(o))
}

/// The answer for a host (`MASCC_ANSWER=full`, spec/hooks.md "The answer for a host"): `hookSpecificOutput` as
/// [`answer_text`] has it (absent when there is none), and beside it `"mascc": {"warnings": [...]}`, always.
pub fn answer_text_full(a: Option<&Answer>, warnings: Vec<Value>) -> String {
    let mut o = Map::new();
    if let Some(a) = a {
        o.insert("hookSpecificOutput".into(), Value::Object(a.clone()));
    }
    let mut m = Map::new();
    m.insert("warnings".into(), Value::Array(warnings));
    o.insert("mascc".into(), Value::Object(m));
    mascc_stig_core::json::stringify(&Value::Object(o))
}

// ---- JSON text as the TypeScript build stores it

/// A lone surrogate left by cutting a string inside a surrogate pair, kept until [`js_json`] writes it as `\uXXXX`.
const LONE: char = '\u{10FFFE}';

/// The first `units` UTF-16 code units of `s`, as JavaScript's `slice(0, units)`: a cut inside a surrogate pair keeps
/// the lone high surrogate (written by [`js_json`] as `\uXXXX`, as `JSON.stringify` writes it).
pub fn js_slice(s: &str, units: usize) -> String {
    let mut out = String::new();
    let mut n = 0;
    for c in s.chars() {
        let w = c.len_utf16();
        if n + w > units {
            if n < units {
                let mut buf = [0u16; 2];
                c.encode_utf16(&mut buf);
                out.push_str(&format!("{LONE}{:04x}{LONE}", buf[0]));
            }
            break;
        }
        out.push(c);
        n += w;
    }
    out
}

/// Deep copy with every string longer than `max` (UTF-16 units) cut to `max` plus a marker (src/sdk.ts
/// truncateStrings).
pub fn truncate_strings(v: &Value, max: usize) -> Value {
    match v {
        Value::String(s) => {
            let len = mascc_stig_lang::js::utf16_len(s);
            if len > max {
                Value::String(format!("{}…[+{} chars]", js_slice(s, max), len - max))
            } else {
                v.clone()
            }
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| truncate_strings(x, max)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), truncate_strings(x, max))).collect()),
        _ => v.clone(),
    }
}

/// `JSON.stringify(v)`, with the lone surrogates [`js_slice`] left written as `\uXXXX`.
pub fn js_json(v: &Value) -> String {
    let s = mascc_stig_core::json::stringify(v);
    if !s.contains(LONE) {
        return s;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new("\u{10FFFE}([0-9a-f]{4})\u{10FFFE}").unwrap()).replace_all(&s, "\\u$1").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn harness() {
        assert_eq!(harness_from_args(&args(&["--agent", "codex"]), Some("claude-code")).kind, Some("codex"));
        assert_eq!(harness_from_args(&args(&["--agent=claude-code"]), None).kind, Some("claude-code"));
        assert_eq!(harness_from_args(&args(&[]), Some("codex")).kind, Some("codex"));
        assert_eq!(harness_from_args(&args(&[]), Some("generic")).kind, Some("generic"));
        assert_eq!(harness_from_args(&args(&[]), None), Harness { kind: None, unknown: None });
        assert_eq!(harness_from_args(&args(&["--agent"]), None).unknown.as_deref(), Some(""));
        assert_eq!(harness_from_args(&args(&["--agent", "gemini"]), None).unknown.as_deref(), Some("gemini"));
        assert_eq!(agent_from_args(&args(&[])), "claude-code");
    }

    #[test]
    fn guess() {
        assert_eq!(agent_from_payload(&json!({ "transcript_path": null }), "claude-code"), "codex");
        assert_eq!(agent_from_payload(&json!({ "turn_id": "t" }), "claude-code"), "codex");
        assert_eq!(agent_from_payload(&json!({ "tool_use_id": "exec-1" }), "claude-code"), "codex");
        assert_eq!(agent_from_payload(&json!({ "tool_name": "apply_patch" }), "claude-code"), "codex");
        assert_eq!(agent_from_payload(&json!({ "transcript_path": "/t", "tool_use_id": "toolu_1" }), "claude-code"), "claude-code");
        let mut p = json!({ "turn_id": "t1" });
        normalize_payload(&mut p, "codex");
        assert_eq!(p["prompt_id"], "t1");
    }

    #[test]
    fn codex_answers() {
        let mut a = Answer::new();
        a.insert("hookEventName".into(), json!("PreToolUse"));
        a.insert("permissionDecision".into(), json!("ask"));
        a.insert("permissionDecisionReason".into(), json!("leased"));
        let o = adapt_output(Some(a.clone()), "codex").unwrap();
        assert_eq!(o["permissionDecision"], "deny");
        assert_eq!(
            o["permissionDecisionReason"],
            "Approval required by the repository's mascc policy (Codex hooks can't ask, so this is a deny; ask the user to approve). leased"
        );
        assert_eq!(adapt_output(Some(a), "claude-code").unwrap()["permissionDecision"], "ask");
        let b = append_context(None, "PostToolUse", "run `git merge --autostash main`");
        let o = adapt_output(Some(b), "codex").unwrap();
        assert_eq!(o["additionalContext"], format!("run `git merge --autostash main`\n{CODEX_GIT_DENIED}"));
        assert_eq!(adapt_output(Some(o.clone()), "codex").unwrap(), o);
        assert!(answer_text(&o).starts_with("{\"hookSpecificOutput\":{\"hookEventName\":\"PostToolUse\""));
    }

    #[test]
    fn truncation_counts_utf16() {
        assert_eq!(truncate_strings(&json!({ "a": "abcdef", "b": [1, "xy"] }), 4), json!({ "a": "abcd…[+2 chars]", "b": [1, "xy"] }));
        // An emoji is two units: a cut inside it leaves the lone high surrogate, as JSON.stringify writes it.
        let v = truncate_strings(&json!("a😀b"), 2);
        assert_eq!(js_json(&v), "\"a\\ud83d…[+2 chars]\"");
        assert_eq!(js_json(&truncate_strings(&json!("é😀"), 3)), "\"é😀\"");
    }
}
