//! The live bench with scripted agents: no
//! model is called. Every run drives this workspace's target/release/mascc (`cargo build --release` first) in its own
//! temporary directory. The runs are serialized: a warn run points the process's MASCC_HOME at its store while it lasts.

#![allow(clippy::regex_creation_in_loops)] // scripted agents: clarity over speed

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mascc_bench::live::{self, live_condition, live_run, AgentCall, LiveConfig};
use mascc_bench::live_agent::{parse_agent_output, Agent, AgentRun, RunKind};
use mascc_bench::live_report::{headline_summary, to_csv, to_markdown};
use mascc_bench::sim::{self, git, git_ok, tests_pass};
use mascc_bench::workload::{renamed, Change, LongParams, TaskKind};
use regex::Regex;
use serde_json::{json, Value};

static RUNS: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    RUNS.lock().unwrap_or_else(|e| e.into_inner())
}

fn cfg(name: &str) -> LiveConfig {
    LiveConfig { only: Some(vec![4, 5]), agents: 2, model: "fake".into(), budget_usd: 0.0, timeout_ms: 60_000, keep: true, ..LiveConfig::new(live_condition(name).unwrap()) }
}

fn run_of(task: i64, attempt: i64, kind: RunKind) -> AgentRun {
    AgentRun {
        task,
        attempt,
        kind,
        exit: Some(0),
        ms: 1000.0,
        cost_usd: Some(0.01),
        input_tokens: 10.0,
        cache_read_tokens: 100.0,
        cache_creation_tokens: 5.0,
        output_tokens: 20.0,
        turns: Some(3.0),
        ..AgentRun::default()
    }
}

#[derive(Debug, Clone)]
struct Seen {
    task: usize,
    kind: RunKind,
    settings: Option<PathBuf>,
    text: String,
}

/// A scripted agent for t4 (a new caller of f2_3) and t5 (f2_3's signature): what a careful agent does on the code it
/// sees (live.test.ts fakeAgent).
fn fake_agent(c: &AgentCall, seen: &Mutex<Vec<Seen>>) -> AgentRun {
    let t = c.task;
    seen.lock().unwrap().push(Seen { task: t.id, kind: c.kind, settings: c.settings.map(Path::to_path_buf), text: c.text.to_string() });
    let file = |rel: &str| c.wt.join(rel);
    let module = file(&format!("pkg/m{}.py", t.target_module));
    let def_re = Regex::new(&format!(r"def {}\(([^)]*)\)", t.target)).unwrap();
    let params = || def_re.captures(&fs::read_to_string(&module).unwrap()).unwrap()[1].to_string();
    if t.kind == TaskKind::Signature {
        if c.kind != RunKind::Repair {
            let ps: Vec<String> = params().split(',').map(|p| p.trim().to_string()).collect();
            let src = fs::read_to_string(&module).unwrap();
            let old = def_re.find(&src).unwrap().as_str().to_string();
            let mut nps = ps.clone();
            nps.push(format!("p{}", ps.len()));
            fs::write(&module, src.replace(&old, &format!("def {}({})", t.target, nps.join(", ")))).unwrap();
        }
        // Every call with fewer arguments than the definition now takes gets 1 for the rest.
        let arity = params().split(',').count();
        let call = Regex::new(&format!(r"(^|[^ ]|[^f] |[^e]f |[^d]ef )\b{}\(([^()]*)\)", t.target)).unwrap();
        for dir in ["pkg", "tests"] {
            for e in fs::read_dir(file(dir)).unwrap().flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("py") {
                    continue;
                }
                let src = fs::read_to_string(&p).unwrap();
                let out = call.replace_all(&src, |m: &regex::Captures| {
                    let mut a: Vec<String> = m[2].split(',').map(|x| x.trim().to_string()).collect();
                    while a.len() < arity {
                        a.push("1".into());
                    }
                    format!("{}{}({})", &m[1], t.target, a.join(", "))
                });
                if out != src {
                    fs::write(&p, out.as_ref()).unwrap();
                }
            }
        }
    } else if t.kind == TaskKind::Caller {
        let cm = t.caller_module.unwrap();
        let g = format!("g{}_{}", t.id, t.salt % 1000);
        let mut args = vec!["x".to_string()];
        args.extend((1..params().split(',').count()).map(|_| "1".to_string()));
        let mut f = fs::OpenOptions::new().append(true).open(file(&format!("pkg/m{cm}.py"))).unwrap();
        write!(f, "\n\ndef {g}(x):\n    return m{}.{}({}) + 1\n", t.target_module, t.target, args.join(", ")).unwrap();
        if c.text.contains("add a test test_") {
            let mut f = fs::OpenOptions::new().append(true).open(file(&format!("tests/test_m{cm}.py"))).unwrap();
            write!(f, "\n\ndef test_{g}():\n    assert isinstance(m{cm}.{g}(1), int)\n").unwrap();
        }
    }
    run_of(t.id as i64, c.attempt, c.kind)
}

fn cleanup(r: &Value) {
    if let Some(repo) = r["repo"].as_str() {
        let _ = fs::remove_dir_all(repo);
    }
}

fn n(r: &Value, k: &str) -> f64 {
    r[k].as_f64().unwrap_or(f64::NAN)
}

fn logs(r: &Value) -> String {
    r["log"].as_array().unwrap().iter().map(|l| l.as_str().unwrap().to_string()).collect::<Vec<_>>().join("\n")
}

// TS: 'live control "none": no mascc; the write skew lands broken, is reverted, and the task is redone and lands'
#[test]
fn live_control_none() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let r = live_run(&cfg("none"), &|c| fake_agent(c, &seen)).unwrap();
    assert_eq!(r["mascc"], json!(false));
    assert_eq!([n(&r, "testSeconds"), n(&r, "coverage"), r["visibleTests"].as_array().unwrap().len() as f64, n(&r, "brokenPassedVisible")], [0.0, 1.0, 16.0, 0.0]);
    assert!(!Path::new(r["repo"].as_str().unwrap()).join("mascc-home").exists(), "no mascc store");
    assert!(seen.lock().unwrap().iter().all(|s| s.settings.is_none()), "no hooks");
    assert_eq!(r["calls"], Value::Null);
    assert_eq!([n(&r, "correct"), n(&r, "broken"), n(&r, "brokenFixed"), n(&r, "rejections")], [2.0, 1.0, 1.0, 0.0], "{}", logs(&r));
    let seen = seen.lock().unwrap();
    let redo = seen.iter().find(|s| s.kind == RunKind::Redo).expect("a redo");
    assert!(redo.task == 5 && redo.text.contains("broke the tests on main"));
    let m = &r["metrics"];
    assert_eq!([n(m, "agentRuns"), n(m, "redos"), n(m, "agentMs"), n(m, "turns")], [3.0, 1.0, 3000.0, 9.0]);
    assert!((n(m, "costUsd") - 0.03).abs() < 1e-9);
    assert!(n(m, "landMaxMs") <= n(m, "makespanMs"));
    assert!((n(m, "correctPerUsd") - 2.0 / 0.03).abs() < 1e-6);
    cleanup(&r);
}

// TS: 'live control "none+ci": the merge queue rejects the write skew; the repair turn gets the test output; nothing breaks main'
#[test]
fn live_control_none_ci() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let r = live_run(&cfg("none+ci"), &|c| fake_agent(c, &seen)).unwrap();
    assert_eq!([n(&r, "correct"), n(&r, "broken"), n(&r, "rejections"), n(&r, "rejectionsThatWouldHavePassed")], [2.0, 0.0, 1.0, 0.0], "{}", logs(&r));
    assert_eq!(r["rejectionDetails"][0]["findings"][0]["kind"], json!("tests"));
    let seen = seen.lock().unwrap();
    let repair = seen.iter().find(|s| s.kind == RunKind::Repair).expect("a repair");
    assert!(repair.task == 5 && repair.text.contains("merge queue's test run said") && repair.text.contains("f2_3"), "{}", repair.text);
    assert_eq!([n(&r["metrics"], "repairs"), n(&r["metrics"], "redos")], [1.0, 0.0]);
    // The probe: off the clock, from the commits recorded at the rejection.
    let p = &r["probes"][0];
    assert_eq!(p["task"], json!(5));
    assert_eq!(p["wouldPass"], json!(false), "the write skew would have broken main");
    assert!(n(p, "atMs") >= n(&r["metrics"], "makespanMs"));
    let main = Path::new(r["repo"].as_str().unwrap()).join("main");
    assert_eq!(p["main"].as_str().unwrap(), git(&main, &["rev-parse", "main^1"]));
    assert!(!git_ok(&main, &["merge-base", "--is-ancestor", p["tip"].as_str().unwrap(), "main"]), "the probed tip is the pre-repair branch");
    let dir = Path::new(r["repo"].as_str().unwrap()).join("reprobe");
    git(&main, &["worktree", "add", "-q", "--detach", &dir.to_string_lossy(), p["main"].as_str().unwrap()]);
    assert!(git_ok(&dir, &["-c", "user.name=t", "-c", "user.email=t@example.com", "merge", "-q", "--no-edit", p["tip"].as_str().unwrap()]));
    assert!(!tests_pass(&dir), "probing those commits again gives the same answer");
    cleanup(&r);
}

// TS: 'live "baseline" keeps mascc's hooks and store, and also redoes a broken landing; the report has a row per run and per condition'
#[test]
fn live_baseline_keeps_hooks_and_store() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let none = live_run(&LiveConfig { keep: false, ..cfg("none") }, &|c| fake_agent(c, &Mutex::new(Vec::new()))).unwrap();
    let r = live_run(&cfg("baseline"), &|c| fake_agent(c, &seen)).unwrap();
    assert_eq!(r["mascc"], json!(true));
    assert!(Path::new(r["repo"].as_str().unwrap()).join("mascc-home").exists());
    assert!(seen.lock().unwrap().iter().all(|s| s.settings.as_ref().is_some_and(|p| p.exists())), "hooks passed with --settings");
    assert_eq!([n(&r, "calls"), n(&r, "broken"), n(&r, "brokenFixed"), n(&r, "correct")], [0.0, 1.0, 1.0, 2.0], "{}", logs(&r));
    cleanup(&r);
    let all = [none.clone(), r.clone(), none.clone()];
    let csv = to_csv(&all);
    let lines: Vec<&str> = csv.trim().split('\n').collect();
    assert_eq!(lines.len(), 4);
    assert!(Regex::new(r"^condition,rep,correct,broken,brokenFixed,.*makespanS.*correctPerHour,correctPerUsd,agent,seed,block,pos,sandboxDenials$").unwrap().is_match(lines[0]));
    assert!(lines[3].starts_with("none,2,2,1,1,"), "{}", lines[3]);
    let md = to_markdown(&all, &[("model".into(), "fake".into())]);
    assert!(md.contains("| none | 2 runs | 4 | 2 | 2 |"), "{md}");
    assert!(md.contains("| baseline | 1 | 2 | 1 | 1 |"));
}

// TS: 'the oracle decides correctness: kept outside the workspaces and the repository, it ignores a failing visible suite'
#[test]
fn the_oracle_decides_correctness() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let wts = Mutex::new(Vec::<PathBuf>::new());
    let r = live_run(&cfg("none"), &|c| {
        wts.lock().unwrap().push(c.wt.to_path_buf());
        assert!(!c.wt.join("oracle.py").exists() && !c.wt.join("visible.py").exists(), "no harness file in a workspace");
        if c.task.id == 4 {
            let mut f = fs::OpenOptions::new().append(true).open(c.wt.join("tests/test_m3.py")).unwrap();
            write!(f, "\n\ndef test_bogus():\n    assert False\n").unwrap();
        }
        fake_agent(c, &seen)
    })
    .unwrap();
    let repo = Path::new(r["repo"].as_str().unwrap());
    assert!(repo.join("oracle/oracle.py").exists());
    let main = repo.join("main");
    assert!(!git(&main, &["ls-files"]).split('\n').any(|f| f.contains("oracle") || f.contains("visible.py")));
    assert!(wts.lock().unwrap().len() >= 2);
    assert!(logs(&r).lines().any(|l| l == "t4 (caller f2_3): landed"), "{}", logs(&r));
    assert!(!tests_pass(&main), "the visible suite on main fails (the bogus test)");
    assert_eq!([n(&r, "correct"), n(&r, "broken"), n(&r, "brokenFixed"), n(&r, "brokenPassedVisible")], [2.0, 1.0, 1.0, 0.0]);
    cleanup(&r);
}

// TS: 'a weak visible suite (--coverage 0): the merge queue lets the write skew through; the oracle counts it broken, then it is redone'
#[test]
fn a_weak_visible_suite() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let r = live_run(&LiveConfig { coverage: 0.0, ..cfg("none+ci") }, &|c| fake_agent(c, &seen)).unwrap();
    assert_eq!(n(&r, "coverage"), 0.0);
    assert_eq!(r["visibleTests"], json!([]));
    let seen = seen.lock().unwrap();
    assert!(!seen.iter().find(|s| s.task == 4).unwrap().text.contains("add a test"));
    assert_eq!([n(&r, "rejections"), n(&r, "broken"), n(&r, "brokenPassedVisible"), n(&r["metrics"], "brokenPassedVisible")], [0.0, 1.0, 1.0, 1.0], "{}", logs(&r));
    assert!(logs(&r).lines().any(|l| l == "t5 (signature f2_3): landed BROKEN (the visible suite passed), reverted; redo"), "{}", logs(&r));
    let redo = seen.iter().find(|s| s.kind == RunKind::Redo).unwrap();
    assert!(redo.text.contains("a fuller test suite that is not in the repository failed"));
    assert!(Regex::new(r"FAIL test_m\d\.py::test_g4_\d+: TypeError").unwrap().is_match(&redo.text), "{}", redo.text);
    assert_eq!([n(&r, "correct"), n(&r, "brokenFixed")], [2.0, 1.0]);
    let csv = to_csv(std::slice::from_ref(&r));
    assert!(csv.split('\n').nth(1).unwrap().starts_with("none+ci,1,2,1,1,1,"));
    assert!(to_markdown(std::slice::from_ref(&r), &[]).contains("## Agent claude, model fake, tests 0 s, coverage 0, allowlist v2\n"));
    cleanup(&r);
}

// TS: 'test duration: the merge queue pays --test-seconds on every run; the ground truth does not'
#[test]
fn test_duration() {
    let _g = serial();
    let none_seen = Mutex::new(Vec::new());
    let ci = live_run(&LiveConfig { keep: false, test_seconds: 1.0, ..cfg("none+ci") }, &|c| fake_agent(c, &none_seen)).unwrap();
    assert_eq!([n(&ci, "correct"), n(&ci, "rejections"), n(&ci, "broken"), n(&ci, "testSeconds")], [2.0, 1.0, 0.0, 1.0]);
    assert!(n(&ci["metrics"], "makespanMs") >= 3000.0);
    // none: no queue. The oracle runs after each landing and the visible check after the broken one; with a 20 s suite
    // (TS: 2 s; more margin on a loaded machine), paying it even once would put the last landing after 20 s.
    let none = live_run(&LiveConfig { keep: false, test_seconds: 20.0, ..cfg("none") }, &|c| fake_agent(c, &none_seen)).unwrap();
    assert_eq!([n(&none, "correct"), n(&none, "broken"), n(&none, "brokenFixed")], [2.0, 1.0, 1.0]);
    assert!(n(&none["metrics"], "makespanMs") < 20_000.0, "makespan {}", n(&none["metrics"], "makespanMs"));
    assert!(live::bash_timeout_env(0.0).is_empty());
    assert_eq!(live::bash_timeout_env(120.0), [("BASH_DEFAULT_TIMEOUT_MS".to_string(), "210000".to_string()), ("BASH_MAX_TIMEOUT_MS".into(), "210000".into())]);
}

// TS: 'coverage is the same in every condition for a seed: mascc or not, the same visible suite and the same prompts'
#[test]
fn coverage_is_the_same_in_every_condition() {
    let _g = serial();
    let mut runs = Vec::new();
    for c in ["none", "none+ci", "baseline"] {
        let seen = Mutex::new(Vec::new());
        let r = live_run(&LiveConfig { keep: false, coverage: 0.5, ..cfg(c) }, &|x| fake_agent(x, &seen)).unwrap();
        let mut initial: Vec<String> = seen.into_inner().unwrap().into_iter().filter(|s| s.kind == RunKind::Initial).map(|s| s.text).collect();
        initial.sort();
        runs.push((r, initial));
    }
    assert_eq!(runs[0].0["visibleTests"].as_array().unwrap().len(), 8);
    for b in &runs[1..] {
        assert_eq!(b.0["visibleTests"], runs[0].0["visibleTests"]);
        assert_eq!(n(&b.0, "coverage"), 0.5);
        assert_eq!(b.1, runs[0].1);
    }
}

// TS: 'the runner parameter preserves Codex usage and unknown cost in controls and aggregate reports'
#[test]
fn the_runner_preserves_codex_usage_and_unknown_cost() {
    let _g = serial();
    let usage = json!({"input_tokens": 321, "cached_input_tokens": 120, "cache_write_input_tokens": 20, "output_tokens": 45, "reasoning_output_tokens": 12});
    let events = [json!({"type": "thread.started", "thread_id": "test"}), json!({"type": "turn.started"}), json!({"type": "turn.completed", "usage": usage})];
    let jsonl: String = events.iter().map(|e| e.to_string() + "\n").collect();
    for condition in ["none", "none+ci", "baseline"] {
        let config = LiveConfig { agent: Agent::Codex, only: Some(vec![1]), agents: 1, max_recoveries: 0, workspaces: "mascc".into(), keep: false, ..LiveConfig::new(live_condition(condition).unwrap()) };
        let r = live_run(&config, &|c| {
            assert_eq!(c.cfg.agent, Agent::Codex);
            if condition != "none" && condition != "none+ci" {
                let hooks = fs::read_to_string(c.settings.unwrap()).unwrap();
                assert!(hooks.contains("hook --agent codex"), "{hooks}");
                assert!(c.home.exists());
            } else {
                assert!(c.settings.is_none());
                assert!(!c.home.exists(), "the control has no mascc store");
            }
            assert_eq!(c.task.kind, TaskKind::Body);
            let file = c.wt.join(format!("pkg/m{}.py", c.task.target_module));
            let text = fs::read_to_string(&file).unwrap();
            let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
            let i = lines.iter().position(|l| l.starts_with(&format!("def {}(", c.task.target))).unwrap();
            lines[i + 1] = Regex::new(r"\+ \d+$").unwrap().replace(&lines[i + 1], format!("+ {}", c.task.salt % 9 + 1).as_str()).into_owned();
            fs::write(&file, lines.join("\n")).unwrap();
            let mut ar = AgentRun { agent: Some(Agent::Codex), task: c.task.id as i64, attempt: c.attempt, kind: c.kind, exit: Some(0), ms: 100.0, ..AgentRun::default() };
            parse_agent_output(Agent::Codex, &jsonl).unwrap().apply(&mut ar);
            ar
        })
        .unwrap();
        assert_eq!([n(&r, "correct"), n(&r, "broken")], [1.0, 0.0], "{condition}: {}", logs(&r));
        assert_eq!(r["costUsd"], Value::Null);
        assert_eq!(r["metrics"]["costUsd"], Value::Null);
        assert_eq!(r["metrics"]["correctPerUsd"], Value::Null);
        assert_eq!(n(&r["metrics"], "inputTokens"), 321.0);
        assert_eq!(n(&r["metrics"], "cacheReadTokens"), 120.0);
        assert_eq!(r["agentRuns"][0]["usage"]["reasoning_output_tokens"], json!(12));
        if condition.starts_with("none") {
            assert_eq!(r["workspaces"], json!("git"), "controls still override mascc workspace creation");
            assert_eq!(r["calls"], Value::Null);
        }
        let csv = to_csv(std::slice::from_ref(&r));
        let rows: Vec<Vec<&str>> = csv.trim_end().split('\n').map(|l| l.split(',').collect()).collect();
        let col = |k: &str| rows[0].iter().position(|c| *c == k).unwrap();
        assert_eq!(rows[1][col("costUsd")], "");
        assert_eq!(rows[1][col("correctPerUsd")], "");
        let md = to_markdown(std::slice::from_ref(&r), &[("agent".into(), "codex".into())]);
        let mut header: Vec<String> = Vec::new();
        let mut checked = 0;
        for line in md.split('\n') {
            if line.starts_with("| condition |") {
                header = line.split('|').map(|c| c.trim().to_string()).collect();
            }
            if !line.starts_with(&format!("| {condition} |")) {
                continue;
            }
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            for column in ["costUsd", "correctPerUsd"] {
                if let Some(i) = header.iter().position(|h| h == column) {
                    assert_eq!(cells[i], "—");
                    checked += 1;
                }
            }
        }
        assert!(checked >= 2, "unknown costs and dollar rates remain unknown in the report");
    }
}

/// A `mascc` executable that appends its arguments to `log` and runs the build.
fn fake_bin(dir: &Path) -> (PathBuf, PathBuf) {
    let bin = dir.join("mascc");
    let log = dir.join("calls.log");
    fs::write(&bin, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n", log.display(), sim::default_bin().display())).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

// TS (bin.test.ts): 'live --bin: the hooks come from `<bin> setup --print`; the git hooks and the mascc on the PATH run the executable'
#[test]
fn live_bin_hooks_git_hooks_and_the_path_run_the_executable() {
    let _g = serial();
    let dir = tempfile::Builder::new().prefix("mascc-bench-bin-").tempdir().unwrap();
    let (bin, log) = fake_bin(&dir.path().canonicalize().unwrap());
    let calls = || fs::read_to_string(&log).unwrap_or_default().trim().split('\n').map(str::to_string).collect::<Vec<_>>();
    let seen = Mutex::new(Vec::<(String, String, String, usize)>::new());
    let config = LiveConfig { only: Some(vec![4]), agents: 1, max_recoveries: 0, bin: Some(bin.clone()), ..cfg("warn+uncommitted") };
    let r = live_run(&LiveConfig { keep: false, ..config }, &|c| {
        let path_mascc = c.cfg.path_prefix.as_ref().unwrap().join("mascc");
        let common = git(c.wt, &["rev-parse", "--git-common-dir"]);
        let before = calls().len();
        Command::new(&path_mascc).arg("policy").current_dir(c.wt).output().unwrap();
        seen.lock().unwrap().push((
            fs::read_to_string(c.settings.unwrap()).unwrap(),
            fs::read_to_string(&path_mascc).unwrap(),
            fs::read_to_string(c.wt.join(common).join("hooks/post-commit")).unwrap(),
            calls().len() - before,
        ));
        AgentRun { task: c.task.id as i64, attempt: c.attempt, kind: c.kind, exit: Some(0), ms: 1000.0, cost_usd: Some(0.0), turns: Some(1.0), ..AgentRun::default() }
    })
    .unwrap();
    let _ = r;
    assert!(calls().iter().any(|c| c == "setup --agent claude-code --print"), "{:?}", calls());
    let seen = seen.lock().unwrap();
    let (settings, path_mascc, git_hook, ran) = &seen[0];
    assert!(settings.contains("\"PreToolUse\""));
    assert_eq!(path_mascc, &format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", bin.display()));
    assert_eq!(*ran, 1, "the mascc on the PATH runs the executable");
    assert!(Regex::new(r"'[^']*/bin/mascc' check --all --warn --quiet").unwrap().is_match(git_hook), "{git_hook}");
}

// ---------------------------------------------------------------- the long workload (long.test.ts)

const LONG: LongParams = LongParams { features: 1, feature_modules: 3, disruptors: 1, revise: None };

fn long_cfg(name: &str) -> LiveConfig {
    LiveConfig { long_workload: true, long: LONG, skew: 0.0, tasks: 0, agents: 2, model: "fake".into(), budget_usd: 0.0, timeout_ms: 60_000, keep: true, ..LiveConfig::new(live_condition(name).unwrap()) }
}

#[derive(Default, Clone, Copy)]
struct LongOpts {
    adapt: bool,
    step_ms: u64,
    landed_only: bool,
    refreshed: bool,
    claude: bool,
    feature_first: bool,
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// One `mascc hook` call, as Claude Code makes it: its additionalContext.
fn hook(c: &AgentCall, payload: &Value) -> Option<String> {
    let bin = c.cfg.bin.clone().unwrap_or_else(sim::default_bin);
    let mut child = Command::new(bin)
        .arg("hook")
        .current_dir(c.wt)
        .env("MASCC_HOME", c.home)
        .env("MASCC_DAEMON", "off")
        .env("MASCC_TASK", format!("task-{}", c.task.id))
        // The sync's time budget (default a few seconds) runs out on a loaded machine; these tests check what it does.
        .env("MASCC_SYNC_BUDGET_MS", "60000")
        // In a sandbox (`--workspaces sandbox`): its state directory and the remote helper, as the agent's hooks inherit.
        .envs(c.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    serde_json::from_slice::<Value>(&out.stdout).ok()?["hookSpecificOutput"]["additionalContext"].as_str().map(str::to_string)
}

/// How the helper is called now, from its module's text: `h0.h0(x)`, `h0.h0(x, 1)`, `h0.h0_v2(x)` or `h0.h0(x)[0]`.
fn call_of(src: &str, h: &str) -> String {
    let def = Regex::new(&format!(r"def ({h}(?:_v2)?)\(([^)]*)\)")).unwrap().captures(src).unwrap();
    let arity = def[2].split(',').filter(|x| !x.trim().is_empty()).count();
    let mut args = vec!["x".to_string()];
    args.extend((1..arity).map(|_| "1".to_string()));
    let tuple = Regex::new(r"return \(.*, x\)").unwrap().is_match(src);
    format!("{h}.{}({}){}", &def[1], args.join(", "), if tuple { "[0]" } else { "" })
}

/// How long a scripted agent waits at most for what it waits for (a warning, a sync, main moving): a deadline load
/// can't reach (a loaded machine takes tens of seconds for what a quiet one does in one). A run that works ends each wait
/// as soon as what it waits for comes, so the deadline costs nothing then.
const WAIT: Duration = Duration::from_secs(300);

/// A scripted agent brings main into its workspace (`git merge --autostash main`), as an agent would: when another git
/// process holds the workspace's lock, it tries again (until [`WAIT`]); any other failure panics with git's message.
fn merge_main(wt: &Path) {
    let until = Instant::now() + WAIT;
    loop {
        let o = Command::new("git").args(["merge", "-q", "--autostash", "--no-edit", "main"]).current_dir(wt).stdin(Stdio::null()).output().unwrap();
        if o.status.success() {
            return;
        }
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(err.contains(".lock") && Instant::now() < until, "git merge --autostash main in {}: {err}", wt.display());
        eprintln!("git merge --autostash main in {}, tried again: {}", wt.display(), err.trim());
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A scripted agent for the long workload (long.test.ts longAgent): through mascc's hooks when the condition has them.
fn long_agent(c: &AgentCall, o: LongOpts, seen: &Mutex<Vec<(usize, Vec<String>)>>) -> AgentRun {
    let t0 = Instant::now();
    let t = c.task;
    let session = format!("fake-t{}-{}", t.id, c.attempt);
    let notes: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let file = |rel: &str| c.wt.join(rel);
    let tool = |name: &str, input: Value, mutate: &dyn Fn(), response: &dyn Fn() -> Value| {
        if c.settings.is_none() {
            mutate();
            return;
        }
        let id = format!("toolu_fake_{}", SEQ.fetch_add(1, Ordering::Relaxed) + 1);
        let base = json!({"session_id": session, "cwd": c.wt, "tool_name": name, "tool_input": input, "tool_use_id": id, "prompt_id": format!("p_{session}")});
        let with = |extra: Value| {
            let mut b = base.clone();
            for (k, v) in extra.as_object().unwrap() {
                b[k] = v.clone();
            }
            b
        };
        let pre = hook(c, &with(json!({"hook_event_name": "PreToolUse"})));
        mutate();
        let resp = response();
        let post = hook(c, &with(json!({"hook_event_name": "PostToolUse", "tool_response": resp, "duration_ms": 1})));
        let batch = o.claude.then(|| hook(c, &with(json!({"hook_event_name": "PostToolBatch", "tool_calls": [{"tool_name": name, "tool_input": input, "tool_use_id": id, "tool_response": resp}]})))).flatten();
        for x in [pre, post, batch].into_iter().flatten() {
            if o.landed_only && x.contains("main now has") {
                assert!(Regex::new(r"return \(.*, x\)").unwrap().is_match(&git(c.wt, &["show", &format!("main:pkg/{}.py", t.target)])), "the return change is on main when the landed warning arrives");
            }
            notes.lock().unwrap().push(x);
        }
    };
    let read = |rel: &str| -> String {
        let abs = file(rel);
        let content = fs::read_to_string(&abs).unwrap();
        let lines = content.split('\n').count() - 1;
        tool("Read", json!({"file_path": abs}), &|| {}, &|| json!({"type": "text", "file": {"filePath": abs, "content": content, "startLine": 1, "numLines": lines, "totalLines": lines}}));
        fs::read_to_string(&abs).unwrap()
    };
    let edit = |rel: &str, to: &str| {
        let abs = file(rel);
        let from = fs::read_to_string(&abs).unwrap();
        if from == to {
            return;
        }
        tool(
            "Edit",
            json!({"file_path": abs, "old_string": from, "new_string": to}),
            &|| fs::write(&abs, to).unwrap(),
            &|| json!({"filePath": abs, "oldString": from, "newString": to, "originalFile": from, "replaceAll": false, "userModified": false}),
        );
    };
    let has = |pred: &dyn Fn(&str) -> bool| notes.lock().unwrap().iter().any(|n| pred(n));
    let sleep = |ms: u64| std::thread::sleep(Duration::from_millis(ms));
    if c.settings.is_some() {
        hook(c, &json!({"hook_event_name": "SessionStart", "session_id": session, "cwd": c.wt, "source": "startup"}));
    }
    if c.settings.is_some() && o.claude {
        // A shell command its --allowedTools don't allow: PreToolUse and PermissionRequest, then no Post event.
        let id = format!("toolu_fake_{}", SEQ.fetch_add(1, Ordering::Relaxed) + 1);
        let denied = json!({"session_id": session, "cwd": c.wt, "tool_name": "Bash", "tool_input": {"command": "find . -name \"*.py\""}});
        let mut pre = denied.clone();
        pre["hook_event_name"] = json!("PreToolUse");
        pre["tool_use_id"] = json!(id);
        hook(c, &pre);
        let mut perm = denied.clone();
        perm["hook_event_name"] = json!("PermissionRequest");
        hook(c, &perm);
        let mut call = denied.clone();
        call["tool_use_id"] = json!(id);
        hook(c, &json!({"session_id": session, "cwd": c.wt, "hook_event_name": "PostToolBatch", "tool_calls": [call]}));
    }
    let h = t.target.clone();
    let modules = || -> Vec<String> {
        let re = Regex::new(r"^m\d+\.py$").unwrap();
        let mut v: Vec<String> = fs::read_dir(file("pkg")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|f| re.is_match(f)).map(|f| format!("pkg/{f}")).collect();
        v.sort();
        v
    };
    if t.kind == TaskKind::Disruptor {
        let src = read(&format!("pkg/{h}.py"));
        sleep(o.step_ms);
        let ret = Regex::new(r"(?m)return (.*)$").unwrap();
        let next = match t.change {
            Some(Change::Param) => ret.replace(&src.replace(&format!("def {h}(x):"), &format!("def {h}(x, scale):")), "return ($1) * scale").into_owned(),
            Some(Change::Rename) => src.replace(&format!("def {h}("), &format!("def {}(", renamed(&h))),
            _ => ret.replace(&src, "return ($1, x)").into_owned(),
        };
        edit(&format!("pkg/{h}.py"), &next);
        let call = call_of(&next, &h);
        // The old form of a call (`h0.h0(x)`, not `h0.h0(x)[0]`).
        let old = Regex::new(&format!(r"{h}\.{h}\(x\)([^\[]|$)")).unwrap();
        let update_calls = || {
            for rel in modules() {
                let s = fs::read_to_string(file(&rel)).unwrap();
                if old.is_match(&s) {
                    edit(&rel, &old.replace_all(&s, format!("{call}$1").as_str()));
                }
            }
        };
        update_calls();
        if o.feature_first {
            let landed = |n: &str| Regex::new(r"main has (a call|\d+ calls) of ").unwrap().is_match(n) || n.contains("The calls to update: ");
            let until = Instant::now() + WAIT;
            while Instant::now() < until {
                if has(&landed) {
                    break;
                }
                read(&format!("pkg/{h}.py"));
                sleep(100);
            }
            assert!(has(&landed), "the disruptor was told about the new calls: {}", notes.lock().unwrap().join("\n---\n"));
            if !has(&|n| n.contains("mascc merged main")) {
                merge_main(c.wt);
            }
            update_calls();
        }
    } else {
        let helper_at_start = read(&format!("pkg/{h}.py"));
        // Whether this workspace's history has a change to the helper (the disruptor's): only the first commit wrote it.
        let helper_changed = || git(c.wt, &["rev-list", "--count", "HEAD", "--", &format!("pkg/{h}.py")]).parse::<u32>().unwrap_or(0) > 1;
        let call = Mutex::new(call_of(&helper_at_start, &h));
        let told = Mutex::new(false);
        let rewrite = || {
            let re = Regex::new(&format!(r"(def feat{}_\d+\(x\):\n    return )[^\n]*?( \* 2 \+ \d+)", t.id)).unwrap();
            for rel in modules() {
                let s = fs::read_to_string(file(&rel)).unwrap();
                let cl = call.lock().unwrap().clone();
                edit(&rel, &re.replace_all(&s, |m: &regex::Captures| format!("{}{cl}{}", &m[1], &m[2])));
            }
        };
        let catch_up = || {
            if o.refreshed {
                if !has(&|n| n.contains("mascc merged main")) || *call.lock().unwrap() == call_of(&fs::read_to_string(file(&format!("pkg/{h}.py"))).unwrap(), &h) {
                    return;
                }
                *call.lock().unwrap() = call_of(&read(&format!("pkg/{h}.py")), &h);
                rewrite();
                return;
            }
            if !o.adapt || !*told.lock().unwrap() {
                return;
            }
            if git(c.wt, &["show", &format!("main:pkg/{h}.py")]) == fs::read_to_string(file(&format!("pkg/{h}.py"))).unwrap() {
                return; // not on main yet
            }
            merge_main(c.wt);
            *call.lock().unwrap() = call_of(&read(&format!("pkg/{h}.py")), &h);
            rewrite();
            *told.lock().unwrap() = false;
        };
        if c.kind == RunKind::Repair {
            rewrite();
        } else {
            for a in t.modules.clone().unwrap_or_default() {
                let rel = format!("pkg/m{a}.py");
                let cl = call.lock().unwrap().clone();
                edit(&rel, &format!("{}\n\ndef feat{}_{a}(x):\n    return {cl} * 2 + {}\n", read(&rel), t.id, t.salt % 9 + 1));
                let trel = format!("tests/test_m{a}.py");
                edit(&trel, &format!("{}\n\ndef test_feat{}_{a}():\n    assert isinstance(m{a}.feat{}_{a}(1), int)\n", read(&trel), t.id, t.id));
                sleep(o.step_ms);
                let now = has(&|n| if o.landed_only { n.contains("main now has") } else { n.contains(&format!("pkg/{h}.py")) || n.contains(&h) });
                if now {
                    *told.lock().unwrap() = true;
                }
                catch_up();
            }
        }
        let first = format!("tests/test_m{}.py", t.modules.as_ref().unwrap()[0]);
        if o.refreshed {
            let until = Instant::now() + WAIT;
            while Instant::now() < until {
                if has(&|n| n.contains("mascc merged main")) {
                    break;
                }
                read(&first);
                sleep(100);
            }
            catch_up();
        }
        if o.landed_only {
            let until = Instant::now() + WAIT;
            while Instant::now() < until {
                // (Or no warning is due: the disruptor's change was in this workspace when it started, as in a redo.)
                if has(&|n| n.contains("main now has")) || helper_changed() {
                    break;
                }
                read(&first);
                sleep(100);
            }
            if has(&|n| n.contains("main now has")) {
                *told.lock().unwrap() = true;
            }
            catch_up();
        }
        if !c.cfg.condition.notify && c.kind == RunKind::Initial {
            // Without warnings nothing reaches the feature, and the pair's order is which agent ends first: wait until the
            // disruptor's change is on main, so that it is disruptor-first by construction, not by the race of two
            // agents' sleeps (which a busy machine decides either way).
            let until = Instant::now() + Duration::from_secs(120);
            // (`git` trims its output: compare the file's text trimmed too.)
            while git(c.wt, &["show", &format!("main:pkg/{h}.py")]) == helper_at_start.trim() {
                assert!(Instant::now() < until, "the disruptor did not land within 120 s");
                sleep(50);
            }
        }
        // Told, it waits for the change to be on main as its workspace sees it (a clone's or a sandbox's main follows the
        // shared one by a fetch), then brings it in.
        let until = Instant::now() + WAIT;
        while Instant::now() < until {
            if !(o.adapt && *told.lock().unwrap()) {
                break;
            }
            catch_up();
            if *told.lock().unwrap() {
                sleep(100);
            }
        }
    }
    seen.lock().unwrap().push((t.id, notes.into_inner().unwrap()));
    AgentRun { ms: t0.elapsed().as_millis() as f64, ..run_of(t.id as i64, c.attempt, c.kind) }
}

fn opts(adapt: bool, step_ms: u64) -> LongOpts {
    LongOpts { adapt, step_ms, ..LongOpts::default() }
}

// TS: 'long "none": the feature lands broken (found by the oracle), is reverted and redone; its first attempt is wasted'
#[test]
fn long_none() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let r = live_run(&long_cfg("none"), &|c| long_agent(c, opts(true, 150), &seen)).unwrap();
    assert_eq!(r["workload"], json!("long"));
    let p = &r["pairs"][0];
    assert_eq!([&p["disruptor"], &p["feature"]], [&json!(1), &json!(0)]);
    assert_eq!(n(&r, "broken"), 1.0, "{}", logs(&r));
    assert_eq!(r["notes"], json!([]), "no mascc, no notes");
    assert_eq!(p["order"], json!("disruptor-first"));
    assert_eq!(p["aware"]["kind"], json!("oracle"));
    assert!(n(p, "writeMs") <= n(p, "landMs"));
    assert!(n(p, "fromWriteMs") >= n(p, "fromLandMs") && n(p, "fromLandMs") >= 0.0);
    assert_eq!([&p["adapted"], &p["broughtMainIn"], &p["notedBeforeIntegration"]], [&json!(false), &json!(false), &json!(false)]);
    assert_eq!(p["exposedShareTime"], json!(0), "the landed attempt is the redo, started after the break");
    assert_eq!(p["exposedShareCalls"], Value::Null, "no hooks");
    let w = r["waste"]["perTask"].as_array().unwrap().iter().find(|t| t["task"] == json!(0)).unwrap().clone();
    assert_eq!([n(&w, "runs"), n(&w, "wastedRuns")], [2.0, 1.0]);
    let first = r["agentRuns"].as_array().unwrap().iter().find(|a| a["task"] == json!(0) && a["line"] == json!(0)).unwrap();
    assert!(n(&w, "wastedMs") > 0.0 && n(&w, "wastedMs") == n(first, "ms"));
    assert_eq!(n(&r["metrics"], "wastedRuns"), 1.0);
    assert_eq!(r["goals"], json!({"0": true, "1": true}));
    assert_eq!(r["metrics"]["allCorrect"], json!(true));
    assert_eq!(r["metrics"]["untilAllCorrectMs"], r["metrics"]["makespanMs"]);
    let hd = &headline_summary(std::slice::from_ref(&r))[0];
    assert_eq!(hd.measure("wastedRuns").median, Some(1.0));
    assert_eq!(hd.measure("wastedS").median, Some(n(&w, "wastedMs") / 1000.0));
    assert_eq!(hd.measure("fromWriteS").median, Some(n(p, "fromWriteMs") / 1000.0));
    let md = to_markdown(std::slice::from_ref(&r), &[("model".into(), "fake".into())]);
    assert!(md.contains("### Time to awareness"));
    assert!(Regex::new(r"\| none \| 1 \| — \| t1 \S+ h0 → t0 \| disruptor-first \|").unwrap().is_match(&md), "{md}");
    assert!(md.contains("### Wasted work per task"));
    cleanup(&r);
}

// TS: 'long "gate": the gate rejects the feature; a repair turn fixes it in place; only the repair is wasted'
#[test]
fn long_check() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let r = live_run(&long_cfg("check"), &|c| long_agent(c, opts(true, 150), &seen)).unwrap();
    let p = &r["pairs"][0];
    assert_eq!([n(&r, "broken"), n(&r, "rejections")], [0.0, 1.0], "{}", logs(&r));
    assert_eq!(p["aware"]["kind"], json!("rejection"));
    assert!(n(p, "fromLandMs") >= 0.0);
    assert_eq!(p["adapted"], json!(false), "notes are off under check");
    assert!(n(p, "exposedShareTime") > 0.0 && n(p, "exposedShareCalls") > 0.0);
    let w = r["waste"]["perTask"].as_array().unwrap().iter().find(|t| t["task"] == json!(0)).unwrap().clone();
    assert_eq!([n(&w, "runs"), n(&w, "wastedRuns")], [2.0, 1.0]);
    let repair = r["agentRuns"].as_array().unwrap().iter().find(|a| a["task"] == json!(0) && a["kind"] == json!("repair")).unwrap();
    assert_eq!(n(&w, "wastedMs"), n(repair, "ms"));
    assert_eq!(r["metrics"]["allCorrect"], json!(true));
    cleanup(&r);
}

// TS: 'long "none+ci": the merge queue rejects the feature; awareness by the queue'
#[test]
fn long_none_ci() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let r = live_run(&long_cfg("none+ci"), &|c| long_agent(c, opts(true, 150), &seen)).unwrap();
    assert_eq!(n(&r, "broken"), 0.0);
    assert_eq!(r["pairs"][0]["aware"]["kind"], json!("queue"), "{}", logs(&r));
    assert_eq!(n(&r["metrics"], "wastedRuns"), 1.0);
    assert_eq!(r["metrics"]["allCorrect"], json!(true));
    cleanup(&r);
}

// TS: 'long "warn+check": the return disruptor's landing reaches the feature through the production git hook'
#[test]
fn long_warn_check_reaches_the_feature_through_the_git_hook() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let config = LiveConfig { seed: 3, long: LongParams { feature_modules: 4, ..LONG }, ..long_cfg("warn+check") };
    let r = live_run(&config, &|c| {
        let hooks = c.wt.join(git(c.wt, &["rev-parse", "--git-common-dir"])).join("hooks");
        assert!(fs::read_to_string(hooks.join("post-merge")).unwrap().contains("check --all --warn --quiet"));
        long_agent(c, LongOpts { landed_only: true, ..opts(true, 400) }, &seen)
    })
    .unwrap();
    let p = &r["pairs"][0];
    assert_eq!(p["change"], json!("return"));
    let feature: Vec<&Value> = r["notes"].as_array().unwrap().iter().filter(|x| x["task"] == json!(0)).collect();
    assert!(feature.iter().any(|x| x["message"].as_str().unwrap().contains("uncommitted")), "{}", r["notes"]);
    assert!(feature.iter().any(|x| Regex::new(r"main now has .*change to h0 \(what it returns\)").unwrap().is_match(x["message"].as_str().unwrap())), "{}", r["notes"]);
    // What the hooks printed, as mascc recorded it: more than the sentence; a match reason for the warnings about work.
    for x in r["notes"].as_array().unwrap() {
        let sentence = x["message"].as_str().unwrap().chars().count() as f64;
        assert!(n(x, "deliveredChars") >= sentence && n(x, "deliveredTokens") > 0.0, "{x}");
    }
    assert!(r["notes"].as_array().unwrap().iter().any(|x| n(x, "deliveryChars") > n(x, "deliveredChars")), "{}", r["notes"]);
    assert!(feature.iter().any(|x| x["matched"].is_string()), "{}", r["notes"]);
    assert_eq!(p["aware"]["kind"], json!("note"));
    assert!(n(p, "fromWriteMs") >= 0.0);
    assert_eq!([&p["notedBeforeIntegration"], &p["adapted"], &p["broughtMainIn"]], [&json!(true), &json!(true), &json!(true)], "{}", logs(&r));
    assert_eq!([n(&r, "broken"), n(&r["metrics"], "wastedRuns")], [0.0, 0.0]);
    assert!(n(p, "exposedShareTime") > 0.0 && n(p, "exposedShareTime") < 1.0);
    assert!(n(&r, "noticesDelivered") >= 2.0);
    assert_eq!(r["metrics"]["allCorrect"], json!(true));
    assert!(!Path::new(r["repo"].as_str().unwrap()).join("main/.git/hooks/post-merge").exists());
    assert!(std::env::var("MASCC_HOME").is_err(), "the run restored the environment");
    cleanup(&r);
}

// TS: 'long "warn" with transcripts: each delivered warning has its hook time, and is in context only if the agent's transcript has it'
#[test]
fn long_warn_with_transcripts() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let results = tempfile::Builder::new().prefix("mascc-long-transcripts-").tempdir().unwrap();
    let line = |x: Value| x.to_string() + "\n";
    let config = LiveConfig {
        seed: 3,
        long: LongParams { feature_modules: 4, ..LONG },
        keep_transcripts: true,
        transcripts: Some((results.path().join("transcripts"), None)),
        ..long_cfg("warn")
    };
    let r = live_run(&config, &|c| {
        let mut ar = long_agent(c, LongOpts { landed_only: true, ..opts(true, 400) }, &seen);
        let transcript = c.transcript.expect("the harness passes each run a transcript path");
        let notes: Vec<String> = seen.lock().unwrap().iter().filter(|s| s.0 == c.task.id).flat_map(|s| s.1.clone()).collect();
        let first = notes.iter().find(|x| x.contains("h0"));
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let mut text = line(json!({"type": "session_meta", "payload": {"id": format!("t{}", c.task.id)}}));
        if let Some(first) = first {
            text += &line(json!({"type": "response_item", "payload": {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": first}],
                "internal_chat_message_metadata_passthrough": {"content_item_kinds": ["hooks.additional_context"]}}}));
            text += &line(json!({"type": "response_item", "payload": {"type": "reasoning", "summary": [{"type": "summary_text", "text": "h0 now returns a tuple; I will bring main in once it lands."}]}}));
        }
        fs::write(transcript, text).unwrap();
        ar.agent = Some(Agent::Codex);
        ar
    })
    .unwrap();
    let mut files: Vec<String> = fs::read_dir(results.path().join("transcripts")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    files.sort();
    assert_eq!(files, ["warn-seed3-t0-0.jsonl", "warn-seed3-t1-0.jsonl"]);
    let mut kept: Vec<&str> = r["agentRuns"].as_array().unwrap().iter().map(|a| a["transcript"].as_str().unwrap()).collect();
    kept.sort();
    assert_eq!(kept, ["transcripts/warn-seed3-t0-0.jsonl", "transcripts/warn-seed3-t1-0.jsonl"]);
    let notes = r["notes"].as_array().unwrap();
    let feature: Vec<&Value> = notes.iter().filter(|x| x["task"] == json!(0)).collect();
    assert!(feature.len() >= 2, "{}", r["notes"]);
    for x in notes {
        assert!(n(x, "hookMs") > 0.0 && n(x, "hookMs") < 10_000.0, "mascc recorded the hook's run time: {x}");
        assert_eq!(x["timedOut"], json!(false));
    }
    assert!(feature.iter().any(|x| x["inContext"] == json!(true)), "{feature:?}");
    assert!(feature.iter().any(|x| x["inContext"] == json!(false)));
    let p = &r["pairs"][0];
    assert_eq!(p["warningInContext"], json!(true), "pair {p}\nnotes {}", mascc_stig_core::json::pretty(&r["notes"]));
    assert_eq!(p["afterWarning"], json!("h0 now returns a tuple; I will bring main in once it lands."));
    let md = to_markdown(std::slice::from_ref(&r), &[("model".into(), "fake".into())]);
    assert!(md.contains("| noise/task | in context | hook timeouts |"));
    let in_context = notes.iter().filter(|x| x["inContext"] == json!(true)).count();
    assert!(Regex::new(&format!(r"\| warn \|[^\n]*\| {in_context}/{} \| 0 \|", notes.len())).unwrap().is_match(&md), "{md}");
    assert!(md.contains("### After the warning: what the feature agent said next"));
    assert!(md.contains("t1 return h0 → t0 (disruptor-first, adapted: yes): in context; next: `h0 now returns a tuple; I will bring main in once it lands.`"));
    cleanup(&r);
}

// TS: 'long "warn+sync": mascc brings main into the feature's workspace; the agent rewrites its calls without merging; the report has the refresh columns'
#[test]
fn long_warn_sync_brings_main_in() {
    for claude in [false, true] {
        let _g = serial();
        let seen = Mutex::new(Vec::new());
        let config = LiveConfig { seed: 3, long: LongParams { feature_modules: 4, ..LONG }, ..long_cfg("warn+sync") };
        let r = live_run(&config, &|c| long_agent(c, LongOpts { refreshed: true, claude, ..opts(false, 400) }, &seen)).unwrap();
        let p = &r["pairs"][0];
        assert_eq!(p["change"], json!("return"));
        let feature: Vec<&Value> = r["notes"].as_array().unwrap().iter().filter(|x| x["task"] == json!(0)).collect();
        let refreshed = feature.iter().find(|x| x["kind"] == json!("refresh") && x["message"].as_str().unwrap().contains("mascc merged main into this workspace"));
        assert!(refreshed.is_some(), "{}\n{}", logs(&r), r["notes"]);
        assert!(!refreshed.unwrap()["message"].as_str().unwrap().contains("git merge"));
        assert!(!feature.iter().any(|x| x["message"].as_str().unwrap().contains("git merge --autostash")), "claude={claude}\n{}\n{}", mascc_stig_core::json::pretty(&r["notes"]), logs(&r));
        assert_eq!(r["sync"]["auto"], json!(1), "{}", r["sync"]);
        if claude {
            assert!(!r["sync"]["skipped"].as_object().unwrap().keys().any(|k| k.starts_with("in_progress_op")), "{}", r["sync"]);
        }
        assert_eq!([&p["broughtMainIn"], &p["adapted"]], [&json!(true), &json!(true)], "{}", logs(&r));
        assert!(n(p, "adaptFromLandMs") >= 0.0);
        assert_eq!([n(&r, "broken"), n(&r, "rejections")], [0.0, 0.0], "{}", logs(&r));
        assert_eq!(r["metrics"]["allCorrect"], json!(true));
        let md = to_markdown(std::slice::from_ref(&r), &[("model".into(), "fake".into())]);
        assert!(md.contains("### Syncs by mascc (automation.sync)"));
        assert!(Regex::new(r"\| warn\+sync \| 1 \| 1 \| \d+ \|").unwrap().is_match(&md));
        cleanup(&r);
    }
}

// TS: 'long "warn+check"/"warn+sync", feature-first (the second lander): the disruptor is warned of the feature's new calls, updates them, and lands'
#[test]
fn long_feature_first_the_disruptor_is_warned_of_the_new_calls() {
    for condition in ["warn+check", "warn+sync"] {
        let _g = serial();
        let seen = Mutex::new(Vec::new());
        let config = LiveConfig { seed: 3, long: LongParams { feature_modules: 4, ..LONG }, ..long_cfg(condition) };
        let r = live_run(&config, &|c| long_agent(c, LongOpts { feature_first: true, ..opts(false, 150) }, &seen)).unwrap();
        let p = &r["pairs"][0];
        assert_eq!(p["change"], json!("return"));
        assert_eq!(p["order"], json!("feature-first"), "{}", logs(&r));
        let d = p["disruptor"].clone();
        let disruptor: Vec<&Value> = r["notes"].as_array().unwrap().iter().filter(|x| x["task"] == d).collect();
        assert!(disruptor.iter().any(|x| x["kind"] == json!("write_skew") && x["message"].as_str().unwrap().contains("(not landed yet) the old way")), "{disruptor:?}");
        assert_eq!(p["callersToldBy"], json!("warning"));
        assert!(n(p, "callersFromFeatureLandMs") < 0.0);
        if condition == "warn+sync" {
            assert!(disruptor.iter().any(|x| x["kind"] == json!("refresh") && Regex::new(r"The calls to update: pkg/m\d+\.py:\d+").unwrap().is_match(x["message"].as_str().unwrap())), "{disruptor:?}");
        } else {
            assert!(disruptor.iter().any(|x| x["kind"] == json!("write_skew") && Regex::new(r"main has (a call|\d+ calls) of h\d+ that your change breaks").unwrap().is_match(x["message"].as_str().unwrap())), "{disruptor:?}");
        }
        assert_eq!(p["disruptorAdapted"], json!(true), "{}", logs(&r));
        assert_eq!([n(&r, "broken"), n(&r, "rejections")], [0.0, 0.0], "{}", logs(&r));
        assert_eq!(r["brokenByOrder"], json!({"featureFirst": 0, "disruptorFirst": 0, "other": 0}));
        assert_eq!(r["agentRuns"].as_array().unwrap().iter().filter(|a| a["task"] == d).count(), 1, "no redo");
        assert_eq!(n(&r["metrics"], "wastedRuns"), 0.0);
        assert_eq!(r["metrics"]["allCorrect"], json!(true));
        let md = to_markdown(std::slice::from_ref(&r), &[("model".into(), "fake".into())]);
        assert!(md.contains("### Feature-first pairs: the disruptor and the feature's new calls (the second lander)"));
        assert!(Regex::new(&format!(r"\| {} \| 1 \| warning 1 \| -[\d.]+ \| 1/1 \| 0 \| 0 \| 0 \|", regex::escape(condition))).unwrap().is_match(&md), "{md}");
        cleanup(&r);
    }
}

// ---------------------------------------------------------------- the command line, with a fake `claude`

fn fake_claude(dir: &Path) -> PathBuf {
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap()).map(|d| d.join("python3")).find(|f| f.is_file()).unwrap();
    fs::write(
        bin.join("claude"),
        format!(
            r#"#!{}
import json, re, sys
args = sys.argv[1:]
if '--version' in args:
    print('9.9.9 (fake Claude Code)'); sys.exit(0)
text = args[args.index('-p') + 1]
m = re.search(r'In (pkg/m\d+\.py), the function (\w+) returns .* Change that number to (\d)\.', text)
if m:
    lines = open(m.group(1)).read().split('\n')
    i = next(k for k, l in enumerate(lines) if l.startswith('def ' + m.group(2) + '('))
    lines[i + 1] = re.sub(r'\+ \d+$', '+ ' + m.group(3), lines[i + 1])
    open(m.group(1), 'w').write('\n'.join(lines))
print(json.dumps({{'total_cost_usd': 0.01, 'num_turns': 2, 'result': 'done', 'usage': {{'input_tokens': 5, 'output_tokens': 7}}}}))
"#,
            python.display()
        ),
    )
    .unwrap();
    fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn bench_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mascc-bench"))
}

// TS: 'the live CLI … runs paired seeds in counterbalanced order' and 'sweeps the workload settings' (with --allow-busy:
// the machine running the tests is rarely quiet)
#[test]
fn the_live_cli_runs_paired_seeds_and_sweeps_settings() {
    let _g = serial();
    let dir = tempfile::Builder::new().prefix("mascc-live-cli-").tempdir().unwrap();
    let bin = fake_claude(dir.path());
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = dir.path().join("results");
    let r = Command::new(bench_bin())
        .args(["live", "--conditions", "none,baseline", "--seeds", "1,2", "--only", "1", "--agents", "1", "--max-recoveries", "0", "--allow-busy", "--out"])
        .arg(&out)
        .env("PATH", &path)
        .output()
        .unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let runs: Vec<Value> = serde_json::from_str(&fs::read_to_string(out.join("runs.json")).unwrap()).unwrap();
    let order: Vec<(i64, i64, i64, String)> =
        runs.iter().map(|r| (r["block"].as_i64().unwrap(), r["position"].as_i64().unwrap(), r["seed"].as_i64().unwrap(), r["condition"].as_str().unwrap().to_string())).collect();
    assert_eq!(order, [(1, 1, 1, "none".into()), (1, 2, 1, "baseline".into()), (2, 1, 2, "baseline".into()), (2, 2, 2, "none".into())]);
    for r in &runs {
        assert_eq!(r["agent"], json!("claude"));
        assert_eq!(r["versions"]["agentCli"], json!("9.9.9 (fake Claude Code)"));
        assert!(Regex::new(r"^[0-9a-f]{40}(-dirty)?$").unwrap().is_match(r["versions"]["mascc"].as_str().unwrap()));
        assert_eq!(r["versions"]["model"], json!("haiku"));
        assert_eq!(r["loadStart"].as_array().unwrap().len(), 3);
    }
    assert!(runs.iter().filter(|r| r["seed"] == json!(1)).all(|r| r["correct"] == json!(1)), "seed 1, t1 is a body change the fake does");
    let report = fs::read_to_string(out.join("report.md")).unwrap();
    assert!(report.contains("## Agent claude, model haiku"));
    assert!(report.contains("### Paired differences against none"));
    assert!(report.contains("| baseline | 2 | 0 (0–0) |"), "{report}");
    assert!(report.contains("order**: latin square"));
    assert!(fs::read_to_string(out.join("results.csv")).unwrap().contains(",claude,2,2,2,\n"));
    // --report rebuilds report.md from the runs, alone.
    let again = dir.path().join("again");
    let rep = Command::new(bench_bin()).args(["report"]).arg(&out).arg("--out").arg(&again).output().unwrap();
    assert!(String::from_utf8_lossy(&rep.stdout).contains("saved runs only; no agents"));
    let names: Vec<String> = fs::read_dir(&again).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["report.md"]);
}

// TS: 'the live CLI: no-mascc controls need --workspaces git for every condition; --seed and --seeds are exclusive'
#[test]
fn the_live_cli_rejects_bad_arguments() {
    let run = |args: &[&str]| Command::new(bench_bin()).arg("live").args(args).output().unwrap();
    let bad = run(&["--dry-run", "--conditions", "none+ci,check", "--workspaces", "mascc"]);
    assert!(!bad.status.success());
    assert!(Regex::new(r"no-mascc control \(none\+ci\).*use --workspaces git").unwrap().is_match(&String::from_utf8_lossy(&bad.stderr)));
    let r = run(&["--dry-run", "--conditions", "nope"]);
    assert!(!r.status.success() && String::from_utf8_lossy(&r.stderr).contains("unknown condition 'nope'"));
    let both = run(&["--dry-run", "--seed", "1", "--seeds", "1,2"]);
    assert!(String::from_utf8_lossy(&both.stderr).contains("--seed or --seeds"));
    let agent = run(&["--dry-run", "--agent", "other"]);
    assert!(!agent.status.success() && String::from_utf8_lossy(&agent.stderr).contains("unknown agent"));
    let dry = run(&["--dry-run", "--only", "0", "--conditions", "none,check", "--seeds", "1,2,3"]);
    let out = String::from_utf8_lossy(&dry.stdout);
    assert!(out.contains("seeds 1, 2, 3") && out.contains("order (seeded shuffle") && out.contains("machine check:"), "{out}");
    let codex = String::from_utf8_lossy(&run(&["--dry-run", "--agent", "codex", "--conditions", "none,check"]).stdout).into_owned();
    assert!(Regex::new(r"none\s+no mascc").unwrap().is_match(&codex) && codex.contains("--disable hooks") && codex.contains("--enable hooks --dangerously-bypass-hook-trust"));
    assert!(codex.contains("transcripts: kept") && !codex.contains("--ephemeral"));
    // A bad --reads value stops the entry point before it does anything.
    let reads = run(&["--dry-run", "--reads", "all"]);
    assert!(!reads.status.success() && String::from_utf8_lossy(&reads.stderr).contains("--reads must be snapshot, read-committed, read-set, got 'all'"));
    let claude = String::from_utf8_lossy(&run(&["--dry-run", "--only", "0"]).stdout).into_owned();
    assert!(Regex::new(r"claude -p <prompt> --output-format json .*--model haiku").unwrap().is_match(&claude) && claude.contains("transcripts: not kept"));
}

/// Opt-in (MASCC_REAL_CODEX=1; costs two short Codex runs, so it is skipped otherwise): the real sandbox lets git
/// commit in a linked workspace, with the bench's arguments, and with the block `mascc setup` writes into
/// .codex/config.toml in a trusted project (TS live-agent.test.ts 'real Codex: git commit succeeds in a linked workspace
/// under workspace-write'; installCodexSandbox is mascc-stig-hooks's).
#[test]
fn real_codex_git_commit_succeeds_in_a_linked_workspace() {
    use mascc_bench::live_agent::{agent_command, git_writable_dirs, AgentConfig};
    if std::env::var("MASCC_REAL_CODEX").as_deref() != Ok("1") {
        eprintln!("skipped: set MASCC_REAL_CODEX=1 (two short Codex runs)");
        return;
    }
    let user_home = std::env::var("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap()).join(".codex"));
    // The repository is outside the temporary directories, which Codex's sandbox makes writable anyway.
    let base = tempfile::Builder::new().prefix(".mascc-codex-check-").tempdir_in(std::env::var("HOME").unwrap()).unwrap();
    let home = tempfile::Builder::new().prefix("mascc-codex-check-home-").tempdir().unwrap();
    if user_home.join("auth.json").exists() {
        fs::copy(user_home.join("auth.json"), home.path().join("auth.json")).unwrap();
    }
    let b = base.path().canonicalize().unwrap();
    let main = b.join("main");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    git(&main, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]);
    let wt = b.join("wt");
    git(&main, &["worktree", "add", "-q", "-b", "wt", &wt.to_string_lossy()]);
    let prompt = |msg: &str| format!("Run exactly this one shell command, once, and then stop: git -c user.name=t -c user.email=t@t commit -q --allow-empty -m {msg}");
    let model = std::env::var("MASCC_REAL_CODEX_MODEL").unwrap_or_else(|_| "gpt-6-luna".into());
    let cfg = AgentConfig { agent: Agent::Codex, model, budget_usd: 0.5, timeout_ms: 280_000, ..AgentConfig::default() };
    let codex = |args: Vec<String>| Command::new("codex").args(args).current_dir(&wt).env("CODEX_HOME", home.path()).output().unwrap();
    let last = || git(&wt, &["log", "-1", "--format=%s"]);
    let o = codex(agent_command(&cfg, None, &prompt("bench-args"), &git_writable_dirs(&wt)).1);
    assert_eq!(last(), "bench-args", "the bench's --add-dir lets git commit\n{}", String::from_utf8_lossy(&o.stdout));
    let r = mascc_stig_hooks::codex_sandbox::install_codex_sandbox(&wt, false).unwrap();
    assert_eq!(r.change, mascc_stig_hooks::codex_sandbox::SandboxChange::Written);
    fs::write(home.path().join("config.toml"), format!("[projects.{}]\ntrust_level = \"trusted\"\n", json!(main.canonicalize().unwrap().to_string_lossy()))).unwrap();
    let o = codex(agent_command(&cfg, None, &prompt("setup-config"), &[]).1);
    assert_eq!(last(), "setup-config", "setup's .codex/config.toml lets git commit (trusted project)\n{}", String::from_utf8_lossy(&o.stdout));
}

// ---------------------------------------------------------------- workspace kinds

/// What a run's outcome is, independent of timing: what a run in clones must match in worktrees.
fn outcome_of(r: &Value) -> Value {
    let probes: Vec<Value> = r["probes"].as_array().map(|ps| ps.iter().map(|p| json!({"task": p["task"], "attempt": p["attempt"], "wouldPass": p["wouldPass"], "unknown": p["unknown"]})).collect()).unwrap_or_default();
    let pairs: Vec<Value> =
        r["pairs"].as_array().map(|ps| ps.iter().map(|p| json!({"order": p["order"], "aware": p["aware"]["kind"], "adapted": p["adapted"], "broughtMainIn": p["broughtMainIn"]})).collect()).unwrap_or_default();
    json!({"broken": r["broken"], "rejections": r["rejections"], "conflicts": r["conflicts"], "correct": r["correct"], "probes": probes, "pairs": pairs,
           "goals": r["goals"], "allCorrect": r["metrics"]["allCorrect"], "wastedRuns": r["metrics"]["wastedRuns"]})
}

// A rejection probe (check: the gate rejects the feature) and an adaptation probe (warn+check: the feature brings the
// disruptor's landing in): the probes read each ref where it was written, so clones (and clones mixed with worktrees)
// give the same outcomes as worktrees.
#[test]
fn long_probes_in_clones_match_worktrees() {
    let landed = LongOpts { landed_only: true, ..opts(true, 400) };
    // warn: no gate, so a clone's branch is merged with plain git in the main checkout (taken in from the clone first).
    for (condition, o) in [("check", opts(true, 150)), ("warn+check", landed), ("warn", landed)] {
        let mut outcomes = Vec::new();
        for workspaces in ["mascc", "clone", "mixed", "sandbox"] {
            let _g = serial();
            let seen = Mutex::new(Vec::new());
            let mut config = LiveConfig { workspaces: workspaces.into(), ..long_cfg(condition) };
            if condition != "check" {
                config = LiveConfig { seed: 3, long: LongParams { feature_modules: 4, ..LONG }, ..config };
            }
            let r = live_run(&config, &|c| long_agent(c, o, &seen)).unwrap();
            assert_eq!(r["workspaces"], json!(workspaces));
            if condition == "check" {
                assert_eq!(r["probes"].as_array().map(Vec::len), Some(1), "{workspaces}: one rejection probe: {}", logs(&r));
            } else {
                assert_eq!(r["pairs"][0]["adapted"], json!(true), "{workspaces} {condition}: the adaptation probe ran: {}", logs(&r));
            }
            outcomes.push((workspaces, outcome_of(&r), logs(&r)));
            cleanup(&r);
        }
        for (w, o, log) in &outcomes[1..] {
            assert_eq!(o, &outcomes[0].1, "{condition}: {w} differs from worktrees\n{log}\n--- worktrees:\n{}", outcomes[0].2);
        }
    }
}

// A probe whose ref is missing (here: deleted while the repair turn runs) is recorded as unknown; the run goes on.
#[test]
fn a_missing_probe_ref_is_unknown_not_a_panic() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let r = live_run(&LiveConfig { workspaces: "clone".into(), ..long_cfg("check") }, &|c| {
        if c.kind == RunKind::Repair {
            let main = c.wt.parent().unwrap().join("main");
            assert!(git_ok(&main, &["update-ref", "-d", "refs/probes/0/tip"]), "the probe was pinned in the main checkout");
        }
        long_agent(c, opts(true, 150), &seen)
    })
    .unwrap();
    assert_eq!(n(&r, "rejections"), 1.0, "{}", logs(&r));
    assert_eq!(r["probes"][0]["unknown"], json!(true), "{}", r["probes"]);
    assert_eq!(r["probes"][0]["wouldPass"], Value::Null);
    assert!(Regex::new(r"probe t\d+ attempt 0: unknown").unwrap().is_match(&logs(&r)), "{}", logs(&r));
    assert_eq!(r["metrics"]["allCorrect"], json!(true));
    cleanup(&r);
}

// ---------------------------------------------------------------- the text workloads (text.rs)

use mascc_bench::text::{self as text_wl, script};
use mascc_bench::workload::{Uses, Variant};

fn text_cfg(name: &str, variant: Variant, long: LongParams) -> LiveConfig {
    LiveConfig { variant, ..LiveConfig { long, ..long_cfg(name) } }
}

/// Every file of a workspace, without git's.
fn workspace_files(wt: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == "__pycache__" {
                continue;
            }
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    walk(wt, wt, &mut out);
    out.sort();
    out
}

/// A scripted agent for the text workloads, through mascc's hooks when the condition has them: a disruptor changes its
/// target and updates the references in its snapshot; a feature adds its sections (or functions) with the target as it
/// read it, and after a warning that names its target (`adapt`), brings main in once the change has landed and
/// rewrites its references. Nothing more.
fn text_agent(c: &AgentCall, adapt: bool, step_ms: u64, seen: &Mutex<Vec<(usize, Vec<String>)>>) -> AgentRun {
    let t0 = Instant::now();
    let t = c.task;
    let session = format!("fake-t{}-{}", t.id, c.attempt);
    let notes: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let file = |rel: &str| c.wt.join(rel);
    let tool = |name: &str, input: Value, mutate: &dyn Fn(), response: &dyn Fn() -> Value| {
        if c.settings.is_none() {
            mutate();
            return;
        }
        let id = format!("toolu_fake_{}", SEQ.fetch_add(1, Ordering::Relaxed) + 1);
        let base = json!({"session_id": session, "cwd": c.wt, "tool_name": name, "tool_input": input, "tool_use_id": id, "prompt_id": format!("p_{session}")});
        let with = |extra: Value| {
            let mut b = base.clone();
            for (k, v) in extra.as_object().unwrap() {
                b[k] = v.clone();
            }
            b
        };
        let pre = hook(c, &with(json!({"hook_event_name": "PreToolUse"})));
        mutate();
        let post = hook(c, &with(json!({"hook_event_name": "PostToolUse", "tool_response": response(), "duration_ms": 1})));
        notes.lock().unwrap().extend([pre, post].into_iter().flatten());
    };
    let read = |rel: &str| -> String {
        let abs = file(rel);
        let content = fs::read_to_string(&abs).unwrap();
        let lines = content.split('\n').count() - 1;
        tool("Read", json!({"file_path": abs}), &|| {}, &|| json!({"type": "text", "file": {"filePath": abs, "content": content, "startLine": 1, "numLines": lines, "totalLines": lines}}));
        fs::read_to_string(&abs).unwrap()
    };
    let edit = |rel: &str, to: &str| {
        let abs = file(rel);
        let from = fs::read_to_string(&abs).unwrap();
        if from != to {
            tool("Edit", json!({"file_path": abs, "old_string": from, "new_string": to}), &|| fs::write(&abs, to).unwrap(), &|| json!({"filePath": abs, "oldString": from, "newString": to, "originalFile": from, "replaceAll": false, "userModified": false}));
        }
    };
    let sleep = |ms: u64| std::thread::sleep(Duration::from_millis(ms));
    if c.settings.is_some() {
        hook(c, &json!({"hook_event_name": "SessionStart", "session_id": session, "cwd": c.wt, "source": "startup"}));
    }
    let area = text_wl::area(&t.target);
    if t.kind == TaskKind::Disruptor {
        let change = t.change.unwrap();
        let target = text_wl::watched_file(t);
        read(&target);
        sleep(step_ms);
        for from in 0..text_wl::final_version(t.revise) {
            let next = match area {
                Some(a) => script::change_target(a, change, from, &fs::read_to_string(file(&target)).unwrap()),
                None => script::change_helper(&t.target, change, from, &fs::read_to_string(file(&target)).unwrap()),
            };
            edit(&target, &next);
            for rel in workspace_files(c.wt).into_iter().filter(|r| *r != target || matches!(change, Change::RenameKey | Change::NestKey)) {
                let s = fs::read_to_string(file(&rel)).unwrap();
                let u = match area {
                    Some(a) => script::update_refs(a, change, from, &s),
                    None if rel.ends_with(".py") => script::update_calls(&t.target, change, from, &s),
                    None => s.clone(),
                };
                if u != s {
                    read(&rel);
                    edit(&rel, &u);
                }
            }
            sleep(step_ms * 2);
        }
    } else {
        let targets: Vec<String> = match (t.uses, area) {
            (Some(Uses::Docs), Some(a)) => vec![format!("docs/{}.md", a.name), format!("config/{}.json", a.name)],
            (_, Some(a)) => vec![format!("config/{}.json", a.name)],
            _ => vec![format!("pkg/{}.py", t.target)],
        };
        let form = || -> Vec<String> {
            let r = |rel: &String| fs::read_to_string(file(rel)).unwrap();
            match (t.uses, area) {
                (Some(Uses::Docs), Some(a)) => vec![text_wl::current_anchor(a, &r(&targets[0])).unwrap(), text_wl::current_key(a, &r(&targets[1])).unwrap()],
                (_, Some(a)) => vec![text_wl::config_get(a, &text_wl::current_key(a, &r(&targets[0])).unwrap())],
                _ => vec![text_wl::helper_call(&r(&targets[0]), &t.target).unwrap()],
            }
        };
        // What the feature adds to a unit with the form it knows: (file, text).
        let addition = |m: usize, f: &[String]| -> Vec<(String, String)> {
            match (t.uses, area) {
                (Some(Uses::Docs), Some(a)) => vec![(text_wl::page(a, m), text_wl::feature_section(a, t.id, &f[0], &f[1]))],
                (_, a) => vec![
                    (format!("pkg/m{m}.py"), script::feature_function(t.id, m, a.is_some(), &f[0], t.salt % 9 + 1)),
                    (format!("tests/test_m{m}.py"), script::feature_test(t.id, m)),
                ],
            }
        };
        let snapshot = Mutex::new(targets.iter().map(|rel| read(rel)).collect::<Vec<_>>());
        let known = Mutex::new(form());
        let done: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let told = || notes.lock().unwrap().iter().any(|n| Regex::new(&format!(r"\b{}\b", regex::escape(&t.target))).unwrap().is_match(n));
        // After a warning: once the change is on main, bring main in, read the target again and rewrite.
        let catch_up = || -> bool {
            if !adapt || !told() {
                return false;
            }
            let on_main = targets.iter().zip(snapshot.lock().unwrap().iter()).any(|(rel, s)| git(c.wt, &["show", &format!("main:{rel}")]) != s.trim_end());
            if !on_main {
                return false;
            }
            merge_main(c.wt);
            *snapshot.lock().unwrap() = targets.iter().map(|rel| read(rel)).collect();
            let now = form();
            if now != *known.lock().unwrap() {
                let old = known.lock().unwrap().clone();
                for &m in done.lock().unwrap().iter() {
                    for ((rel, before), (_, after)) in addition(m, &old).into_iter().zip(addition(m, &now)) {
                        let s = read(&rel);
                        edit(&rel, &s.replace(&before, &after));
                    }
                }
                *known.lock().unwrap() = now;
            }
            true
        };
        if c.kind == RunKind::Repair {
            // Rebased onto main by the harness: read the target again and rewrite what is there.
            let old = known.lock().unwrap().clone();
            let now = form();
            for &m in t.modules.as_ref().unwrap() {
                for ((rel, before), (_, after)) in addition(m, &old).into_iter().zip(addition(m, &now)) {
                    let s = read(&rel);
                    if !s.contains(&after) {
                        edit(&rel, &s.replace(&before, &after));
                    }
                }
            }
        }
        for &m in t.modules.as_ref().unwrap().iter().filter(|_| c.kind != RunKind::Repair) {
            let f = known.lock().unwrap().clone();
            for (rel, add) in addition(m, &f) {
                let s = read(&rel);
                edit(&rel, &format!("{s}{add}"));
            }
            done.lock().unwrap().push(m);
            sleep(step_ms);
            catch_up();
        }
        if !c.cfg.condition.notify && c.kind == RunKind::Initial {
            // Without warnings: disruptor-first by construction (as long_agent does).
            let until = Instant::now() + Duration::from_secs(120);
            while targets.iter().zip(snapshot.lock().unwrap().iter()).all(|(rel, s)| git(c.wt, &["show", &format!("main:{rel}")]) == s.trim_end()) {
                assert!(Instant::now() < until, "the disruptor did not land within 120 s");
                sleep(50);
            }
        }
        // Under warnings, it goes on working (reading its target) until it is told of the disruptor's change, as an
        // agent whose work outlasts the disruptor's first write would: here it doesn't by construction. Its own steps
        // take about as long as the disruptor's start, and its last read was told with tens of ms to spare at load
        // 200; a slower start of the disruptor (its workspace is made after the feature starts) left the feature told
        // nothing, so it landed stale. No warning is due when the change is already in this workspace's history (a
        // redo, a repair): then it stops at once.
        if adapt && c.settings.is_some() && c.cfg.condition.notify {
            let in_history = || targets.iter().any(|rel| git(c.wt, &["rev-list", "--count", "HEAD", "--", rel]).parse::<u32>().unwrap_or(0) > 1);
            let until = Instant::now() + WAIT;
            while !told() && !in_history() && Instant::now() < until {
                read(&targets[0]);
                sleep(100);
            }
        }
        // Told, it waits for the change to be on main, then brings it in.
        let until = Instant::now() + WAIT;
        while Instant::now() < until {
            if !(adapt && told()) || catch_up() {
                break;
            }
            read(&targets[0]);
            sleep(100);
        }
    }
    seen.lock().unwrap().push((t.id, notes.into_inner().unwrap()));
    AgentRun { ms: t0.elapsed().as_millis() as f64, ..run_of(t.id as i64, c.attempt, c.kind) }
}

const TEXT_SMALL: LongParams = LongParams { features: 1, feature_modules: 2, disruptors: 1, revise: None };

// The text workload without mascc: the feature's links or setting are stale after the disruptor lands; the oracle (the
// checker) finds it, the landing is reverted and redone.
#[test]
fn text_none_the_stale_page_breaks_main_and_is_redone() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let r = live_run(&text_cfg("none", Variant::Text, TEXT_SMALL), &|c| text_agent(c, true, 150, &seen)).unwrap();
    assert_eq!(r["workload"], json!("text"));
    let p = &r["pairs"][0];
    assert_eq!([n(&r, "broken"), n(&r["metrics"], "wastedRuns")], [1.0, 1.0], "{}", logs(&r));
    assert_eq!([&p["order"], &p["aware"]["kind"], &p["adapted"]], [&json!("disruptor-first"), &json!("oracle"), &json!(false)]);
    assert_eq!(r["metrics"]["allCorrect"], json!(true), "{}", logs(&r));
    assert_eq!(r["goals"], json!({"0": true, "1": true}));
    cleanup(&r);
}

// The text workload with warnings, relevance `lines`: the feature's agent is warned about the disruptor's change,
// brings main in, rewrites its link or setting, and its first integration lands; the run records the mode, and the
// report has the relevance table. A mode the mascc under test does not know fails the run before any agent starts.
#[test]
fn text_warn_the_feature_adapts_and_the_relevance_is_recorded() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let config = LiveConfig { relevance: Some("lines".into()), ..text_cfg("warn", Variant::Text, TEXT_SMALL) };
    let r = live_run(&config, &|c| text_agent(c, true, 400, &seen)).unwrap();
    let p = &r["pairs"][0];
    assert_eq!([n(&r, "broken"), n(&r["metrics"], "wastedRuns")], [0.0, 0.0], "{}", logs(&r));
    assert_eq!([&p["aware"]["kind"], &p["adapted"], &p["broughtMainIn"]], [&json!("note"), &json!(true), &json!(true)], "{}", logs(&r));
    assert!(n(p, "adaptFromLandMs") >= 0.0, "the feature's edit uses the new form: {p}");
    assert_eq!(r["relevance"], json!("lines"));
    assert_eq!(r["metrics"]["allCorrect"], json!(true));
    let policy: Value = serde_json::from_str(&fs::read_to_string(fs::read_dir(Path::new(r["repo"].as_str().unwrap()).join("mascc-home/repos")).unwrap().flatten().next().unwrap().path().join("policy.json")).unwrap()).unwrap();
    assert_eq!(policy["warn"]["relevance"], json!("lines"));
    let md = to_markdown(std::slice::from_ref(&r), &[("model".into(), "fake".into())]);
    assert!(md.contains(": relevance\n") && md.contains("| warn (primary) | lines | 1 |"), "{md}");
    assert!(md.contains("Text workload (pages and settings)"));
    assert!(to_csv(std::slice::from_ref(&r)).lines().next().unwrap().ends_with(",relevance"));
    cleanup(&r);
    let err = live_run(&LiveConfig { relevance: Some("no-such-mode".into()), ..text_cfg("warn", Variant::Text, TEXT_SMALL) }, &|_| unreachable!()).unwrap_err();
    assert!(err.contains("--relevance no-such-mode: the mascc under test") && err.contains("got \"no-such-mode\""), "{err}");
}

// The same under warn+check (landing.reads read-committed, as every live run): nothing breaks main and the feature
// had adapted before integrating, but (2026-11-25) the landing check rejects it for the page lines it read before it
// brought main in ("you read L1-8 at … (before a sync)"), although it read them again after. Each such rejection
// would have passed: the bench counts them (wouldPass), and this test checks that it does, not how many there are.
#[test]
fn text_warn_check_nothing_breaks_and_every_rejection_is_probed() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let r = live_run(&text_cfg("warn+check", Variant::Text, TEXT_SMALL), &|c| text_agent(c, true, 400, &seen)).unwrap();
    let p = &r["pairs"][0];
    assert_eq!(n(&r, "broken"), 0.0, "{}", logs(&r));
    assert_eq!([&p["aware"]["kind"], &p["adapted"]], [&json!("note"), &json!(true)], "{}", logs(&r));
    assert_eq!(n(&r, "rejections"), n(&r, "rejectionsThatWouldHavePassed"), "{}\n{}", logs(&r), r["rejectionDetails"]);
    assert_eq!(n(&r, "rejections"), n(&r, "rejectionsProbed"));
    cleanup(&r);
}

// The mixed workload's crossing pair under warn: a disruptor changes a setting (docs, tools and Python read it) while
// a Python feature adds functions that read it; the feature is warned, brings main in, reads the setting by its new
// key, and lands correctly.
#[test]
fn mixed_warn_the_python_reader_of_a_changed_setting_adapts() {
    let _g = serial();
    let seen = Mutex::new(Vec::new());
    let long = LongParams { features: 3, feature_modules: 2, disruptors: 1, revise: None };
    let mut p = mascc_bench::workload::WorkloadParams::new(1.0, 0.0);
    p.tasks = 0;
    let wl = Variant::Mixed.generate(&p, &long).unwrap();
    let pair = wl.pairs[0].clone();
    assert_eq!(wl.workload.tasks[pair.feature].uses, Some(Uses::Config), "the first disruptor is the crossing one");
    let config = LiveConfig { only: Some(vec![pair.feature, pair.disruptor]), ..text_cfg("warn", Variant::Mixed, long) };
    let r = live_run(&config, &|c| text_agent(c, true, 400, &seen)).unwrap();
    assert_eq!(r["workload"], json!("mixed"));
    let rp = &r["pairs"][0];
    assert_eq!([n(&r, "broken"), n(&r["metrics"], "wastedRuns")], [0.0, 0.0], "{}", logs(&r));
    assert_eq!([&rp["change"], &rp["adapted"]], [&json!(pair.change.as_str()), &json!(true)], "{}", logs(&r));
    let feature_notes: Vec<&Value> = r["notes"].as_array().unwrap().iter().filter(|x| x["task"] == json!(pair.feature)).collect();
    assert!(!feature_notes.is_empty(), "the Python feature was warned: {}", r["notes"]);
    cleanup(&r);
}
