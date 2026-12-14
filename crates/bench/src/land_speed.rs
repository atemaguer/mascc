//! How long `mascc land --dry-run` takes to validate a branch like the ones agents land: a
//! names.ts-style module exporting a few const objects, ~30 test files importing it and changed on the branch, reads of
//! it recorded through the hook, a peer that changed the module and landed first (so the read-version rule has stale
//! reads to judge), and then changed `modules` other modules.
//!
//! ```text
//! mascc-bench land-speed [--files 30] [--lines 40] [--modules 40] [--runs 1] [--cli <mascc>] [--time-cli <mascc>] [--keep]
//! ```
//!
//! `--cli`: the mascc executable that builds the repository (default this checkout's target/release/mascc). `--time-cli`: time another build's landing on it (both
//! share one store). Prints the seconds per run as JSON.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde_json::{json, Value};

use crate::run::to_fixed;

const KEYS: [&str; 8] = ["read", "write", "land", "check", "abort", "peek", "notice", "refresh"];

/// The default build: this checkout's target/release/mascc.
pub fn default_cli() -> PathBuf {
    mascc_conformance::checkout().join("target/release/mascc")
}

/// The shared module, with `version` changing what the peer changes.
pub fn names_module(version: u8) -> String {
    let mut kinds: Vec<&str> = KEYS.to_vec();
    if version >= 1 {
        kinds.push("rebase");
    }
    [
        "// Names shared by the code and its tests.".to_string(),
        String::new(),
        format!("export const KIND = {{\n{}\n}} as const;", kinds.iter().map(|k| format!("  {k}: '{k}',")).collect::<Vec<_>>().join("\n")),
        String::new(),
        format!("export const MODE = {{\n  symbol: 'symbol',\n  line: 'line',\n  {},\n}} as const;", if version >= 2 { "whole: 'whole'" } else { "file: 'file'" }),
        String::new(),
        format!("export const LIMITS = {{\n  maxFiles: {},\n  maxLines: 5000,\n  timeoutMs: 30000,\n}} as const;", if version >= 1 { 400 } else { 200 }),
        String::new(),
        format!(
            "export const RULES = {{\n{}\n}} as const;",
            KEYS.iter().enumerate().map(|(i, k)| format!("  {k}Rule: {{ id: '{k}_rule', order: {i} }},")).collect::<Vec<_>>().join("\n")
        ),
        String::new(),
        "export type Kind = (typeof KIND)[keyof typeof KIND];".into(),
        String::new(),
        format!("export function label(kind: Kind{}): string {{\n  return kind.toUpperCase();\n}}", if version >= 2 { ", verbose: boolean" } else { "" }),
        String::new(),
    ]
    .join("\n")
}

/// Another module of the project (about 400 lines), which the test files don't use.
pub fn other_module(k: usize, version: u8) -> String {
    let v = version != 0;
    let fns: Vec<String> = (0..50)
        .map(|j| {
            [
                format!("/** Step {j} of module {k}. */"),
                format!("export function f{k}_{j}(x: number{}): number {{", if v && j == 0 { ", y = 0" } else { "" }),
                format!("  const kind = KIND.{};", KEYS[j % KEYS.len()]),
                format!("  if (kind.length > {}) return x + {j}{};", j % 7, if v && j == 0 { " + y" } else { "" }),
                format!("  return helper{k}(x, {j});"),
                "}".into(),
                String::new(),
            ]
            .join("\n")
        })
        .collect();
    let mut parts = vec![
        "import { KIND } from './names.js';".to_string(),
        String::new(),
        format!("export const M{k} = {{ id: {k}, kind: KIND.read }} as const;"),
        String::new(),
        format!("function helper{k}(x: number, j: number): number {{\n  return x * j;\n}}"),
        String::new(),
    ];
    parts.extend(fns);
    parts.join("\n")
}

/// One test file importing the module; `lines` lines of uses of each object.
pub fn test_file(i: usize, lines: usize) -> String {
    let body: Vec<String> = (0..lines)
        .map(|j| {
            let k = KEYS[(i + j) % KEYS.len()];
            match j % 4 {
                0 => format!("  assert.equal(KIND.{k}, '{k}');"),
                1 if i % 7 == 3 && j < 8 => "  assert.equal(MODE.file, 'file');".to_string(),
                1 => format!("  assert.ok(LIMITS.maxFiles > {j} && MODE.symbol !== MODE.line);"),
                2 => format!("  assert.equal(RULES.{k}Rule.id, '{k}_rule');"),
                _ if i.is_multiple_of(5) => format!("  assert.equal(label(KIND.{k}), '{}');", k.to_uppercase()),
                _ => format!("  assert.equal(KIND.{k}.length, {});", k.len()),
            }
        })
        .collect();
    let mut out = vec![
        "import assert from 'node:assert/strict';".to_string(),
        "import { test } from 'node:test';".into(),
        "import { KIND, LIMITS, MODE, RULES, label } from '../src/names.js';".into(),
        String::new(),
        format!("test('case {i}', () => {{"),
    ];
    out.extend(body);
    out.push("});".into());
    out.push(String::new());
    out.join("\n")
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .envs([("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@t"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@t")])
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A mascc process's outcome.
pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Run the mascc executable `cli` with the repository's home.
fn run_cli(cli: &Path, home: &Path, args: &[&str], cwd: &Path, input: Option<&str>) -> Result<Out, String> {
    let mut c = Command::new(cli);
    c.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("MASCC_HOME", home.join(".mascc"))
        .env("MASCC_DAEMON", "off")
        .env("NO_COLOR", "1")
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in ["CLAUDE_CONFIG_DIR", "MASCC_DEBUG_CAPTURE", "MASCC_AGENT", "MASCC_TASK"] {
        c.env_remove(k);
    }
    let mut child = c.spawn().map_err(|e| format!("{}: {e}", cli.display()))?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        let _ = stdin.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| format!("{}: {e}", cli.display()))?;
    Ok(Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// The repository: main, alice's workspace `a`, bob's `b`, and the mascc home.
pub struct LandSpeedRepo {
    pub base: PathBuf,
    pub main: PathBuf,
    pub a: PathBuf,
    pub b: PathBuf,
    pub home: PathBuf,
    pub cli: PathBuf,
}

impl LandSpeedRepo {
    pub fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub files: usize,
    pub lines: usize,
    pub modules: usize,
    pub cli: PathBuf,
}

impl Default for Options {
    fn default() -> Options {
        Options { files: 30, lines: 40, modules: 40, cli: default_cli() }
    }
}

fn write(p: &Path, content: &str) -> Result<(), String> {
    fs::write(p, content).map_err(|e| format!("{}: {e}", p.display()))
}

/// alice reads the module, then rewrites every test file through the hook and commits; bob changes the module twice,
/// landing each change, then lands a change to `modules` other modules.
pub fn build_land_speed_repo(o: &Options) -> Result<LandSpeedRepo, String> {
    let tmp = tempfile::Builder::new().prefix("mascc-land-speed-").tempdir().map_err(|e| e.to_string())?.keep();
    let base = fs::canonicalize(&tmp).map_err(|e| e.to_string())?;
    let r = build_in(&base, o);
    if r.is_err() {
        let _ = fs::remove_dir_all(&base);
    }
    r
}

fn build_in(base: &Path, o: &Options) -> Result<LandSpeedRepo, String> {
    let home = base.join("home");
    fs::create_dir(&home).map_err(|e| e.to_string())?;
    let run = |args: &[&str], cwd: &Path, input: Option<&str>| run_cli(&o.cli, &home, args, cwd, input);
    let main = base.join("main");
    fs::create_dir_all(main.join("src")).map_err(|e| e.to_string())?;
    fs::create_dir(main.join("test")).map_err(|e| e.to_string())?;
    git(&main, &["init", "-q", "-b", "main"])?;
    write(&main.join("src/names.ts"), &names_module(0))?;
    for i in 0..o.files {
        write(&main.join(format!("test/f{i}.test.ts")), &test_file(i, 2))?;
    }
    for k in 0..o.modules {
        write(&main.join(format!("src/m{k}.ts")), &other_module(k, 0))?;
    }
    write(&main.join("README.md"), "# demo\n")?;
    git(&main, &["add", "-A"])?;
    git(&main, &["commit", "-q", "-m", "init"])?;
    let wt = |name: &str| -> Result<PathBuf, String> {
        let dir = base.join(format!("wt-{name}"));
        git(&main, &["worktree", "add", "-q", "-b", name, &dir.to_string_lossy()])?;
        fs::canonicalize(&dir).map_err(|e| e.to_string())
    };
    let a = wt("a")?;
    let b = wt("b")?;
    let setup = run(&["setup", "--no-hooks"], &main, None)?;
    if setup.code != 0 {
        return Err(format!("mascc setup: {}", setup.stderr));
    }
    let data_dir = home.join(".mascc").join("repos").join(mascc_stig_core::home::repo_key(&main.join(".git")));
    fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    write(&data_dir.join("policy.json"), r#"{"version":1,"landing":{"reads":"read-set"},"automation":{"sync":"off"}}"#)?;

    let pid = std::process::id();
    let seq = std::cell::Cell::new(0u64);
    let call = |session: &str, cwd: &Path, tool: &str, input: Value, act: Option<&dyn Fn() -> Result<(), String>>| -> Result<(), String> {
        seq.set(seq.get() + 1);
        let id = format!("toolu_speed_{pid}_{}", seq.get());
        let common = json!({ "session_id": session, "cwd": cwd.to_string_lossy(), "tool_name": tool, "tool_input": input, "tool_use_id": id });
        let mut pre = common.clone();
        pre["hook_event_name"] = Value::from("PreToolUse");
        let p = run(&["hook"], cwd, Some(&mascc_stig_core::json::stringify(&pre)))?;
        if p.code != 0 && p.code != 2 {
            return Err(format!("hook: {}", p.stderr));
        }
        if let Some(act) = act {
            act()?;
        }
        let mut post = common;
        post["hook_event_name"] = Value::from("PostToolUse");
        post["tool_response"] = json!({});
        post["duration_ms"] = Value::from(5);
        run(&["hook"], cwd, Some(&mascc_stig_core::json::stringify(&post)))?;
        Ok(())
    };
    let read = |session: &str, cwd: &Path, rel: &str| call(session, cwd, "Read", json!({ "file_path": cwd.join(rel).to_string_lossy() }), None);
    let write_hooked = |session: &str, cwd: &Path, rel: &str, content: &str| {
        let p = cwd.join(rel);
        call(session, cwd, "Write", json!({ "file_path": p.to_string_lossy(), "content": content }), Some(&|| write(&p, content)))
    };
    let commit = |cwd: &Path, msg: &str| -> Result<(), String> {
        git(cwd, &["add", "-A"])?;
        git(cwd, &["commit", "-q", "-m", msg]).map(|_| ())
    };
    let land = |cwd: &Path| -> Result<(), String> {
        let l = run(&["land", "--json"], cwd, None)?;
        if l.code != 0 {
            return Err(format!("bob's landing: {}{}", l.stdout, l.stderr));
        }
        Ok(())
    };

    read("alice", &a, "src/names.ts")?;
    for v in [1u8, 2] {
        read("bob", &b, "src/names.ts")?;
        write_hooked("bob", &b, "src/names.ts", &names_module(v))?;
        commit(&b, &format!("bob: names v{v}"))?;
        land(&b)?;
    }
    if o.modules > 0 {
        read("bob", &b, "src/m0.ts")?;
        for k in 0..o.modules {
            write(&b.join(format!("src/m{k}.ts")), &other_module(k, 1))?;
        }
        commit(&b, "bob: other modules")?;
        land(&b)?;
    }
    for i in 0..o.files {
        if i == o.files / 2 {
            read("alice", &a, "src/names.ts")?;
        }
        read("alice", &a, &format!("test/f{i}.test.ts"))?;
        write_hooked("alice", &a, &format!("test/f{i}.test.ts"), &test_file(i, o.lines))?;
    }
    commit(&a, "alice: tests")?;
    Ok(LandSpeedRepo { base: base.to_path_buf(), main, a, b, home, cli: o.cli.clone() })
}

/// `mascc land --dry-run --json` in alice's workspace.
#[derive(Debug, Clone)]
pub struct DryRun {
    pub seconds: f64,
    pub code: i32,
    pub result: String,
    /// `kind: message`, sorted.
    pub findings: Vec<String>,
}

pub fn time_dry_run(r: &LandSpeedRepo, extra: &[&str], cli: Option<&Path>) -> Result<DryRun, String> {
    let cli = cli.unwrap_or(&r.cli);
    let mut args = vec!["land", "--dry-run", "--json"];
    args.extend_from_slice(extra);
    let t0 = Instant::now();
    let out = run_cli(cli, &r.home, &args, &r.a, None)?;
    let seconds = t0.elapsed().as_secs_f64();
    let parsed: Value = serde_json::from_str(&out.stdout).map_err(|_| format!("land --dry-run: {}{}", out.stdout, out.stderr))?;
    let res = &parsed["results"][0];
    let list = if res["findings"].is_array() { &res["findings"] } else { &res["blocking"] };
    let mut findings: Vec<String> = list
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| format!("{}: {}", f["kind"].as_str().unwrap_or("undefined"), f["message"].as_str().unwrap_or("undefined")))
        .collect();
    // JavaScript's default sort: by UTF-16 code units.
    findings.sort_by(|x, y| x.encode_utf16().cmp(y.encode_utf16()));
    Ok(DryRun { seconds, code: out.code, result: res["result"].as_str().unwrap_or("?").to_string(), findings })
}

fn fixed_num(x: f64, digits: usize) -> Value {
    mascc_stig_core::json::num(to_fixed(x, digits).parse::<f64>().unwrap_or(f64::NAN))
}

/// `mascc-bench land-speed …`.
pub fn main(argv: &[String]) -> Result<(), String> {
    let arg = |name: &str| argv.iter().position(|a| a == &format!("--{name}")).and_then(|i| argv.get(i + 1)).cloned();
    let num = |name: &str, d: usize| arg(name).map_or(d as f64, |v| crate::run::js_number_of(&v));
    let resolve = |p: String| mascc_stig_core::home::resolve(Path::new(&p));
    let o = Options {
        files: num("files", 30) as usize,
        lines: num("lines", 40) as usize,
        modules: num("modules", 40) as usize,
        cli: arg("cli").map(resolve).unwrap_or_else(default_cli),
    };
    let t0 = Instant::now();
    let r = build_land_speed_repo(&o)?;
    let setup_seconds = t0.elapsed().as_secs_f64();
    let result = (|| {
        let runs = num("runs", 1) as usize;
        let time_cli = arg("time-cli").map(resolve).unwrap_or_else(|| r.cli.clone());
        let mut times = Vec::new();
        let mut last = None;
        for _ in 0..runs {
            let d = time_dry_run(&r, &[], Some(&time_cli))?;
            times.push(d.seconds);
            last = Some(d);
        }
        let mut out = json!({
            "files": o.files, "lines": o.lines, "modules": o.modules, "cli": o.cli.to_string_lossy(), "timeCli": time_cli.to_string_lossy(),
            "setupSeconds": fixed_num(setup_seconds, 1), "seconds": times.iter().map(|t| fixed_num(*t, 2)).collect::<Vec<_>>(),
        });
        // `result: last?.result, findings: last?.findings`: undefined (left out) without a run.
        if let Some(d) = last {
            out["result"] = Value::from(d.result);
            out["findings"] = Value::from(d.findings);
        }
        println!("{}", mascc_stig_core::json::pretty(&out));
        Ok(())
    })();
    if argv.iter().any(|a| a == "--keep") {
        eprintln!("kept {}", r.base.display());
    } else {
        r.cleanup();
    }
    result
}
