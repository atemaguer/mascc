//! Recording and replaying golden traces from the command line (the recorder and the
//! replayer are mascc_conformance::record and ::replay).
//!
//! ```text
//! mascc-bench trace record --root <dir> --main <main workspace> --out <dir/name> [--source <text>] [--bin "<mascc>"] -- <command…>
//! mascc-bench trace replay <file.trace.json>… [--bin "<mascc command>"] [--keep] [--json]
//! ```
//!
//! `record` runs the command with a `mascc` first on its PATH that is the recorder (`mascc-bench trace shim`), so every
//! mascc call the command makes is an event; then it writes `<out>.trace.json` and `<out>.bundle`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use mascc_conformance::mascc_bin_from;
use mascc_conformance::record::{shim_argv, TraceRecorder};
use mascc_conformance::replay::{format_result, replay, ReplayOptions};
use serde_json::Value;

const RECORD_USAGE: &str = "usage: mascc-bench trace record --root <dir> --main <main workspace> --out <dir/name> [--source <text>] [--bin \"<mascc command>\"] -- <command…>";

pub fn main(args: &[String]) -> i32 {
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let (opts, command) = (&args[..split], args.get(split + 1..).unwrap_or(&[]));
    let (mut root, mut main, mut out, mut source, mut bin) = (None::<PathBuf>, None::<PathBuf>, None::<String>, None::<String>, None::<String>);
    let mut it = opts.iter();
    while let Some(a) = it.next() {
        let v = it.next().cloned();
        match a.as_str() {
            "--root" => root = v.map(PathBuf::from),
            "--main" => main = v.map(PathBuf::from),
            "--out" => out = v,
            "--source" => source = v,
            "--bin" => bin = v,
            _ => {
                eprintln!("{RECORD_USAGE}");
                return 2;
            }
        }
    }
    let (Some(root), Some(main), Some(out), false) = (root, main, out, command.is_empty()) else {
        eprintln!("{RECORD_USAGE}");
        return 2;
    };
    let root = mascc_stig_core::home::resolve(&root);
    let target = mascc_bin_from(bin.as_deref().or(std::env::var("MASCC_BIN").ok().as_deref()));
    let rec = TraceRecorder::new(&root, shim_argv()).target(target);
    let Ok(bin_dir) = tempfile::Builder::new().prefix("mascc-trace-bin-").tempdir() else { return 1 };
    let wrapper = bin_dir.path().join("mascc");
    let script = format!("#!/bin/sh\nexport {}\nexec {} \"$@\"\n", rec.shell_env(), rec.shell_shim());
    if fs::write(&wrapper, script).and_then(|_| fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))).is_err() {
        return 1;
    }
    let path = format!("{}:{}", bin_dir.path().display(), std::env::var("PATH").unwrap_or_default());
    let status = Command::new(&command[0]).args(&command[1..]).env("PATH", path).envs(rec.env()).status();
    let code = status.ok().and_then(|s| s.code()).unwrap_or(1);
    let source = source.unwrap_or_else(|| format!("mascc-bench trace record: {}", command.join(" ")));
    match rec.finish(&main, &out, &source) {
        Ok(t) => {
            println!("{out}.trace.json: {} events", t.events.len());
            code
        }
        Err(e) => {
            eprintln!("mascc-bench trace record: {e}");
            1
        }
    }
}

/// `trace replay`: replay traces against a build; exit 1 if any differs.
pub fn replay_main(args: &[String]) -> i32 {
    let (mut bin, mut keep, mut json, mut files) = (None::<String>, false, false, Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--bin" => bin = it.next().cloned(),
            s if s.starts_with("--bin=") => bin = Some(s["--bin=".len()..].to_string()),
            "--keep" => keep = true,
            "--json" => json = true,
            "--help" | "-h" => {
                println!("usage: mascc-bench trace replay <file.trace.json>... [--bin \"<mascc command>\"] [--keep] [--json]");
                return 0;
            }
            f => files.push(PathBuf::from(f)),
        }
    }
    if files.is_empty() {
        println!("usage: mascc-bench trace replay <file.trace.json>... [--bin \"<mascc command>\"] [--keep] [--json]");
        return 2;
    }
    let opts = ReplayOptions { bin: bin.as_deref().map(|b| mascc_bin_from(Some(b))), keep, max_differences: None };
    let results: Vec<_> = files.iter().map(|f| replay(f, &opts)).collect();
    if json {
        println!("{}", mascc_stig_core::json::pretty(&Value::Array(results.iter().map(|r| r.to_json()).collect())));
    } else {
        for r in &results {
            print!("{}", format_result(r));
            if keep {
                println!("  kept: {}", r.root.display());
            }
        }
    }
    i32::from(results.iter().any(|r| !r.differences.is_empty()))
}
