//! Golden traces from scripted agents (no LLM, no paid runs): the conformance harness's
//! Claude Code and Codex agents (mascc_conformance) drive mascc through the trace recorder (`mascc-bench trace shim`),
//! and the result is a trace that `mascc-bench trace replay` replays against any build.
//!
//! ```text
//! mascc-bench trace scripted [--out crates/conformance/traces] [--only <name>] [--bin "<mascc command>"]
//! ```

use std::path::{Path, PathBuf};

use mascc_conformance::names::{cmd, env as menv, policy as pol, policy_json};
use mascc_conformance::record::{shim_argv, TraceRecorder};
use mascc_conformance::scenario::{commit_all, AREA_SIG, FILES};
use mascc_conformance::{git, mascc_bin_from, ClaudeAgent, CodexAgent, RepoOptions, Sandbox};
use serde_json::{json, Value};

pub struct Script {
    pub name: &'static str,
    pub description: &'static str,
    pub policy: Option<fn() -> Value>,
    pub run: fn(&Sandbox),
}

fn land(sb: &Sandbox, cwd: &Path, args: &[&str]) {
    let mut a: Vec<&str> = cmd::LAND.to_vec();
    a.push("--json");
    a.extend_from_slice(args);
    sb.mascc(&a, cwd);
}

fn with(c: &[&str], extra: &[&str]) -> Vec<String> {
    c.iter().chain(extra).map(|s| s.to_string()).collect()
}

fn claude_warn_sync_land(sb: &Sandbox) {
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    let alice = ClaudeAgent::new(sb, "cc-alice", &a);
    let bob = ClaudeAgent::new(sb, "cc-bob", &b);
    alice.start();
    bob.start();
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    alice.read("README.md"); // the warning about bob's change
    bob.commit("bob: unit");
    land(sb, &b, &[]); // rejected: summary on main still calls area(w, h)
    bob.read("pkg/report.py");
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    bob.commit("bob: update the caller");
    land(sb, &b, &[]);
    alice.read("README.md"); // main is merged into alice's workspace
    sb.mascc(&with(cmd::CHECK, &["--json"]), &a);
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "return geo.area(w, h) * 2", "return geo.area(w, h, 1) * 2");
    alice.commit("alice: double");
    land(sb, &a, &[]);
    alice.stop();
    bob.end();
    alice.end();
    sb.mascc(&with(cmd::STATUS, &["--json"]), &sb.main);
}

fn codex_claude_reject(sb: &Sandbox) {
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    let carol = CodexAgent::new(sb, "cx-carol", &a);
    let dave = ClaudeAgent::new(sb, "cc-dave", &b).env(menv::SYNC, "off");
    carol.start();
    dave.start();
    // carol adds a call of price and lands it; dave, who never saw it, changes what price returns.
    carol.cat("pkg/shop.py");
    carol.patch("pkg/shop.py", "    return \"item\"\n", "    return \"item\"\n\n\ndef total(x):\n    return price.price(x) * 2 + 1\n");
    commit_all(&a, "carol: total");
    land(sb, &a, &["--dry-run"]);
    land(sb, &a, &[]);
    dave.read("pkg/price.py");
    dave.read("pkg/geo.py");
    dave.edit("pkg/price.py", "return x + 5", "return (x + 5, \"EUR\")");
    dave.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    // carol changes area's signature (and its caller) and lands while dave's work still uses the old one.
    carol.cat("pkg/geo.py");
    carol.patch("pkg/geo.py", "def area(w, h):\n    return w * h\n", "def area(w, h, unit):\n    return w * h * unit\n");
    carol.patch("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    sb.mascc(&with(cmd::CHECK, &["--live", "--json"]), &b);
    commit_all(&a, "carol: unit");
    land(sb, &a, &[]);
    dave.bash("python3 -c \"import pkg\"", String::new);
    dave.commit("dave: currency and double");
    sb.mascc(&with(cmd::CHECK, &["--json"]), &b);
    land(sb, &b, &[]); // rejected: write skew (price's callers) and a stale read (area)
    let a2 = a.clone();
    carol.shell("git log --oneline -3", move || git(&a2, &["log", "--oneline", "-3"]));
}

pub const SCRIPTS: &[Script] = &[
    Script {
        name: "claude-warn-sync-land",
        description: "Two Claude Code agents: a read, a signature change warned at the next call, a rejected landing (breaks a call on main), the fix, a landing, the sync into the reader's workspace, check, and the reader's landing",
        policy: None,
        run: claude_warn_sync_land,
    },
    Script {
        name: "codex-claude-reject",
        description: "A Codex agent and a Claude Code agent: a write skew from a return change (the second lander), a stale read under landing.reads snapshot, overlapping writes seen by check --live, a dry run",
        policy: Some(|| policy_json(&[(pol::READS, json!(pol::READS_SNAPSHOT))])),
        run: codex_claude_reject,
    },
];

/// Record one script into `<out>/<name>.trace.json` and `<out>/<name>.bundle`; `target`: the mascc command line.
pub fn record_script(s: &Script, out: &Path, target: Vec<String>) -> Result<PathBuf, String> {
    let base = tempfile::Builder::new().prefix("mascc-trace-run-").tempdir().map_err(|e| e.to_string())?;
    let base_path = base.path().canonicalize().map_err(|e| e.to_string())?;
    let rec = TraceRecorder::new(&base_path, shim_argv()).target(target);
    let mut opts = RepoOptions::new().base(&base_path).files(FILES).bin(rec.shim.clone());
    if let Some(p) = s.policy {
        opts = opts.policy(p());
    }
    for (k, v) in rec.env() {
        opts = opts.env(&k, &v);
    }
    let sb = Sandbox::with(opts);
    (s.run)(&sb);
    let main = sb.main.clone();
    let out_name = out.join(s.name);
    rec.finish(&main, &out_name.to_string_lossy(), &format!("mascc-bench trace scripted (bench/trace-scripted.ts): {}", s.description))?;
    drop(sb);
    Ok(out.join(format!("{}.trace.json", s.name)))
}

pub fn main(args: &[String]) -> i32 {
    let (mut out, mut only, mut bin) = (PathBuf::from("crates/conformance/traces"), None::<String>, None::<String>);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) => (f.to_string(), Some(v.to_string())),
            None => (a.clone(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next().cloned());
        match flag.as_str() {
            "--out" => out = value().map(PathBuf::from).unwrap_or(out),
            "--only" => only = value(),
            "--bin" => bin = value(),
            _ => {
                eprintln!("usage: mascc-bench trace scripted [--out <dir>] [--only <name>] [--bin \"<mascc command>\"]");
                return 2;
            }
        }
    }
    let target = mascc_bin_from(bin.as_deref().or(std::env::var("MASCC_BIN").ok().as_deref()));
    for s in SCRIPTS.iter().filter(|s| only.as_deref().is_none_or(|o| o == s.name)) {
        match record_script(s, &out, target.clone()) {
            Ok(p) => println!("{}", p.display()),
            Err(e) => {
                eprintln!("mascc-bench trace scripted: {}: {e}", s.name);
                return 1;
            }
        }
    }
    0
}
