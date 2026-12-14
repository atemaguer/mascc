//! Agent hook settings: Claude Code's settings.json and Codex's hooks.json have the same JSON shape.
//! Build, merge and remove mascc's hook entries; the merge and remove functions are pure, the file helpers are at the
//! bottom. Objects keep their key order (serde_json's `preserve_order`).

use mascc_stig_core::types::{CODEX_LIFECYCLE_HOOK_EVENTS, CODEX_TOOL_HOOK_EVENTS, HOOK_MARKER, LIFECYCLE_HOOK_EVENTS, TOOL_HOOK_EVENTS};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub type Settings = Map<String, Value>;

pub const SCOPES: [&str; 3] = ["local", "project", "user"];

/// Seconds Claude Code waits for the hook before giving up.
pub const HOOK_TIMEOUT_S: i64 = 10;

/// Claude Code events that *replace* its own workspace creation and removal (opt-in: `mascc setup --workspaces`).
pub const WORKSPACE_HOOK_EVENTS: [&str; 2] = ["WorktreeCreate", "WorktreeRemove"];
pub const WORKSPACE_HOOK_TIMEOUT_S: i64 = 120;

/// POSIX single-quote escaping.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The running executable (what the hooks and git hooks this build installs run).
pub fn current_exe() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "mascc".into())
}

/// The command every mascc hook runs: the marker, this executable, `hook --agent <kind>` (spec/hooks.md §1, §8).
pub fn hook_command(exe: &str, agent: &str) -> String {
    format!("{HOOK_MARKER} {} hook --agent {agent}", shell_quote(exe))
}

/// Hook events each agent supports (Codex has no PostToolUseFailure / PermissionDenied / CwdChanged).
pub fn hook_events(agent: &str) -> (&'static [&'static str], &'static [&'static str]) {
    if agent == "codex" {
        (CODEX_TOOL_HOOK_EVENTS, CODEX_LIFECYCLE_HOOK_EVENTS)
    } else {
        (TOOL_HOOK_EVENTS, LIFECYCLE_HOOK_EVENTS)
    }
}

/// mascc's hook entries: `matcher: "*"` for tool events, none for lifecycle events; with `workspaces` (Claude Code
/// only), WorktreeCreate and WorktreeRemove too.
pub fn build_hooks(command: &str, agent: &str, workspaces: bool) -> Settings {
    let entry = |timeout: i64| {
        let mut e = Map::new();
        e.insert("type".into(), json!("command"));
        e.insert("command".into(), json!(command));
        e.insert("timeout".into(), json!(timeout));
        if agent == "codex" {
            e.insert("statusMessage".into(), json!("mascc"));
        }
        Value::Object(e)
    };
    let mut hooks = Map::new();
    let (tool, lifecycle) = hook_events(agent);
    for e in tool {
        hooks.insert((*e).into(), json!([{ "matcher": "*", "hooks": [entry(HOOK_TIMEOUT_S)] }]));
    }
    for e in lifecycle {
        hooks.insert((*e).into(), json!([{ "hooks": [entry(HOOK_TIMEOUT_S)] }]));
    }
    if workspaces && agent == "claude-code" {
        for e in WORKSPACE_HOOK_EVENTS {
            hooks.insert(e.into(), json!([{ "hooks": [entry(WORKSPACE_HOOK_TIMEOUT_S)] }]));
        }
    }
    hooks
}

/// Whether `settings` has mascc's workspace hooks (so a re-install keeps them unless told otherwise).
pub fn has_workspace_hooks(settings: &Settings) -> bool {
    installed_hooks(settings).0.iter().any(|e| e == "WorktreeCreate")
}

pub fn is_ours(entry: &Value) -> bool {
    entry.get("command").and_then(Value::as_str).is_some_and(|c| c.trim_start_matches(is_js_space).starts_with(HOOK_MARKER))
}

/// JavaScript's whitespace (`String.prototype.trimStart`).
fn is_js_space(c: char) -> bool {
    mascc_stig_lang::js::is_space(c)
}

/// A copy of `hooks` with our entries removed. Groups and events that become empty because of the removal are dropped,
/// except events in `keep` (so a merge re-adds them in their original key position). Anything not ours stays.
fn strip_ours(hooks: &Settings, keep: &HashSet<String>) -> Settings {
    let mut out = Map::new();
    for (ev, groups) in hooks {
        let Value::Array(groups) = groups else {
            out.insert(ev.clone(), groups.clone());
            continue;
        };
        let mut kept = Vec::new();
        let mut removed = false;
        for g in groups {
            let Some(entries) = g.as_object().and_then(|o| o.get("hooks")).and_then(Value::as_array) else {
                kept.push(g.clone());
                continue;
            };
            let mine: Vec<Value> = entries.iter().filter(|h| !is_ours(h)).cloned().collect();
            if mine.len() == entries.len() {
                kept.push(g.clone());
                continue;
            }
            removed = true;
            if !mine.is_empty() {
                let mut g2 = g.as_object().cloned().unwrap_or_default();
                g2.insert("hooks".into(), Value::Array(mine));
                kept.push(Value::Object(g2));
            }
        }
        if !kept.is_empty() || !removed || keep.contains(ev) {
            out.insert(ev.clone(), Value::Array(kept));
        }
    }
    out
}

fn hooks_of(settings: &Settings) -> Result<Option<&Settings>, String> {
    match settings.get("hooks") {
        None => Ok(None),
        Some(Value::Object(h)) => Ok(Some(h)),
        Some(_) => Err("\"hooks\" is not a JSON object".into()),
    }
}

/// Settings with any previous mascc entries replaced by hooks running `command`. Idempotent. Workspace hooks are kept
/// if they were installed, unless `workspaces` says otherwise.
pub fn merge_hooks(settings: &Settings, command: &str, agent: &str, workspaces: Option<bool>) -> Result<Settings, String> {
    let ours = build_hooks(command, agent, workspaces.unwrap_or_else(|| has_workspace_hooks(settings)));
    let keep: HashSet<String> = ours.keys().cloned().collect();
    let mut hooks = strip_ours(hooks_of(settings)?.unwrap_or(&Map::new()), &keep);
    for (ev, groups) in ours {
        let existing = hooks.get(&ev).cloned().unwrap_or(Value::Array(vec![]));
        let Value::Array(mut existing) = existing else { return Err(format!("\"hooks.{ev}\" is not a JSON array")) };
        existing.extend(groups.as_array().cloned().unwrap_or_default());
        hooks.insert(ev, Value::Array(existing));
    }
    let mut out = settings.clone();
    out.insert("hooks".into(), Value::Object(hooks));
    Ok(out)
}

/// Settings with every mascc entry removed; drops `hooks` if nothing else is left in it.
pub fn remove_hooks(settings: &Settings) -> Result<Settings, String> {
    let Some(current) = hooks_of(settings)? else { return Ok(settings.clone()) };
    let hooks = strip_ours(current, &HashSet::new());
    let mut out = settings.clone();
    let drop = hooks.is_empty() && !current.is_empty();
    out.insert("hooks".into(), Value::Object(hooks));
    if drop {
        out.shift_remove("hooks");
    }
    Ok(out)
}

/// Events that have at least one mascc entry, and the distinct commands used (in first-seen order).
pub fn installed_hooks(settings: &Settings) -> (Vec<String>, Vec<String>) {
    let mut events = Vec::new();
    let mut commands: Vec<String> = Vec::new();
    let Some(Value::Object(hooks)) = settings.get("hooks") else { return (events, commands) };
    for (ev, groups) in hooks {
        let Value::Array(groups) = groups else { continue };
        let mut found = false;
        for g in groups {
            let Some(entries) = g.as_object().and_then(|o| o.get("hooks")).and_then(Value::as_array) else { continue };
            for h in entries {
                if is_ours(h) {
                    found = true;
                    let c = h["command"].as_str().unwrap_or("").to_string();
                    if !commands.contains(&c) {
                        commands.push(c);
                    }
                }
            }
        }
        if found {
            events.push(ev.clone());
        }
    }
    (events, commands)
}

// ---- files

/// The per-workspace hook file of an agent.
pub fn hook_file(agent: &str) -> &'static str {
    mascc_stig_git::git_worktree::files::hook_file(agent).unwrap_or(".claude/settings.local.json")
}

fn env_dir(var: &str, dflt: &str) -> PathBuf {
    match std::env::var(var).ok().filter(|v| !v.is_empty()) {
        Some(v) => PathBuf::from(v),
        None => home().join(dflt),
    }
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "/".into()))
}

/// Settings file locations for a scope. `local` covers every workspace of the repository. Err: the scope needs a
/// repository.
pub fn settings_paths(scope: &str, repo: Option<(&[PathBuf], &Path)>, agent: &str) -> Result<Vec<PathBuf>, String> {
    if scope == "user" {
        return Ok(vec![if agent == "codex" { env_dir("CODEX_HOME", ".codex").join("hooks.json") } else { env_dir("CLAUDE_CONFIG_DIR", ".claude").join("settings.json") }]);
    }
    let Some((workspaces, root)) = repo else { return Err(format!("--scope {scope} requires a git repository")) };
    if scope == "project" {
        return Ok(vec![root.join(if agent == "codex" { ".codex/hooks.json" } else { ".claude/settings.json" })]);
    }
    let roots: Vec<&Path> = if workspaces.is_empty() { vec![root] } else { workspaces.iter().map(PathBuf::as_path).collect() };
    Ok(roots.into_iter().map(|r| r.join(hook_file(agent))).collect())
}

pub struct SettingsFile {
    pub path: PathBuf,
    pub exists: bool,
    pub settings: Settings,
}

/// Read a settings file. Missing → `{}`. Invalid JSON or a non-object → Err (the caller must not overwrite it).
pub fn read_settings(file: &Path) -> Result<SettingsFile, String> {
    let text = match fs::read(file) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(SettingsFile { path: file.into(), exists: false, settings: Map::new() }),
        Err(e) => return Err(e.to_string()),
    };
    if mascc_stig_lang::js::trim(&text).is_empty() {
        return Ok(SettingsFile { path: file.into(), exists: true, settings: Map::new() });
    }
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|e| format!("invalid JSON in {} ({e}); fix or remove it, mascc will not overwrite it", file.display()))?;
    match parsed {
        Value::Object(o) => Ok(SettingsFile { path: file.into(), exists: true, settings: o }),
        _ => Err(format!("{} does not contain a JSON object; mascc will not overwrite it", file.display())),
    }
}

pub fn serialize_settings(settings: &Settings) -> String {
    format!("{}\n", mascc_stig_core::json::pretty(&Value::Object(settings.clone())))
}

/// Whether writing `next` over `current` would change the file's meaning (a missing file means `{}`).
pub fn would_change(current: &SettingsFile, next: &Settings) -> bool {
    mascc_stig_core::json::stringify(&Value::Object(current.settings.clone())) != mascc_stig_core::json::stringify(&Value::Object(next.clone()))
}

/// Atomically write settings (a tmp file, then rename), creating parent directories and keeping the file's mode.
pub fn write_settings(file: &Path, settings: &Settings) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = PathBuf::from(format!("{}.mascc-{}-{}.tmp", file.display(), std::process::id(), mascc_stig_core::clock::wall_ms()));
    let mode = fs::metadata(file).ok().map(|m| m.permissions().mode() & 0o777);
    let r = (|| {
        fs::write(&tmp, serialize_settings(settings))?;
        if let Some(m) = mode {
            fs::set_permissions(&tmp, fs::Permissions::from_mode(m))?;
        }
        fs::rename(&tmp, file)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

/// Apply `transform` to a settings file; writes only if the meaning changes. Returns whether it changed.
pub fn update_settings_file(file: &Path, transform: impl FnOnce(&Settings) -> Result<Settings, String>, dry_run: bool) -> Result<bool, String> {
    let current = read_settings(file)?;
    let next = transform(&current.settings)?;
    if !would_change(&current, &next) {
        return Ok(false);
    }
    if !dry_run {
        write_settings(file, &next).map_err(|e| e.to_string())?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CMD: &str = "MASCC_HOOK=1 '/bin/mascc' hook --agent claude-code";

    fn obj(v: Value) -> Settings {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn build_has_every_event_with_timeouts() {
        let h = build_hooks(CMD, "claude-code", true);
        assert_eq!(h["PreToolUse"], json!([{ "matcher": "*", "hooks": [{ "type": "command", "command": CMD, "timeout": 10 }] }]));
        assert_eq!(h["Stop"], json!([{ "hooks": [{ "type": "command", "command": CMD, "timeout": 10 }] }]));
        assert_eq!(h["WorktreeCreate"][0]["hooks"][0]["timeout"], json!(120));
        let c = build_hooks("x", "codex", true);
        assert!(!c.contains_key("PostToolUseFailure") && !c.contains_key("WorktreeCreate"));
        assert_eq!(c["PreToolUse"][0]["hooks"][0]["statusMessage"], json!("mascc"));
        assert_eq!(c["UserPromptSubmit"][0]["hooks"][0]["command"], json!("x"), "a prompt delivers what interrupts, for Codex too");
    }

    #[test]
    fn merge_is_idempotent_and_keeps_others() {
        let s = obj(json!({ "model": "x", "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "echo hi" }] }] } }));
        let once = merge_hooks(&s, CMD, "claude-code", None).unwrap();
        let twice = merge_hooks(&once, CMD, "claude-code", None).unwrap();
        assert_eq!(once, twice);
        assert_eq!(once["hooks"]["PreToolUse"][0]["hooks"][0]["command"], json!("echo hi"));
        assert_eq!(once["hooks"]["PreToolUse"][1]["hooks"][0]["command"], json!(CMD));
        assert_eq!(once.keys().collect::<Vec<_>>(), vec!["model", "hooks"]);
        // A stale entry is replaced, in place.
        let stale = obj(json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "MASCC_HOOK=1 node old.js hook" }] }] } }));
        let m = merge_hooks(&stale, CMD, "claude-code", Some(false)).unwrap();
        assert_eq!(m["hooks"].as_object().unwrap().keys().next().unwrap(), "Stop");
        assert_eq!(m["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert_eq!(installed_hooks(&m).1, vec![CMD.to_string()]);
    }

    #[test]
    fn remove_drops_the_hooks_key() {
        let m = merge_hooks(&Map::new(), CMD, "claude-code", Some(true)).unwrap();
        assert!(has_workspace_hooks(&m));
        let r = remove_hooks(&m).unwrap();
        assert!(!r.contains_key("hooks"));
        let empty = obj(json!({ "hooks": {} }));
        assert_eq!(remove_hooks(&empty).unwrap(), empty);
        let other = obj(json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "x" }, { "type": "command", "command": CMD }] }] } }));
        assert_eq!(remove_hooks(&other).unwrap()["hooks"]["Stop"], json!([{ "hooks": [{ "type": "command", "command": "x" }] }]));
    }

    #[test]
    fn errors() {
        assert_eq!(merge_hooks(&obj(json!({ "hooks": [] })), CMD, "claude-code", None).unwrap_err(), "\"hooks\" is not a JSON object");
        assert_eq!(merge_hooks(&obj(json!({ "hooks": { "Stop": {} } })), CMD, "claude-code", None).unwrap_err(), "\"hooks.Stop\" is not a JSON array");
    }

    #[test]
    fn command_names_the_harness() {
        assert_eq!(hook_command("/a b/it's", "codex"), "MASCC_HOOK=1 '/a b/it'\\''s' hook --agent codex");
    }
}
