//! `--workload branches` in the sim, end to end: two people, each a clone of one bare remote with its own state
//! directory and feature branch, scripted agents through this checkout's target/release/mascc (build it first), every
//! repository in a temporary directory.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use mascc_bench::branches::{inner_condition, simulate_branches, BranchesConfig, DEFAULT_BRANCHES};
use mascc_bench::sim::default_bin;
use serde_json::Value;

fn cfg(outer: &str, seed: f64) -> BranchesConfig {
    assert!(default_bin().exists(), "build the release binary first: cargo build --release ({})", default_bin().display());
    BranchesConfig {
        seed,
        people: 2,
        outer: outer.into(),
        inner: inner_condition("warn+check").unwrap(),
        long: DEFAULT_BRANCHES,
        fetch_every: 10.0,
        push_every: 0.0,
        max_outer: 3,
        bin: None,
        keep: false,
    }
}

fn log(r: &Value) -> String {
    r["log"].as_array().unwrap().iter().map(|l| l.as_str().unwrap().to_string()).collect::<Vec<_>>().join("\n")
}

#[test]
fn git_only_the_second_branch_breaks_main_and_is_repaired() {
    let r = simulate_branches(&cfg("git", 1.0)).unwrap();
    let l = log(&r);
    // Each person's branch has a disruptor of the other's feature: whichever lands second breaks main.
    assert!(r["brokenMain"].as_u64().unwrap() >= 1, "{l}");
    assert_eq!(r["outerRejections"], 0, "{l}");
    assert_eq!(r["allCorrect"], true, "{l}");
    assert!(r["fixAgents"].as_u64().unwrap() >= 1 && r["fixSteps"].as_u64().unwrap() > 0, "{l}");
    let pairs = r["pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 2);
    for p in pairs {
        assert_ne!(p["disruptorBranch"], p["featureBranch"]);
        // git only: nobody is told about another branch's change.
        assert_eq!(p["told"], false, "{l}");
        assert!(p["order"].is_string(), "{p}");
    }
    assert!(pairs.iter().any(|p| p["adapted"] == false), "{l}");
    assert!(l.contains("merged into main BROKEN (post-merge CI), reverted") && l.contains("a repair agent fixes"), "{l}");
}

/// A stand-in for `mascc branch` (the real one is worker branch-coord's): publish and fetch do nothing, and the outer
/// check rejects each branch's first attempt; everything else is the real mascc.
fn stub_mascc(dir: &std::path::Path) -> std::path::PathBuf {
    let stub = dir.join("mascc");
    let real = default_bin();
    fs::write(
        &stub,
        format!(
            r#"#!/bin/sh
if [ "$1" = branch ]; then
  case "$2" in
    --help) echo "usage: mascc branch publish|fetch|check"; exit 0 ;;
    publish) echo '{{"published":true}}'; exit 0 ;;
    fetch) echo '{{"branches":[],"news":[],"queued":0}}'; exit 0 ;;
    check)
      b=$(git rev-parse --abbrev-ref HEAD | tr / -)
      f="{dir}/checked-$b"
      if [ -e "$f" ]; then echo '{{"result":"pass","findings":[]}}'; exit 0; fi
      touch "$f"
      echo '{{"result":"fail","findings":[{{"level":"error","message":"stub: main changed what this branch uses"}}]}}'
      exit 1 ;;
  esac
fi
exec "{real}" "$@"
"#,
            dir = dir.display(),
            real = real.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    stub
}

#[test]
fn mascc_between_branches_a_rejection_is_probed_and_repaired_before_main_breaks() {
    let dir = tempfile::Builder::new().prefix("mascc-bench-branch-stub-").tempdir().unwrap();
    let mut c = cfg("mascc", 1.0);
    c.bin = Some(stub_mascc(dir.path()));
    let r = simulate_branches(&c).unwrap();
    let l = log(&r);
    assert_eq!(r["outerRejections"], 2, "{l}");
    assert_eq!(r["rejectionsProbed"], 2, "{l}");
    // The first branch's rejection was needless (its merge would have passed); the probe says so.
    assert!(r["rejectionsWouldPass"].as_u64().unwrap() >= 1, "{l}");
    assert!(l.contains("rejected by the outer check (exit 1): stub: main changed what this branch uses"), "{l}");
    assert_eq!(r["allCorrect"], true, "{l}");
    assert!(r["pushes"].as_u64().unwrap() >= 2 && r["fetches"].as_u64().unwrap() >= 1, "{r}");
}

#[test]
fn mascc_without_branch_commands_fails_before_any_run() {
    let dir = tempfile::Builder::new().prefix("mascc-bench-branch-old-").tempdir().unwrap();
    let mut c = cfg("mascc", 1.0);
    let old = dir.path().join("mascc");
    fs::write(&old, format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", default_bin().display())).unwrap();
    fs::set_permissions(&old, fs::Permissions::from_mode(0o755)).unwrap();
    c.bin = Some(old);
    // This checkout's mascc may have `mascc branch` by now: then there is nothing to check here.
    if let Err(e) = simulate_branches(&c) {
        assert!(e.contains("needs `mascc branch publish|fetch|check`"), "{e}");
    }
}

// ---- Live, with a scripted agent (no model): the same orchestration on the wall clock ----

use mascc_bench::branches::live_branches;
use mascc_bench::live::{live_condition, AgentCall, LiveConfig};
use mascc_bench::live_agent::{AgentRun, RunKind};
use mascc_bench::workload::{Change, TaskKind};
use regex::Regex;

/// How helper `h` is called now, from its module's text.
fn call_of(src: &str, h: &str) -> String {
    let def = Regex::new(&format!(r"def ({h}(?:_v2)?)\(([^)]*)\)")).unwrap().captures(src).unwrap();
    let arity = def[2].split(',').filter(|x| !x.trim().is_empty()).count();
    let mut args = vec!["x".to_string()];
    args.extend((1..arity).map(|_| "1".to_string()));
    let tuple = Regex::new(r"return \(.*, x\)").unwrap().is_match(src);
    format!("{h}.{}({}){}", &def[1], args.join(", "), if tuple { "[0]" } else { "" })
}

static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One `mascc hook` call (when the condition has hooks).
fn hook(c: &AgentCall, payload: Value) {
    if c.settings.is_none() {
        return;
    }
    use std::io::Write as _;
    let mut child = std::process::Command::new(c.cfg.bin.clone().unwrap_or_else(default_bin))
        .arg("hook")
        .current_dir(c.wt)
        .env("MASCC_HOME", c.home)
        .env("MASCC_DAEMON", "off")
        .env("MASCC_TASK", format!("task-{}", c.task.id))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    child.wait().unwrap();
}

/// A file written as a Write tool call, through the hooks.
fn write(c: &AgentCall, path: &std::path::Path, content: &str) {
    let session = format!("fake-t{}-{}", c.task.id, c.attempt);
    let id = format!("toolu_br_{}", SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let base = serde_json::json!({"session_id": session, "cwd": c.wt, "tool_name": "Write", "tool_input": {"file_path": path, "content": content}, "tool_use_id": id, "prompt_id": format!("p_{session}")});
    let mut pre = base.clone();
    pre["hook_event_name"] = "PreToolUse".into();
    hook(c, pre);
    fs::write(path, content).unwrap();
    let mut post = base;
    post["hook_event_name"] = "PostToolUse".into();
    post["tool_response"] = serde_json::json!({"type": "update", "filePath": path});
    hook(c, post);
}

/// Every call of every helper in pkg/m*.py rewritten to the helper's current form.
fn fix_calls(c: &AgentCall) {
    let wt = c.wt;
    let call = Regex::new(r"\b(h\d+)\.h\d+(?:_v2)?\(x(?:, 1)?\)(?:\[0\])?").unwrap();
    for e in fs::read_dir(wt.join("pkg")).unwrap().flatten() {
        let f = e.file_name().to_string_lossy().into_owned();
        if !(f.starts_with('m') && f.ends_with(".py")) {
            continue;
        }
        let text = fs::read_to_string(e.path()).unwrap();
        let fixed = call.replace_all(&text, |c: &regex::Captures| call_of(&fs::read_to_string(wt.join(format!("pkg/{}.py", &c[1]))).unwrap(), &c[1]));
        if fixed != text {
            write(c, &e.path(), &fixed);
        }
    }
}

fn scripted(c: &AgentCall) -> AgentRun {
    let t = c.task;
    let h = t.target.clone();
    let session = format!("fake-t{}-{}", t.id, c.attempt);
    hook(c, serde_json::json!({"hook_event_name": "SessionStart", "session_id": session, "cwd": c.wt, "source": "startup"}));
    if c.kind == RunKind::Repair {
        fix_calls(c);
    } else if t.kind == TaskKind::Disruptor {
        let rel = c.wt.join(format!("pkg/{h}.py"));
        let src = fs::read_to_string(&rel).unwrap();
        let ret = Regex::new(r"(?m)return (.*)$").unwrap();
        let next = match t.change {
            Some(Change::Param) => ret.replace(&src.replace(&format!("def {h}(x):"), &format!("def {h}(x, scale):")), "return ($1) * scale").into_owned(),
            Some(Change::Rename) => src.replace(&format!("def {h}("), &format!("def {h}_v2(")),
            _ => ret.replace(&src, "return ($1, x)").into_owned(),
        };
        write(c, &rel, &next);
        fix_calls(c);
    } else {
        let call = call_of(&fs::read_to_string(c.wt.join(format!("pkg/{h}.py"))).unwrap(), &h);
        for a in t.modules.clone().unwrap_or_default() {
            let m = c.wt.join(format!("pkg/m{a}.py"));
            write(c, &m, &format!("{}\n\ndef feat{}_{a}(x):\n    return {call} * 2 + {}\n", fs::read_to_string(&m).unwrap(), t.id, t.salt % 9 + 1));
            let tf = c.wt.join(format!("tests/test_m{a}.py"));
            write(c, &tf, &format!("{}\n\ndef test_feat{}_{a}():\n    assert isinstance(m{a}.feat{}_{a}(1), int)\n", fs::read_to_string(&tf).unwrap(), t.id, t.id));
        }
    }
    AgentRun { task: t.id as i64, attempt: c.attempt, kind: c.kind, exit: Some(0), ms: 10.0, cost_usd: Some(0.01), ..AgentRun::default() }
}

#[test]
fn live_git_only_a_branch_breaks_main_and_one_repair_turn_fixes_it() {
    let mut c = cfg("git", 1.0);
    c.fetch_every = 1.0;
    c.inner = live_condition("warn+check").unwrap();
    let template = LiveConfig { model: "fake".into(), budget_usd: 0.0, timeout_ms: 60_000, ..LiveConfig::new(c.inner.clone()) };
    let r = live_branches(&c, &template, &scripted).unwrap();
    let l = format!("{}\n{}", log(&r), r["branches"].as_array().unwrap().iter().map(|b| format!("{}: {} {}", b["branch"], b["inner"]["log"], b["inner"]["goals"])).collect::<Vec<_>>().join("\n"));
    assert_eq!(r["mode"], "live");
    assert!(r["brokenMain"].as_u64().unwrap() >= 1, "{l}");
    assert_eq!(r["allCorrect"], true, "{l}\n{}", serde_json::to_string_pretty(&r["branches"]).unwrap());
    assert!(r["wastedRuns"].as_u64().unwrap() >= 1, "{l}");
    assert_eq!(r["pairs"].as_array().unwrap().len(), 2);
    assert!(r["pairs"].as_array().unwrap().iter().all(|p| p["told"] == false));
    for b in r["branches"].as_array().unwrap() {
        // Each person's inner level landed its own tasks on its branch, correct there.
        assert_eq!(b["inner"]["metrics"]["allCorrect"], true, "{}", b["inner"]["log"]);
    }
    assert!(r["pushes"].as_u64().unwrap() >= 2, "{r}");
}

#[test]
fn live_mascc_between_branches_rejections_are_probed_and_repaired() {
    let dir = tempfile::Builder::new().prefix("mascc-bench-branch-stub-live-").tempdir().unwrap();
    let mut c = cfg("mascc", 1.0);
    c.fetch_every = 1.0;
    c.bin = Some(stub_mascc(dir.path()));
    c.inner = live_condition("warn+check").unwrap();
    let template = LiveConfig { model: "fake".into(), budget_usd: 0.0, timeout_ms: 60_000, ..LiveConfig::new(c.inner.clone()) };
    let r = live_branches(&c, &template, &scripted).unwrap();
    let l = log(&r);
    assert_eq!(r["outerRejections"], 2, "{l}");
    assert_eq!(r["rejectionsProbed"], 2, "{l}");
    assert!(r["rejectionsWouldPass"].as_u64().unwrap() >= 1, "{l}");
    assert_eq!(r["allCorrect"], true, "{l}");
    assert!(r["wastedRuns"].as_u64().unwrap() >= 2, "{l}");
    let md = mascc_bench::branches::markdown(std::slice::from_ref(&r));
    assert!(md.contains("| claude mascc | 1 | 1/1 | 2 |"), "{md}");
}
