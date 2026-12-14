//! Hook settings and Codex's sandbox block as pure functions, and
//! the Codex answer adaptation.

use mascc_stig_hooks::codex_sandbox::{merge_sandbox_block, remove_sandbox_block, sandbox_block};
use mascc_stig_hooks::payload::{adapt_output, append_context, CODEX_GIT_DENIED};
use mascc_stig_hooks::settings::{build_hooks, hook_command, installed_hooks, merge_hooks, remove_hooks, shell_quote, Settings};
use mascc_stig_core::types::{HOOK_MARKER, LIFECYCLE_HOOK_EVENTS, TOOL_HOOK_EVENTS};
use serde_json::{json, Value};

fn obj(v: Value) -> Settings {
    v.as_object().unwrap().clone()
}

fn other() -> Value {
    json!({ "type": "command", "command": "other-tool --log" })
}

fn cmd() -> String {
    hook_command("/opt/mascc/bin/mascc", "claude-code")
}

#[test]
fn hook_command_starts_with_the_marker_and_quotes_paths() {
    let c = cmd();
    assert!(c.starts_with(&format!("{HOOK_MARKER} ")));
    assert!(c.ends_with("'/opt/mascc/bin/mascc' hook --agent claude-code"), "every hook command names its harness");
    assert!(hook_command("/opt/mascc/bin/mascc", "codex").ends_with(" hook --agent codex"));
    assert_eq!(shell_quote("it's"), "'it'\\''s'");
}

#[test]
fn build_hooks_covers_every_event_matcher_only_on_tool_events() {
    let c = cmd();
    let h = build_hooks(&c, "claude-code", false);
    let mut keys: Vec<&str> = h.keys().map(String::as_str).collect();
    keys.sort();
    let mut all: Vec<&str> = TOOL_HOOK_EVENTS.iter().chain(LIFECYCLE_HOOK_EVENTS).copied().collect();
    all.sort();
    assert_eq!(keys, all);
    assert_eq!(all.len(), 13);
    for ev in TOOL_HOOK_EVENTS {
        assert_eq!(h[*ev][0]["matcher"], "*");
    }
    for ev in LIFECYCLE_HOOK_EVENTS {
        assert!(h[*ev][0].get("matcher").is_none());
    }
    for g in h.values() {
        assert_eq!(g[0]["hooks"], json!([{ "type": "command", "command": c, "timeout": 10 }]));
    }
}

#[test]
fn merge_hooks_preserves_other_keys_and_hooks_and_is_idempotent() {
    let c = cmd();
    let before = obj(json!({
        "permissions": { "allow": ["Bash(ls)"] },
        "hooks": { "Notification": [{ "hooks": [other()] }], "PreToolUse": [{ "matcher": "Bash", "hooks": [other()] }] },
        "model": "x",
    }));
    let once = merge_hooks(&before, &c, "claude-code", None).unwrap();
    assert_eq!(once.keys().collect::<Vec<_>>(), vec!["permissions", "hooks", "model"]);
    let hooks = once["hooks"].as_object().unwrap();
    assert_eq!(hooks["Notification"], json!([{ "hooks": [other()] }]));
    assert_eq!(hooks["PreToolUse"][0], json!({ "matcher": "Bash", "hooks": [other()] }));
    assert_eq!(hooks["PreToolUse"].as_array().unwrap().len(), 2);
    assert_eq!(hooks.keys().take(2).collect::<Vec<_>>(), vec!["Notification", "PreToolUse"]);
    assert_eq!(merge_hooks(&once, &c, "claude-code", None).unwrap(), once);
    assert_eq!(before["hooks"], json!({ "Notification": [{ "hooks": [other()] }], "PreToolUse": [{ "matcher": "Bash", "hooks": [other()] }] }), "input not mutated");
}

#[test]
fn merge_hooks_replaces_entries_from_an_old_cli_path() {
    let c = cmd();
    let old = merge_hooks(&Settings::new(), "MASCC_HOOK=1 '/usr/bin/node' --no-warnings '/old/cli.js' hook --agent claude-code", "claude-code", None).unwrap();
    let updated = merge_hooks(&old, &c, "claude-code", None).unwrap();
    assert_eq!(updated, merge_hooks(&Settings::new(), &c, "claude-code", None).unwrap());
    assert_eq!(installed_hooks(&updated).1, vec![c]);
}

#[test]
fn merge_hooks_keeps_another_tool_sharing_a_group_with_ours() {
    let shared = obj(json!({ "hooks": { "PreToolUse": [{ "matcher": "*", "hooks": [other(), { "type": "command", "command": "MASCC_HOOK=1 node /old/cli.js hook" }] }] } }));
    let out = merge_hooks(&shared, &cmd(), "claude-code", None).unwrap();
    assert_eq!(out["hooks"]["PreToolUse"][0], json!({ "matcher": "*", "hooks": [other()] }));
    assert_eq!(out["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
}

#[test]
fn remove_hooks_removes_only_ours_and_prunes_empties() {
    let c = cmd();
    let base = obj(json!({ "env": { "A": "1" }, "hooks": { "Notification": [{ "hooks": [other()] }], "PreToolUse": [{ "matcher": "Bash", "hooks": [other()] }] } }));
    assert_eq!(remove_hooks(&merge_hooks(&base, &c, "claude-code", None).unwrap()).unwrap(), base);
    let env = obj(json!({ "env": { "A": "1" } }));
    assert_eq!(remove_hooks(&merge_hooks(&env, &c, "claude-code", None).unwrap()).unwrap(), env);
    assert_eq!(remove_hooks(&obj(json!({ "a": 1 }))).unwrap(), obj(json!({ "a": 1 })));
    assert_eq!(remove_hooks(&obj(json!({ "hooks": {} }))).unwrap(), obj(json!({ "hooks": {} })), "pre-existing empty hooks left alone");
}

#[test]
fn non_object_hooks_is_rejected() {
    assert!(merge_hooks(&obj(json!({ "hooks": [] })), &cmd(), "claude-code", None).unwrap_err().contains("not a JSON object"));
}

#[test]
fn remove_sandbox_block_undoes_merge_sandbox_block() {
    let r = vec!["/r".to_string()];
    for own in ["", "a = 1\n", "\n# c\n[t]\nx = 2\n", "no newline"] {
        let merged = merge_sandbox_block(own, &r).0;
        assert!(merged.starts_with(&sandbox_block(&r)));
        assert_eq!(merge_sandbox_block(&merged, &r).0, merged);
        assert_eq!(remove_sandbox_block(&merged).trim_start_matches('\n').to_string(), own.trim_start_matches('\n'));
    }
    assert_eq!(merge_sandbox_block(&sandbox_block(&["/old".to_string()]), &["/new".to_string()]).0, sandbox_block(&["/new".to_string()]), "replaced when the roots change");
}

#[test]
fn merge_sandbox_block_is_idempotent_and_a_user_table_with_the_roots_is_no_conflict() {
    let roots = vec!["/c".to_string(), "/opt/cache".to_string()];
    let merged = merge_sandbox_block("model = \"x\"\n", &roots).0;
    assert_eq!(merge_sandbox_block(&merged, &roots).0, merged);
    let user = "[sandbox_workspace_write]\nnetwork_access = true\nwritable_roots = [\"/a\", \"/b\"]\n";
    assert_eq!(merge_sandbox_block(user, &["/a".to_string(), "/b".to_string()]).1, None);
}

#[test]
fn a_codex_warning_that_asks_to_bring_main_in_says_what_to_do_when_the_sandbox_stops_git() {
    let merge = "[mascc] Warnings about parallel work in this repository:\n- [high] main now has t1's change to h0. Bring main into your workspace (`git merge --autostash main`) and update your calls.";
    let rebase = "[mascc] Warnings about parallel work in this repository:\n- [high] main changed the signature of h0 (a05f1bb), which your change at L11-14 of pkg/m11.py uses; rebase onto main and update your code to the new signature.";
    let other = "[mascc] Warnings about parallel work in this repository:\n- [high] pkg/h0.py: t1 changed h0 in their uncommitted work.";
    let out = |text: &str, agent: &str| adapt_output(Some(append_context(None, "PostToolUse", text)), agent).unwrap()["additionalContext"].as_str().unwrap().to_string();
    for text in [merge, rebase] {
        assert_eq!(out(text, "codex"), format!("{text}\n{CODEX_GIT_DENIED}"));
        assert_eq!(out(&out(text, "codex"), "codex"), format!("{text}\n{CODEX_GIT_DENIED}"), "once");
        assert_eq!(out(text, "claude-code"), text);
    }
    assert_eq!(out(other, "codex"), other);
    assert!(CODEX_GIT_DENIED.ends_with("\"Operation not permitted\" or \"unable to lock\"), tell the user, and do not continue against the old code."));
}
