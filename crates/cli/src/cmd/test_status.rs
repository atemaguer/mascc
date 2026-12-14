//! mascc test-status: would mascc count this shell line as a passing test run (a green
//! point), and why? Works without `mascc setup`; outside a git repository it uses the default policy.

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::context::{cwd, resolve_context};
use mascc_stig_hooks::green::{judge_green_line, shell_outcome};
use mascc_stig_core::policy::{default_policy, load_policy};
use mascc_stig_core::types::AGENT_KINDS;
use serde_json::{json, Value};
use std::io::Read;

const USAGE: &str = include_str!("../../help/test-status.txt");

/// Read a file as node's readFileSync does, with its error text for a missing file; `-` is stdin.
fn read_input(f: &str) -> Result<String, String> {
    if f == "-" {
        let mut s = String::new();
        return std::io::stdin().read_to_string(&mut s).map(|_| s).map_err(|e| e.to_string());
    }
    std::fs::read_to_string(f).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("ENOENT: no such file or directory, open '{f}'"),
        std::io::ErrorKind::IsADirectory => "EISDIR: illegal operation on a directory, read".to_string(),
        std::io::ErrorKind::PermissionDenied => format!("EACCES: permission denied, open '{f}'"),
        _ => e.to_string(),
    })
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [flag("json"), string("agent"), string("response")];
    let p = match parse_cli("test-status", args, &opts, USAGE, true) {
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 2 }),
        Cli::Run(p) => p,
    };
    if p.positionals.len() != 1 {
        eprint!("mascc test-status: expected one line (quote it), got {} arguments\n\n{USAGE}", p.positionals.len());
        return Ok(2);
    }
    let agent = p.str("agent").unwrap_or("claude-code");
    let response = p.str("response");
    if !AGENT_KINDS.contains(&agent) || (response.is_some() && agent != "codex") || (response == Some("-") && p.positionals[0] == "-") {
        eprint!("mascc test-status: invalid agent/response options (stdin can supply either the line or the response)\n\n{USAGE}");
        return Ok(2);
    }
    let mut line = p.positionals[0].clone();
    if line == "-" {
        let mut s = String::new();
        let _ = std::io::stdin().read_to_string(&mut s);
        if s.ends_with("\r\n") {
            s.truncate(s.len() - 2);
        } else if s.ends_with('\n') {
            s.pop();
        }
        line = s;
    }
    let mut policy = default_policy();
    if let Some(ctx) = resolve_context(&cwd()) {
        match load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir) {
            Ok(pol) => policy = pol,
            Err(e) => {
                eprintln!("{e}");
                return Ok(2);
            }
        }
    }
    let v = judge_green_line(&policy, &line, agent);
    let (mut green, mut reason) = (v.green, v.reason);
    if green && agent == "codex" {
        let mut resp = Value::Null;
        if let Some(f) = response {
            let raw = match read_input(f) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("mascc test-status: {e}");
                    return Ok(2);
                }
            };
            resp = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
        }
        let outcome = shell_outcome("PostToolUse", &resp, Some(&json!({ "command": line })), "codex");
        green = outcome == "passed";
        reason = match outcome {
            "passed" => "Codex reported a successful exit status or a complete passing test summary".into(),
            "failed" => "Codex reported failure".into(),
            _ => "ran the tests; result unknown (Codex needs an explicit successful status or a complete passing test summary)".into(),
        };
    }
    if p.flag("json") {
        out(&format!("{}\n", mascc_stig_core::json::stringify(&json!({ "line": line, "green": green, "reason": reason }))));
    } else {
        out(&format!("{}: {reason}\n", if green { "green" } else { "not green" }));
    }
    Ok(if green { 0 } else { 1 })
}
