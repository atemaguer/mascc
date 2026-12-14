//! `mascc hook --agent generic` (spec/hooks.md §12): a harness-neutral event for a host that normalises its
//! harnesses' events itself. One small JSON object per call (spec/schemas/hook-generic-input.json) is checked, mapped
//! onto the Claude Code events that mean the same (one per path of a read, write or search), and each runs through the
//! hook unchanged; the answers are merged into one structured answer (spec/schemas/hook-generic-answer.json).
//!
//! Bad input is the host's bug, not the agent's: one line on stderr and exit 2 (the other harnesses' hooks never fail).

use crate::hook::{run_text, Started};
use crate::serve::HookOutput;
use serde_json::{json, Map, Value};
use std::path::Path;

/// The harness kind of this adapter (`--agent generic`, `MASCC_HARNESS=generic`).
pub const KIND: &str = "generic";
/// The events, and the Claude Code event each is.
const EVENTS: &[(&str, &str)] = &[
    ("start", "SessionStart"),
    ("prompt", "UserPromptSubmit"),
    ("pre", "PreToolUse"),
    ("post", "PostToolUse"),
    ("batch", "PostToolBatch"),
    ("stop", "Stop"),
    ("end", "SessionEnd"),
];
const TOOLS: &[&str] = &["read", "write", "exec", "search", "other"];
/// A read without `lines`: the whole file (Claude Code's Read stops at 2000 lines; a host's read does not).
pub const WHOLE_FILE: i64 = 1_000_000_000;
/// The separator of a call's id and a path's index when the call has several paths (`<call>#<n>`, from 1).
pub const PART: char = '#';
/// The payload field that carries a generic event's `harness` to the hook (read only for this kind).
pub const HARNESS_FIELD: &str = "mascc_harness";
/// The longest `harness`, in characters.
const HARNESS_MAX: usize = 40;
/// The payload field that carries a `post`'s `state` (the work's files against its base, as its host reports them:
/// mascc-stig-git `hoststate`) to the hook, on the event's first part; read only for a work with no directory.
pub const STATE_FIELD: &str = "mascc_state";
/// The payload field that carries the version (blob id) a `read` part read (`versions`), or null.
pub const VERSION_FIELD: &str = "mascc_version";

/// The session id a generic `session` is recorded as: a `/` in a Claude Code session id names a subagent
/// (`<session>/<agent>`), and the generic shape has none, so `%` and `/` are escaped (`%25`, `%2F`).
pub fn session_id(session: &str) -> String {
    session.replace('%', "%25").replace('/', "%2F")
}

/// `mascc hook --agent generic`: the event in `text`, handled as the Claude Code events it maps to.
pub fn run(args: &[String], text: &str, cwd: &Path, started: &Started) -> HookOutput {
    let (event, payloads) = match translate(text) {
        Ok(t) => t,
        Err(e) => return HookOutput { code: 2, stderr: format!("mascc hook: bad generic event: {e}\n"), ..Default::default() },
    };
    let mut outs = Vec::with_capacity(payloads.len());
    for p in &payloads {
        let out = run_text(args, &mascc_stig_core::json::stringify(p), cwd, started, true);
        if out.code != 0 {
            // MASCC_STRICT: the repository or workspace named is not there. Its line, nothing on stdout.
            return HookOutput { stdout: String::new(), ..out };
        }
        outs.push(out);
    }
    let mut out = HookOutput { stdout: merge(event, &outs), ..Default::default() };
    out.stderr = outs.iter().map(|o| o.stderr.as_str()).collect();
    out
}

/// The answers of the mapped events as one: `{"warnings", "context", "decision"?, "reason"?}`.
fn merge(event: &str, outs: &[HookOutput]) -> String {
    let (mut warnings, mut contexts, mut decision, mut reason) = (Vec::new(), Vec::new(), None::<String>, None::<String>);
    for o in outs {
        let Ok(Value::Object(a)) = serde_json::from_str::<Value>(&o.stdout) else { continue };
        if let Some(w) = a.get("mascc").and_then(|m| m.get("warnings")).and_then(Value::as_array) {
            warnings.extend(w.iter().cloned());
        }
        let Some(h) = a.get("hookSpecificOutput") else { continue };
        if let Some(c) = h.get("additionalContext").and_then(Value::as_str).filter(|c| !c.is_empty()) {
            contexts.push(c.to_string());
        }
        // The strongest decision of the parts: deny, then ask.
        if let Some(d @ ("deny" | "ask")) = h.get("permissionDecision").and_then(Value::as_str) {
            if decision.as_deref() != Some("deny") {
                decision = Some(d.to_string());
                reason = h.get("permissionDecisionReason").and_then(Value::as_str).map(str::to_string);
            }
        }
    }
    let mut o = Map::new();
    o.insert("warnings".into(), Value::Array(warnings));
    o.insert("context".into(), json!(contexts.join("\n\n")));
    if event == "pre" {
        o.insert("decision".into(), json!(decision.as_deref().unwrap_or("allow")));
        if decision.is_some() {
            o.insert("reason".into(), json!(reason.unwrap_or_default()));
        }
    }
    mascc_stig_core::json::stringify(&Value::Object(o))
}

/// The event's name and the Claude Code payloads it maps to, or what is wrong with it (one line).
pub fn translate(text: &str) -> Result<(&'static str, Vec<Value>), String> {
    if text.trim().is_empty() {
        return Err("no event on stdin".into());
    }
    let v: Value = serde_json::from_str(text).map_err(|e| format!("not JSON ({e})"))?;
    let Value::Object(g) = v else { return Err("not a JSON object".into()) };
    let f = Fields(&g);
    let names = || EVENTS.iter().map(|e| e.0).collect::<Vec<_>>().join(", ");
    let event = match g.get("event") {
        None => return Err(format!("`event` is missing (one of {})", names())),
        Some(Value::String(s)) => EVENTS.iter().find(|e| e.0 == s).ok_or_else(|| format!("`event` is {} (expected one of {})", Value::String(s.clone()), names()))?,
        Some(_) => return Err(format!("`event` is not a string (one of {})", names())),
    };
    let session = f.str("session")?.filter(|s| !s.is_empty()).ok_or("`session` is missing or empty")?;
    let harness = match f.str("harness")? {
        Some(h) if h.is_empty() || h.chars().count() > HARNESS_MAX || h.chars().any(char::is_control) => {
            return Err(format!("`harness` must be 1 to {HARNESS_MAX} printable characters"))
        }
        h => h,
    };
    let mut base = Map::new();
    base.insert("hook_event_name".into(), json!(event.1));
    base.insert("session_id".into(), json!(session_id(session)));
    if let Some(h) = harness {
        base.insert(HARNESS_FIELD.into(), json!(h));
    }
    if let Some(cwd) = f.str("cwd")? {
        base.insert("cwd".into(), json!(cwd));
    }
    if let Some(t) = f.str("turn")? {
        base.insert("prompt_id".into(), json!(t));
    }
    let payloads = match event.0 {
        "pre" | "post" => tool_payloads(&f, event.0, base)?,
        "batch" => {
            if let Some(calls) = f.strs("calls")? {
                base.insert("tool_calls".into(), Value::Array(calls.iter().map(|c| json!({ "tool_use_id": c })).collect()));
            }
            vec![Value::Object(base)]
        }
        "start" => {
            base.insert("source".into(), json!("startup"));
            vec![Value::Object(base)]
        }
        "end" => {
            if let Some(r) = f.str("reason")? {
                base.insert("reason".into(), json!(r));
            }
            vec![Value::Object(base)]
        }
        _ => vec![Value::Object(base)],
    };
    Ok((event.0, payloads))
}

/// A tool event's payloads: one per path of a read, write or search with paths, else one.
fn tool_payloads(f: &Fields, event: &str, base: Map<String, Value>) -> Result<Vec<Value>, String> {
    let tool = match f.str("tool")? {
        Some(t) if TOOLS.contains(&t) => t,
        Some(t) => return Err(format!("`tool` is {} (expected one of {})", json!(t), TOOLS.join(", "))),
        None => return Err(format!("`tool` is missing (one of {})", TOOLS.join(", "))),
    };
    let call = f.str("call")?.filter(|c| !c.is_empty());
    let name = f.str("name")?;
    let ok = match f.0.get("ok") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("`ok` is not a boolean".into()),
    };
    let output = f.str("output")?;
    let paths = f.strs("paths")?;
    if paths.as_ref().is_some_and(|p| p.iter().any(String::is_empty)) {
        return Err("`paths` has an empty path".into());
    }
    let lines = f.lines(paths.as_ref().map_or(0, Vec::len))?;
    let versions = f.versions(paths.as_ref().map_or(0, Vec::len))?;
    if versions.is_some() && tool != "read" {
        return Err("`versions` goes with a read (the blob each path was read at)".into());
    }
    let state = match f.0.get("state") {
        None | Some(Value::Null) => None,
        Some(_) if event != "post" => return Err("`state` goes with a post (the work's files after the call)".into()),
        Some(v) => Some(mascc_stig_git::hoststate::parse(v)?),
    };
    // (tool_name, tool_input, tool_response) of each part.
    let mut parts: Vec<(String, Map<String, Value>, Value)> = Vec::new();
    match tool {
        "read" | "write" => {
            let paths = paths.filter(|p| !p.is_empty()).ok_or_else(|| format!("a {tool} needs `paths` (one or more)"))?;
            for (i, p) in paths.iter().enumerate() {
                let mut input = Map::new();
                input.insert("file_path".into(), json!(p));
                if tool == "read" {
                    match lines.as_ref().and_then(|l| l[i]) {
                        Some((s, e)) => {
                            input.insert("offset".into(), json!(s));
                            input.insert("limit".into(), json!(e - s + 1));
                        }
                        None => {
                            input.insert("limit".into(), json!(WHOLE_FILE));
                        }
                    }
                }
                parts.push((if tool == "read" { "Read" } else { "Write" }.into(), input, json!({})));
            }
        }
        "exec" => {
            let command = f.str("command")?.filter(|c| !c.trim().is_empty()).ok_or("an exec needs `command` (the shell text)")?;
            let mut input = Map::new();
            input.insert("command".into(), json!(command));
            // Codex's apply_patch run as a command (`apply_patch <<'EOF'`): its envelope names the files it writes.
            let patch = mascc_stig_core::patch::patch_text(&Value::Object(input.clone())).is_some_and(|t| !mascc_stig_core::patch::parse_patch(&t).is_empty());
            let tool_name = if patch { "apply_patch" } else { "Bash" };
            parts.push((tool_name.into(), input, json!({ "stdout": output.unwrap_or(""), "stderr": "", "interrupted": false })));
        }
        "search" => {
            let pattern = f.str("pattern")?.ok_or("a search needs `pattern`")?;
            let glob = f.str("glob")?;
            let found = f.strs("found")?.unwrap_or_default();
            let roots: Vec<Option<String>> = match paths {
                Some(p) if !p.is_empty() => p.into_iter().map(Some).collect(),
                _ => vec![None],
            };
            let cwd = f.str("cwd")?.unwrap_or("");
            let resolve = |p: &str| mascc_stig_lang::extract::resolve(if cwd.is_empty() { "/" } else { cwd }, p);
            let under = |file: &str, root: &str| {
                let (file, root) = (resolve(file), resolve(root));
                file == root || file.starts_with(&format!("{}/", root.trim_end_matches('/')))
            };
            for (i, root) in roots.iter().enumerate() {
                // Each search root gets the files found under it; a file under none goes to the first.
                let mine: Vec<&String> = found
                    .iter()
                    .filter(|file| match root {
                        None => true,
                        Some(r) => under(file, r) || (i == 0 && !roots.iter().flatten().any(|o| under(file, o))),
                    })
                    .collect();
                let mut input = Map::new();
                input.insert("pattern".into(), json!(pattern));
                if let Some(r) = root {
                    input.insert("path".into(), json!(r));
                }
                if let Some(g) = glob {
                    input.insert("glob".into(), json!(g));
                }
                input.insert("output_mode".into(), json!("files_with_matches"));
                parts.push(("Grep".into(), input, json!({ "mode": "files_with_matches", "filenames": mine, "numFiles": mine.len() })));
            }
        }
        _ => {
            // A tool mascc knows nothing of may have written anything: it is watched as a shell command mascc can't
            // follow is (its pre notes the workspace's state; its post diffs what changed), whatever its name.
            let mut input = Map::new();
            input.insert(mascc_stig_lang::extract::UNSEEN.into(), json!(true));
            parts.push((name.filter(|n| !n.is_empty()).unwrap_or("other").to_string(), input, json!({})))
        }
    }
    let n = parts.len();
    Ok(parts
        .into_iter()
        .enumerate()
        .map(|(i, (tool_name, mut input, response))| {
            if let (Some(nm), false) = (name, tool == "other") {
                input.insert("name".into(), json!(nm));
            }
            let mut p = base.clone();
            p.insert("tool_name".into(), json!(tool_name));
            p.insert("tool_input".into(), Value::Object(input));
            if let Some(c) = call {
                p.insert("tool_use_id".into(), json!(if n == 1 { c.to_string() } else { format!("{c}{PART}{}", i + 1) }));
            }
            if let Some(v) = versions.as_ref().map(|v| v[i].clone()) {
                p.insert(VERSION_FIELD.into(), json!(v));
            }
            // The state goes with the first part; the others say it went (their writes are in it).
            if let Some(st) = &state {
                p.insert(STATE_FIELD.into(), if i == 0 { serde_json::to_value(st).unwrap_or(Value::Null) } else { Value::Null });
            }
            if event == "post" && ok {
                p.insert("tool_response".into(), response);
            } else if event == "post" {
                p.insert("hook_event_name".into(), json!("PostToolUseFailure"));
                p.insert("error".into(), json!(output.filter(|o| !o.is_empty()).unwrap_or("failed")));
            }
            Value::Object(p)
        })
        .collect())
}

/// A read's lines: `(start, end)`, 1-based, inclusive.
type Lines = (i64, i64);

/// The known fields of the event: a field of the wrong type is an error; a missing or null one is None.
struct Fields<'a>(&'a Map<String, Value>);

impl Fields<'_> {
    fn str(&self, k: &str) -> Result<Option<&str>, String> {
        match self.0.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(format!("`{k}` is not a string")),
        }
    }

    fn strs(&self, k: &str) -> Result<Option<Vec<String>>, String> {
        match self.0.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(a)) => a.iter().map(|x| x.as_str().map(str::to_string).ok_or_else(|| format!("`{k}` has an item that is not a string"))).collect::<Result<_, _>>().map(Some),
            Some(_) => Err(format!("`{k}` is not an array of strings")),
        }
    }

    /// `versions`: one item per path, null or the blob id it was read at.
    fn versions(&self, paths: usize) -> Result<Option<Vec<Option<String>>>, String> {
        let a = match self.0.get("versions") {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Array(a)) => a,
            Some(_) => return Err("`versions` is not an array (one item per path)".into()),
        };
        if a.len() != paths {
            return Err(format!("`versions` has {} items for {paths} paths", a.len()));
        }
        let oid = |s: &str| (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        a.iter()
            .map(|v| match v {
                Value::Null => Ok(None),
                Value::String(s) if oid(s) => Ok(Some(s.clone())),
                _ => Err("`versions` has an item that is neither null nor a blob id (40 or 64 lowercase hex digits)".into()),
            })
            .collect::<Result<_, _>>()
            .map(Some)
    }

    /// `lines`: one item per path, null or `[start, end]` (1-based, inclusive, start <= end).
    fn lines(&self, paths: usize) -> Result<Option<Vec<Option<Lines>>>, String> {
        let a = match self.0.get("lines") {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Array(a)) => a,
            Some(_) => return Err("`lines` is not an array (one item per path)".into()),
        };
        if a.len() != paths {
            return Err(format!("`lines` has {} items for {paths} paths", a.len()));
        }
        a.iter()
            .map(|r| match r {
                Value::Null => Ok(None),
                Value::Array(se) if se.len() == 2 => match (se[0].as_i64(), se[1].as_i64()) {
                    (Some(s), Some(e)) if s >= 1 && s <= e => Ok(Some((s, e))),
                    _ => Err("`lines` has a range that is not [start, end] with 1 <= start <= end".into()),
                },
                _ => Err("`lines` has an item that is neither null nor [start, end]".into()),
            })
            .collect::<Result<_, _>>()
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(v: Value) -> Result<(&'static str, Vec<Value>), String> {
        translate(&v.to_string())
    }

    #[test]
    fn maps_tool_events_onto_claude_code_payloads() {
        let (_, p) = t(json!({"event": "pre", "session": "s", "call": "c1", "tool": "read", "paths": ["a.py", "b.py"], "lines": [[3, 7], null], "cwd": "/w", "x": 1})).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0], json!({"hook_event_name": "PreToolUse", "session_id": "s", "cwd": "/w", "tool_name": "Read", "tool_input": {"file_path": "a.py", "offset": 3, "limit": 5}, "tool_use_id": "c1#1"}));
        assert_eq!(p[1]["tool_input"], json!({"file_path": "b.py", "limit": WHOLE_FILE}));
        let (_, p) = t(json!({"event": "post", "session": "s", "call": "c2", "tool": "exec", "name": "shell", "command": "cat a.py", "output": "x"})).unwrap();
        assert_eq!(p[0]["tool_name"], "Bash");
        assert_eq!(p[0]["tool_use_id"], "c2");
        assert_eq!(p[0]["tool_input"], json!({"command": "cat a.py", "name": "shell"}));
        assert_eq!(p[0]["tool_response"]["stdout"], "x");
        let (_, p) = t(json!({"event": "post", "session": "s", "tool": "write", "paths": ["a.py"], "ok": false})).unwrap();
        assert_eq!((p[0]["hook_event_name"].as_str(), p[0]["error"].as_str(), p[0].get("tool_use_id")), (Some("PostToolUseFailure"), Some("failed"), None));
        let (_, p) = t(json!({"event": "post", "session": "s", "tool": "search", "pattern": "foo", "paths": ["src", "lib"], "found": ["src/a.py", "lib/b.py", "x.py"], "cwd": "/w"})).unwrap();
        assert_eq!(p[0]["tool_response"]["filenames"], json!(["src/a.py", "x.py"]));
        assert_eq!(p[1]["tool_response"]["filenames"], json!(["lib/b.py"]));
        let (_, p) = t(json!({"event": "pre", "session": "s", "tool": "other", "name": "web_fetch"})).unwrap();
        assert_eq!((p[0]["tool_name"].as_str(), &p[0]["tool_input"]), (Some("web_fetch"), &json!({"mascc_unseen": true})));
        let (_, p) = t(json!({"event": "batch", "session": "s", "calls": ["c1"]})).unwrap();
        assert_eq!(p[0], json!({"hook_event_name": "PostToolBatch", "session_id": "s", "tool_calls": [{"tool_use_id": "c1"}]}));
    }

    #[test]
    fn a_session_is_never_a_subagent_and_the_harness_and_an_apply_patch_command_are_carried() {
        let (_, p) = t(json!({"event": "prompt", "session": "builder/work/1%", "harness": "Cursor"})).unwrap();
        assert_eq!((p[0]["session_id"].as_str(), p[0][HARNESS_FIELD].as_str()), (Some("builder%2Fwork%2F1%25"), Some("Cursor")));
        let patch = "apply_patch <<'EOF'\n*** Begin Patch\n*** Update File: a.py\n@@\n-x\n+y\n*** End Patch\nEOF";
        let (_, p) = t(json!({"event": "pre", "session": "s", "tool": "exec", "command": patch})).unwrap();
        assert_eq!((p[0]["tool_name"].as_str(), p[0]["tool_input"]["command"].as_str()), (Some("apply_patch"), Some(patch)));
        let (_, p) = t(json!({"event": "pre", "session": "s", "tool": "exec", "command": "echo '*** Begin Patch'"})).unwrap();
        assert_eq!(p[0]["tool_name"], "Bash", "no file in it: a shell command");
    }

    #[test]
    fn a_post_carries_the_works_state_and_a_read_its_versions() {
        let (b0, b1) = ("1111111111111111111111111111111111111111", "2222222222222222222222222222222222222222");
        let st = json!([{"path": "a.py", "base": b0, "blob": b1, "hunks": [[2, 1, 2, 3]]}]);
        let (_, p) = t(json!({"event": "post", "session": "s", "call": "c", "tool": "write", "paths": ["a.py", "b.py"], "state": st})).unwrap();
        assert_eq!(p[0][STATE_FIELD], st, "on the first part only");
        assert_eq!(p[1].get(STATE_FIELD), Some(&Value::Null), "the others: it went with the first");
        let (_, p) = t(json!({"event": "post", "session": "s", "tool": "read", "paths": ["a.py", "b.py"], "versions": [b1, null]})).unwrap();
        assert_eq!((p[0][VERSION_FIELD].as_str(), &p[1][VERSION_FIELD]), (Some(b1), &Value::Null));
    }

    #[test]
    fn bad_input_is_one_line() {
        for (v, want) in [
            (json!([1]), "not a JSON object"),
            (json!({"session": "s"}), "`event` is missing"),
            (json!({"event": "PreToolUse", "session": "s"}), "`event` is \"PreToolUse\""),
            (json!({"event": "pre"}), "`session` is missing"),
            (json!({"event": "pre", "session": "s"}), "`tool` is missing"),
            (json!({"event": "pre", "session": "s", "tool": "read"}), "a read needs `paths`"),
            (json!({"event": "pre", "session": "s", "tool": "exec"}), "an exec needs `command`"),
            (json!({"event": "pre", "session": "s", "tool": "read", "paths": ["a"], "lines": [[5, 2]]}), "1 <= start <= end"),
            (json!({"event": "pre", "session": "s", "tool": "read", "paths": ["a"], "lines": []}), "0 items for 1 paths"),
            (json!({"event": "post", "session": "s", "tool": "exec", "command": "ls", "ok": "yes"}), "`ok` is not a boolean"),
            (json!({"event": "start", "session": "s", "harness": ""}), "`harness` must be 1 to 40"),
            (json!({"event": "start", "session": "s", "harness": "x".repeat(41)}), "`harness` must be 1 to 40"),
            (json!({"event": "start", "session": "s", "harness": "a\nb"}), "`harness` must be 1 to 40"),
            (json!({"event": "start", "session": "s", "harness": 3}), "`harness` is not a string"),
            (json!({"event": "pre", "session": "s", "tool": "read", "paths": ["a"], "versions": ["x"]}), "neither null nor a blob id"),
            (json!({"event": "pre", "session": "s", "tool": "read", "paths": ["a"], "versions": []}), "0 items for 1 paths"),
            (json!({"event": "post", "session": "s", "tool": "write", "paths": ["a"], "versions": [null]}), "`versions` goes with a read"),
            (json!({"event": "pre", "session": "s", "tool": "write", "paths": ["a"], "state": []}), "`state` goes with a post"),
            (json!({"event": "post", "session": "s", "tool": "write", "paths": ["a"], "state": [{"path": "../a", "blob": "1111111111111111111111111111111111111111"}]}), "relative to the work's checkout"),
        ] {
            let e = t(v.clone()).unwrap_err();
            assert!(e.contains(want) && !e.contains('\n'), "{v}: {e}");
        }
        assert!(translate("").unwrap_err().contains("no event"));
        assert!(translate("{").unwrap_err().starts_with("not JSON"));
    }

    #[test]
    fn merges_answers() {
        let o = |s: &str| HookOutput { stdout: s.into(), ..Default::default() };
        let a = merge(
            "pre",
            &[
                o(r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"one","permissionDecision":"ask","permissionDecisionReason":"r1"},"mascc":{"warnings":[{"id":"w-1"}]}}"#),
                o(""),
                o(r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"two","permissionDecision":"deny","permissionDecisionReason":"r2"},"mascc":{"warnings":[]}}"#),
            ],
        );
        assert_eq!(a, r#"{"warnings":[{"id":"w-1"}],"context":"one\n\ntwo","decision":"deny","reason":"r2"}"#);
        assert_eq!(merge("pre", &[o("")]), r#"{"warnings":[],"context":"","decision":"allow"}"#);
        assert_eq!(merge("post", &[]), r#"{"warnings":[],"context":""}"#);
    }
}
