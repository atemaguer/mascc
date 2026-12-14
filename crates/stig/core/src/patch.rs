//! Codex `apply_patch` envelopes. Observed, codex-cli 0.157:
//!
//! ```text
//! *** Begin Patch
//! *** Update File: /abs/or/rel/path        (optionally followed by  *** Move to: <path>)
//! @@ [context header]
//! -old line / +new line / ' 'context
//! *** Add File: <path>       (+lines)
//! *** Delete File: <path>
//! *** End Patch
//! ```
//!
//! Only the file set and each file's operation are needed; exact line ranges come from diffing the file before and
//! after ([`crate::linediff`]), which is robust to context-only hunk headers.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PatchOp {
    Update,
    Add,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchFile {
    pub op: PatchOp,
    pub path: String,
    /// For `update` with `*** Move to:`.
    pub move_to: Option<String>,
}

/// JavaScript's `\s` (WhiteSpace and LineTerminator).
fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}'
            | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
    )
}

/// Characters JavaScript's `.` doesn't match.
fn js_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// What `(.+?)\s*$` captures of `s` in JavaScript: the rest of the line without trailing whitespace; None if there is no
/// match (a line terminator inside the name, or nothing left).
fn rest(s: &str) -> Option<String> {
    let t = s.trim_end_matches(js_space);
    if t.is_empty() {
        // `.+?` needs one character: a line of spaces keeps its first one, unless `.` can't match it.
        return s.chars().next().filter(|c| !js_line_terminator(*c)).map(String::from);
    }
    (!t.contains(js_line_terminator)).then(|| t.to_string())
}

/// The files of an `apply_patch` envelope, with the operation on each (src/patch.ts parsePatch).
pub fn parse_patch(text: &str) -> Vec<PatchFile> {
    let mut out: Vec<PatchFile> = Vec::new();
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let header = [("*** Update File: ", PatchOp::Update), ("*** Add File: ", PatchOp::Add), ("*** Delete File: ", PatchOp::Delete)]
            .into_iter()
            .find_map(|(tag, op)| Some((op, rest(line.strip_prefix(tag)?)?)));
        if let Some((op, path)) = header {
            out.push(PatchFile { op, path, move_to: None });
        } else if let (Some(m), Some(last)) = (line.strip_prefix("*** Move to: ").and_then(rest), out.last_mut()) {
            last.move_to = Some(m);
        }
    }
    out
}

/// The patch text from a tool input: Codex puts it in `command` (string); tolerate `patch`/`input` and arrays.
pub fn patch_text(input: &Value) -> Option<String> {
    for k in ["command", "patch", "input"] {
        match input.get(k) {
            Some(Value::String(s)) if s.contains("*** Begin Patch") => return Some(s.clone()),
            Some(Value::Array(a)) => {
                if let Some(s) = a.iter().filter_map(Value::as_str).find(|s| s.contains("*** Begin Patch")) {
                    return Some(s.to_string());
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> Value {
        v
    }

    #[test]
    fn the_observed_codex_envelope_adds_deletes_and_moves() {
        let observed = "*** Begin Patch\n*** Update File: /tmp/r/src/app.py\n@@\n-def foo(a):\n+def foo(a, factor=2):\n*** End Patch";
        assert_eq!(parse_patch(observed), vec![PatchFile { op: PatchOp::Update, path: "/tmp/r/src/app.py".into(), move_to: None }]);
        assert_eq!(patch_text(&obj(json!({"command": observed}))).as_deref(), Some(observed));
        let multi = [
            "*** Begin Patch",
            "*** Add File: src/new.py",
            "+x = 1",
            "*** Delete File: src/old.py",
            "*** Update File: src/a.py",
            "*** Move to: src/b.py",
            "@@ def f",
            "-1",
            "+2",
            "*** End Patch",
        ]
        .join("\n");
        assert_eq!(
            parse_patch(&multi),
            vec![
                PatchFile { op: PatchOp::Add, path: "src/new.py".into(), move_to: None },
                PatchFile { op: PatchOp::Delete, path: "src/old.py".into(), move_to: None },
                PatchFile { op: PatchOp::Update, path: "src/a.py".into(), move_to: Some("src/b.py".into()) },
            ]
        );
        assert_eq!(patch_text(&obj(json!({"command": "ls"}))), None);
        assert_eq!(patch_text(&obj(json!({"command": ["apply_patch", observed]}))).as_deref(), Some(observed));
    }

    #[test]
    fn crlf_and_trailing_spaces() {
        assert_eq!(parse_patch("*** Add File: a.py  \r\n"), vec![PatchFile { op: PatchOp::Add, path: "a.py".into(), move_to: None }]);
    }

    fn add(path: &str) -> Vec<PatchFile> {
        vec![PatchFile { op: PatchOp::Add, path: path.into(), move_to: None }]
    }

    /// JavaScript's `\s` and `.`, which the TypeScript build's regular expressions use, not Rust's.
    #[test]
    fn javascript_whitespace_and_line_terminators() {
        assert_eq!(parse_patch("*** Add File: a.py\u{FEFF}"), add("a.py"), "U+FEFF is \\s in JavaScript");
        assert_eq!(parse_patch("*** Add File: a.py\u{2028}"), add("a.py"));
        assert_eq!(parse_patch("*** Add File: a\u{2028}b.py"), vec![], "`.` doesn't match U+2028");
        assert_eq!(parse_patch("*** Add File: a\rb.py"), vec![], "nor a carriage return inside the line");
        assert_eq!(parse_patch("*** Add File:   "), add(" "), "`.+?` takes one space when nothing else is left");
        assert_eq!(parse_patch("*** Add File: "), vec![]);
        assert_eq!(parse_patch("*** Move to: b.py\n*** Add File: a.py"), add("a.py"), "a move before any file is ignored");
        assert_eq!(patch_text(&json!("*** Begin Patch")), None, "not an object");
    }
}
