//! What a hook event says about the automatic sync's two blind spots (spec/hooks.md §4; the files are mascc-stig-git's
//! `git_worktree::inflight`): a tool call that may write waits at its PreToolUse while a sync writes, and the shells an
//! agent runs in the background are tracked from the PostToolUse that started them to the event that shows their end.
//!
//! What the harnesses say about a background shell (no process id in any payload):
//!
//! - Claude Code: the `Bash` call's `tool_response.backgroundTaskId` (also when the user or a timeout sent a running
//!   command to the background: `run_in_background` alone does not say it); `TaskStop` (older: `KillShell`,
//!   `KillBash`) with `task_id` (`shell_id`) stops it; `TaskOutput` (older: `BashOutput`, `bash_id`) shows its
//!   `status`; and the end of every background shell is written to the session's transcript as a
//!   `<task-notification>` with its `<task-id>` and `<status>`, which no hook event carries.
//! - Codex: a shell call still running when its call returns answers "Process running with session ID N"; a
//!   `write_stdin` with that `session_id` answering "Process exited with code" ends it.

use std::path::Path;
use std::time::Duration;

use mascc_stig_git::git_worktree::inflight;
use serde_json::Value;

/// The tools whose call may write in the workspace: the sync's writes and theirs must not overlap.
const MAY_WRITE: &[&str] = &["Bash", "Edit", "Write", "MultiEdit", "NotebookEdit", "apply_patch"];
/// Claude Code's tools that stop a background shell, and that show its output (and status).
const STOP_TOOLS: &[&str] = &["TaskStop", "KillShell", "KillBash"];
const OUTPUT_TOOLS: &[&str] = &["TaskOutput", "BashOutput"];
/// A shell's statuses that are its end.
const ENDED: &[&str] = &["completed", "failed", "killed", "error", "stopped", "exited", "cancelled"];

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// A call of this tool may write in the workspace.
pub fn may_write(tool: Option<&str>) -> bool {
    tool.is_some_and(|t| MAY_WRITE.contains(&t))
}

/// A PreToolUse whose call is recorded already: a call that may write waits while a sync writes in the worktree
/// (`git_dir`), at most [`inflight::WAIT_MAX`] (and never past `left`). Returns whether it waited (then the call's
/// pre-state is to be taken again: the sync changed files).
pub fn wait_for_sync(git_dir: &Path, tool: Option<&str>, left: Duration) -> bool {
    if !may_write(tool) || !inflight::writing(git_dir) {
        return false;
    }
    inflight::wait_for_writes(git_dir, inflight::WAIT_MAX.min(left));
    true
}

/// The shell a Codex shell call left running ("Process running with session ID N"): `codex-N`.
fn codex_session(text: &str) -> Option<String> {
    let rest = text.split("Process running with session ID ").nth(1)?;
    let n: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!n.is_empty()).then(|| format!("codex-{n}"))
}

fn response_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        o => o.to_string(),
    }
}

/// Before an event is recorded (a PostToolUse before its call is ended, so that a sync never sees neither): what it
/// says about background shells in the worktree whose git directory is `git_dir`. `session`: the event's session
/// (`<session>/<agent>` for a subagent's).
pub fn note(git_dir: &Path, p: &Value, session: Option<&str>) {
    let Some(session) = session else { return };
    let event = s(p, "hook_event_name").unwrap_or("");
    if event == "SessionEnd" {
        inflight::session_ended(git_dir, session, !session.contains('/'));
        return;
    }
    if event != "PostToolUse" {
        return;
    }
    let tool = s(p, "tool_name").unwrap_or("");
    let null = Value::Null;
    let input = p.get("tool_input").unwrap_or(&null);
    let response = p.get("tool_response").unwrap_or(&null);
    let id_in = |keys: &[&str]| keys.iter().find_map(|k| match input.get(*k) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    });
    match tool {
        "Bash" => {
            let id = s(response, "backgroundTaskId").map(str::to_string).or_else(|| response.as_str().and_then(codex_session));
            if let Some(id) = id {
                let command = crate::green::shell_command(Some(input)).unwrap_or_default();
                inflight::shell_started(git_dir, session, &id, &command, s(p, "transcript_path"));
            }
        }
        t if STOP_TOOLS.contains(&t) => {
            if let Some(id) = id_in(&["task_id", "shell_id", "bash_id"]) {
                inflight::shell_ended(git_dir, session, &id);
            }
        }
        t if OUTPUT_TOOLS.contains(&t) => {
            let Some(id) = id_in(&["task_id", "bash_id", "shell_id"]) else { return };
            let status = s(response, "status").or_else(|| response.get("task").and_then(|t| s(t, "status")));
            match status {
                Some(st) if ENDED.contains(&st.to_ascii_lowercase().as_str()) => inflight::shell_ended(git_dir, session, &id),
                Some(_) => inflight::shell_alive(git_dir, session, &id),
                None => {}
            }
        }
        "write_stdin" => {
            let Some(n) = id_in(&["session_id"]) else { return };
            let id = format!("codex-{n}");
            let text = response_text(response);
            if text.contains("Process exited with code") {
                inflight::shell_ended(git_dir, session, &id);
            } else if text.contains("Process running with session ID") {
                inflight::shell_alive(git_dir, session, &id);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn post(tool: &str, input: Value, response: Value) -> Value {
        json!({"hook_event_name": "PostToolUse", "session_id": "s", "tool_name": tool, "tool_input": input, "tool_response": response})
    }

    #[test]
    fn background_shells_from_claude_code_and_codex_payloads() {
        let d = tempfile::tempdir().unwrap();
        let g = d.path();
        let running = || inflight::running_shell(g, mascc_stig_core::clock::wall_ms()).map(|s| s.id);
        // A foreground call starts nothing.
        note(g, &post("Bash", json!({"command": "ls"}), json!({"stdout": "a\n", "stderr": "", "interrupted": false})), Some("s"));
        assert_eq!(running(), None);
        note(g, &post("Bash", json!({"command": "npm test", "run_in_background": true}), json!({"stdout": "", "backgroundTaskId": "bmun5dhi8"})), Some("s"));
        assert_eq!(running().as_deref(), Some("bmun5dhi8"));
        note(g, &post("TaskOutput", json!({"task_id": "bmun5dhi8"}), json!({"retrieval_status": "success", "task": {"status": "running"}})), Some("s"));
        assert_eq!(running().as_deref(), Some("bmun5dhi8"));
        note(g, &post("TaskOutput", json!({"task_id": "bmun5dhi8"}), json!({"task": {"status": "completed", "exitCode": 0}})), Some("s"));
        assert_eq!(running(), None);
        // Stopped, by a subagent's parent.
        note(g, &post("Bash", json!({"command": "sleep 99"}), json!({"backgroundTaskId": "b2", "backgroundedByUser": true})), Some("s/sub"));
        assert_eq!(running().as_deref(), Some("b2"));
        note(g, &post("TaskStop", json!({"task_id": "b2"}), json!({"message": "stopped", "task_id": "b2", "task_type": "local_bash"})), Some("s"));
        assert_eq!(running(), None);
        note(g, &post("Bash", json!({"command": "sleep 99"}), json!({"backgroundTaskId": "b3"})), Some("s"));
        note(g, &post("KillShell", json!({"shell_id": "b3"}), json!({})), Some("s"));
        assert_eq!(running(), None);
        // Codex.
        note(g, &post("Bash", json!({"command": "cargo build"}), json!("Chunk ID: 1\nWall time: 10.0 seconds\nProcess running with session ID 73461\nOutput:\n")), Some("s"));
        assert_eq!(running().as_deref(), Some("codex-73461"));
        note(g, &post("write_stdin", json!({"session_id": 73461, "chars": ""}), json!("Process exited with code 0\nOutput:\n")), Some("s"));
        assert_eq!(running(), None);
        // The session's end ends its shells.
        note(g, &post("Bash", json!({"command": "sleep 99"}), json!({"backgroundTaskId": "b4"})), Some("s"));
        note(g, &json!({"hook_event_name": "SessionEnd", "session_id": "s"}), Some("s"));
        assert_eq!(running(), None);
    }

    #[test]
    fn only_a_call_that_may_write_waits_and_only_while_a_sync_writes() {
        let d = tempfile::tempdir().unwrap();
        let far = Duration::from_secs(5);
        assert!(!wait_for_sync(d.path(), Some("Bash"), far));
        let w = inflight::begin_writes(d.path());
        assert!(!wait_for_sync(d.path(), Some("Read"), far));
        let g = d.path().to_path_buf();
        let t = std::thread::spawn(move || wait_for_sync(&g, Some("Edit"), far));
        std::thread::sleep(Duration::from_millis(50));
        drop(w);
        assert!(t.join().unwrap());
    }
}
