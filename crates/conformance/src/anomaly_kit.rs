//! Pieces shared by the anomaly and isolation conformance tests: the local policy
//! file, merging a workspace's branch into main behind mascc's back, partial reads, searches, and the findings of one
//! workspace's work.

use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::scenario::{commit_all, land, LandResult};
use crate::{argv, cmd, finding, findings_of, git, land as names_land, to_json, CallResult, ClaudeAgent, PathText, Sandbox};

pub type Finding = Value;

/// Write the local policy (`policy.json` in the state directory, next to the store, layered on top of the committed
/// one): `{"version": 1, …policy}` and a newline. Takes effect at the next mascc process.
pub fn local_policy(sb: &Sandbox, policy: &Value) {
    let mut o = Map::new();
    o.insert("version".into(), Value::from(1));
    if let Value::Object(p) = policy {
        o.extend(p.clone());
    }
    let file = sb.store_path().parent().expect("the state directory").join("policy.json");
    fs::write(file, format!("{}\n", to_json(&Value::Object(o)))).expect("write the local policy");
}

/// Commit everything in a workspace with plain git, then merge its branch into main with plain git (no `land`).
pub fn integrate(sb: &Sandbox, wt: impl AsRef<Path>, branch: &str) {
    commit_all(wt, &format!("{branch} work"));
    git(&sb.main, &["merge", "-q", "--no-edit", branch]);
}

/// A Read of lines [offset, offset + limit) of a file (Claude Code's offset is 1-based).
pub fn read_lines(agent: &ClaudeAgent, rel: &str, offset: usize, limit: usize) -> CallResult {
    let file = agent.cwd.join(rel);
    agent.call("Read", json!({"file_path": file.s(), "offset": offset, "limit": limit}), || {
        let text = fs::read_to_string(&file).expect("read");
        let lines: Vec<&str> = text.split('\n').collect();
        let from = (offset - 1).min(lines.len());
        let to = (offset - 1 + limit).min(lines.len());
        let content = lines[from..to].join("\n");
        let num = (limit as i64).min(lines.len() as i64 - offset as i64 + 1);
        json!({"type": "text", "file": {"filePath": file.s(), "content": content, "numLines": num, "startLine": offset, "totalLines": lines.len()}})
    })
}

/// A Grep call with any input (path, type, glob, -i, multiline); the response lists no files (mascc re-evaluates the
/// predicate itself).
pub fn grep(agent: &ClaudeAgent, input: Value) -> CallResult {
    let mut i = Map::new();
    i.insert("output_mode".into(), json!("files_with_matches"));
    if let Value::Object(x) = input {
        i.extend(x);
    }
    agent.call("Grep", Value::Object(i), || json!({"mode": "files_with_matches", "filenames": [], "numFiles": 0}))
}

/// A Glob call.
pub fn glob(agent: &ClaudeAgent, pattern: &str) -> CallResult {
    agent.call("Glob", json!({"pattern": pattern}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false}))
}

/// `check --json` of one workspace (exit 0, or 1 for a blocking finding): the whole report.
pub fn check_report<A: AsRef<str>>(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[A]) -> Value {
    sb.json_codes(&argv![cmd::CHECK, args], cwd, &[0, 1])
}

/// Findings of `check --json` in a workspace.
pub fn findings<A: AsRef<str>>(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[A]) -> Vec<Finding> {
    findings_of(&check_report(sb, cwd, args))
}

/// Findings of a kind (and path). For write_skew: the incoming direction only (the work uses something main changed).
pub fn only(list: &[Finding], kind: &str, file: Option<&str>) -> Vec<Finding> {
    list.iter()
        .filter(|f| {
            f["kind"] == kind
                && file.is_none_or(|p| f["path"] == p)
                && !(kind == finding::WRITE_SKEW && f["direction"] == "outgoing")
        })
        .cloned()
        .collect()
}

/// `land --json` in a workspace, asserting it landed.
pub fn land_ok<A: AsRef<str>>(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[A]) -> LandResult {
    let r = land(sb, cwd, args);
    assert_eq!(r.result, names_land::LANDED, "{}", serde_json::to_string_pretty(&r.raw).unwrap_or_default());
    r
}
