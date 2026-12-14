//! The trace recorder: a shim in front of the mascc command. Run it exactly as mascc
//! (`mascc-bench trace shim hook`, `mascc-bench trace shim land --json`); it forwards to the real mascc
//! (`BENCH_TRACE_TARGET`, a JSON array; default: this workspace's build, see mascc_conformance::mascc_bin) with the
//! same args, stdin, cwd and environment, and passes its stdout, stderr and exit code back. With `BENCH_TRACE_DIR` set
//! it also writes one event file per invocation there: the stdin payload, the environment mascc reads, the cwd, the
//! time, mascc's stdout and exit code, and the repository's state before and after (mascc_conformance::trace). Without
//! it, it only forwards. mascc itself is not changed.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use mascc_conformance::names::{cmd, env as menv};
use mascc_conformance::trace::{git_state, path_forms, recorded_env, shim_env, GitState, FIXED_DATES};
use serde_json::{json, Map, Value};

/// The repository's local policy (MASCC_HOME/repos/<key>/policy.json, outside git: the bench writes it there), or
/// None. The state directory is the one whose repo.json names a repository under the run root.
fn local_policy_text(home: Option<&str>, root: &Path) -> Option<String> {
    let repos = Path::new(home?).join("repos");
    let roots = path_forms(root);
    for d in fs::read_dir(&repos).ok()?.flatten() {
        let Ok(text) = fs::read_to_string(d.path().join("repo.json")) else { continue };
        let Ok(info) = serde_json::from_str::<Value>(&text) else { continue };
        let Some(common) = info.get("commonDir").and_then(Value::as_str).filter(|c| !c.is_empty()) else { continue };
        if !roots.iter().any(|r| common.starts_with(r.as_str())) {
            continue;
        }
        let f = d.path().join("policy.json");
        return if f.exists() { fs::read_to_string(f).ok() } else { None };
    }
    None
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

fn state_json(s: &GitState) -> Value {
    serde_json::to_value(s).unwrap_or(Value::Null)
}

/// Run the shim with mascc's arguments; returns mascc's exit code.
pub fn main(args: &[String]) -> i32 {
    let target: Vec<String> = match std::env::var(shim_env::TARGET) {
        Ok(t) if !t.is_empty() => match serde_json::from_str(&t) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("mascc-bench trace shim: {}: {e}", shim_env::TARGET);
                return 2;
            }
        },
        _ => mascc_conformance::mascc_bin(),
    };
    let Some((program, pre)) = target.split_first() else {
        eprintln!("mascc-bench trace shim: {} is empty", shim_env::TARGET);
        return 2;
    };
    let dir = std::env::var(shim_env::DIR).ok().filter(|d| !d.is_empty());
    let root = std::env::var(shim_env::ROOT).ok().filter(|d| !d.is_empty());
    let mut env: BTreeMap<String, String> = std::env::vars().filter(|(k, _)| !shim_env::ALL.contains(&k.as_str())).collect();
    let is_hook = args.first().map(String::as_str) == Some(cmd::HOOK[0]);
    // Only the hook reads stdin; a command run from a terminal or a git hook must not block on it.
    let stdin: Option<String> = is_hook.then(|| {
        let mut s = String::new();
        let _ = std::io::stdin().read_to_string(&mut s);
        s
    });
    let (Some(dir), Some(root)) = (dir, root) else {
        let mut c = Command::new(program);
        c.args(pre).args(args).env_clear().envs(&env);
        c.stdin(if is_hook { Stdio::piped() } else { Stdio::inherit() });
        let Ok(mut child) = c.spawn() else { return 1 };
        if let (Some(mut i), Some(s)) = (child.stdin.take(), &stdin) {
            let _ = i.write_all(s.as_bytes());
        }
        return child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    };
    let root = Path::new(&root);
    for (k, v) in FIXED_DATES {
        env.insert(k.to_string(), v.to_string());
    }
    let start = now_ms();
    let t0: u128 = std::env::var(shim_env::T0).ok().and_then(|t| t.parse().ok()).unwrap_or(start);
    // mascc's "now" (spec/gaps.md U2): fixed per invocation and recorded, so a replay takes the same time-dependent
    // decisions however slowly it runs. A process that already has one (a test, a runner started by a hook) keeps it.
    env.entry(menv::NOW.to_string()).or_insert_with(|| start.to_string());
    let cwd = std::env::current_dir().unwrap_or_default();
    let safe_state = || -> GitState {
        std::panic::catch_unwind(|| git_state(&cwd, root, true)).unwrap_or_default()
    };
    let before = safe_state();
    let local_policy = local_policy_text(env.get(menv::HOME).map(String::as_str), root);
    let mut c = Command::new(program);
    c.args(pre).args(args).current_dir(&cwd).env_clear().envs(&env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let (code, stdout, stderr) = match c.spawn() {
        Ok(mut child) => {
            let input = stdin.clone().unwrap_or_default();
            let mut i = child.stdin.take().expect("stdin");
            let writer = std::thread::spawn(move || {
                let _ = i.write_all(input.as_bytes());
            });
            let out = child.wait_with_output();
            let _ = writer.join();
            match out {
                Ok(o) => (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned()),
                Err(_) => (-1, String::new(), String::new()),
            }
        }
        Err(_) => (-1, String::new(), String::new()),
    };
    let after = safe_state();
    let mut recorded = Map::new();
    for k in recorded_env() {
        if let Some(v) = env.get(k) {
            recorded.insert(k.to_string(), json!(v));
        }
    }
    let event = json!({
        "t": start as i64 - t0 as i64, "kind": if is_hook { "hook" } else { "command" }, "args": args,
        "cwd": cwd.to_string_lossy(), "env": recorded, "stdin": stdin, "localPolicy": local_policy,
        "code": code, "stdout": stdout, "stderr": stderr, "before": state_json(&before), "after": state_json(&after),
    });
    let events = Path::new(&dir).join("events");
    let _ = fs::create_dir_all(&events);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let offset = start.saturating_sub(t0);
    let name = format!("{offset:012}-{nanos:09}-{}.json", std::process::id());
    let _ = fs::write(events.join(name), mascc_stig_core::json::stringify(&event));
    let _ = std::io::stdout().write_all(stdout.as_bytes());
    let _ = std::io::stderr().write_all(stderr.as_bytes());
    if code == -1 {
        1
    } else {
        code
    }
}
