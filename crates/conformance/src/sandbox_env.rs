//! Helpers of the hooks group: git run with the sandbox's environment (so the git
//! hooks mascc installs reach this sandbox's mascc), and the local policy file. Public surfaces only: the local policy
//! is `<state dir>/policy.json`, documented in `mascc policy --help`.

use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use crate::{argv, process, Sandbox};

/// git in a sandbox, with the environment mascc gets (the git hooks mascc installed run against this sandbox); its
/// stdout, trimmed. Panics when git fails.
pub fn sb_git<A: AsRef<str>>(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[A]) -> String {
    try_sb_git(sb, cwd, args).unwrap_or_else(|e| panic!("{e}"))
}

/// [`sb_git`], as a Result (the error: the exit code and stderr).
pub fn try_sb_git<A: AsRef<str>>(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[A]) -> Result<String, String> {
    let argv = argv!["git", args];
    crate::kinds::before_git(cwd.as_ref(), &argv[1..]);
    let r = process::spawn(&argv, cwd.as_ref(), None, Some(&sb.process_env(&[])));
    if r.code == 0 {
        crate::kinds::after_git(cwd.as_ref(), &argv[1..]);
        Ok(r.stdout.trim().to_string())
    } else {
        Err(format!("git {} exited {}: {}", argv[1..].join(" "), r.code, r.stderr))
    }
}

/// Whether `git <args>` exits 0 (in the sandbox's environment).
pub fn sb_git_ok<A: AsRef<str>>(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[A]) -> bool {
    try_sb_git(sb, cwd, args).is_ok()
}

/// Write the local policy (the state directory's policy.json, layered over .mascc/policy.json): `{"version": 1, …policy}`.
pub fn write_local_policy(sb: &Sandbox, policy: &Value) {
    let mut o = Map::new();
    o.insert("version".into(), Value::from(1));
    if let Value::Object(p) = policy {
        o.extend(p.clone());
    }
    write_local_policy_text(sb, &serde_json::to_string(&Value::Object(o)).expect("JSON"));
}

/// Write the local policy file's text as it is (an invalid policy, say).
pub fn write_local_policy_text(sb: &Sandbox, text: &str) {
    let file = sb.store_path().parent().expect("the state directory").join("policy.json");
    fs::write(file, text).expect("write the local policy");
}

/// Whether mascc has a store for this sandbox's repository (the repository is enabled).
pub fn has_store(sb: &Sandbox) -> bool {
    sb.try_store_path().is_ok()
}

pub fn read_json(file: impl AsRef<Path>) -> Value {
    let f = file.as_ref();
    serde_json::from_str(&fs::read_to_string(f).unwrap_or_else(|e| panic!("read {}: {e}", f.display())))
        .unwrap_or_else(|e| panic!("{}: {e}", f.display()))
}

/// The events and commands of mascc's entries (those that start with MASCC_HOOK=1) in a hooks settings file.
pub fn mascc_hooks(settings: &Value) -> (Vec<String>, Vec<String>) {
    let mut events = Vec::new();
    let mut commands: Vec<String> = Vec::new();
    if let Some(hooks) = settings.get("hooks").and_then(Value::as_object) {
        for (ev, groups) in hooks {
            let ours: Vec<String> = groups
                .as_array()
                .map(|gs| {
                    gs.iter()
                        .flat_map(|g| g.get("hooks").and_then(Value::as_array).cloned().unwrap_or_default())
                        .filter_map(|h| h.get("command").and_then(Value::as_str).map(str::to_string))
                        .filter(|c| c.trim_start().starts_with("MASCC_HOOK=1"))
                        .collect()
                })
                .unwrap_or_default();
            if !ours.is_empty() {
                events.push(ev.clone());
            }
            for c in ours {
                if !commands.contains(&c) {
                    commands.push(c);
                }
            }
        }
    }
    (events, commands)
}

/// Escape a string for a regex.
pub fn re(s: &str) -> String {
    regex::escape(s)
}
