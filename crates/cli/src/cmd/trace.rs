//! mascc trace (docs/tracing.md): `exec` runs a shell command under strace and keeps
//! its trace for the hook (mascc-stig-git `trace`); `parse` prints what a trace names.

use super::out;

const USAGE: &str = include_str!("../../help/trace.txt");

fn usage_error(msg: &str) -> i32 {
    eprint!("mascc trace: {msg}\n\n{USAGE}");
    2
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let Some(sub) = args.first().map(String::as_str) else { return Ok(usage_error("expected a subcommand")) };
    if matches!(sub, "-h" | "--help") {
        out(USAGE);
        return Ok(0);
    }
    let rest = &args[1..];
    match sub {
        "exec" => exec(rest),
        "parse" => parse(rest),
        other => Ok(usage_error(&format!("unknown subcommand '{other}'"))),
    }
}

/// `exec [--dir <dir>] [--] <command>...`: options end at the first word that is not one, or at `--`.
fn exec(args: &[String]) -> crate::Result<i32> {
    let mut dir = mascc_stig_core::env::env_var(mascc_stig_hooks::trace::TRACE_DIR_ENV).filter(|d| !d.trim().is_empty());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                i += 1;
                break;
            }
            "-h" | "--help" => {
                out(USAGE);
                return Ok(0);
            }
            "--dir" => {
                let Some(d) = args.get(i + 1) else { return Ok(usage_error("--dir needs a directory")) };
                dir = Some(d.clone());
                i += 2;
            }
            _ => break,
        }
    }
    let command = &args[i..];
    if command.is_empty() {
        return Ok(usage_error("exec needs a command"));
    }
    // In a sandbox's clone, its own trace directory (where its hooks look for the traces of its shell calls).
    let dir = dir.or_else(|| std::env::current_dir().ok().and_then(|d| mascc_stig_git::sandbox::trace_dir_at(&d)).map(|d| d.to_string_lossy().into_owned()));
    let Some(dir) = dir else { return Ok(usage_error("no trace directory: --dir or MASCC_TRACE_DIR (or run it in a sandbox's clone)")) };
    Ok(mascc_stig_git::trace::exec(std::path::Path::new(&dir), command)?)
}

/// `parse <file> [--cwd <dir>]`.
fn parse(args: &[String]) -> crate::Result<i32> {
    let mut file: Option<&String> = None;
    let mut cwd = std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                out(USAGE);
                return Ok(0);
            }
            "--cwd" => {
                let Some(d) = args.get(i + 1) else { return Ok(usage_error("--cwd needs a directory")) };
                cwd = d.clone();
                i += 2;
            }
            _ if file.is_none() => {
                file = Some(&args[i]);
                i += 1;
            }
            other => return Ok(usage_error(&format!("unexpected argument '{other}'"))),
        }
    }
    let Some(file) = file else { return Ok(usage_error("parse needs a trace file")) };
    let text = std::fs::read(file).map(|b| String::from_utf8_lossy(&b).into_owned())?;
    for a in mascc_stig_core::trace::parse_strace(&text, &cwd) {
        let bytes: Vec<[u64; 2]> = a.bytes.iter().map(|(s, e)| [*s, *e]).collect();
        out(&format!("{}\n", serde_json::json!({"path": a.path, "op": a.op.as_str(), "bytes": bytes, "whole": a.whole, "pid": a.pid, "program": a.program})));
    }
    Ok(0)
}
