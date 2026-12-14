//! Conformance: mascc's git hooks never pile up checks. Each commit, merge and rebase in any workspace runs `mascc check
//! --all --warn --quiet --coalesce` in the background, and that check reads every workspace with open work. Without
//! coalescing, a burst of commits started one full check per commit, all at once (20 or more under load, each taking
//! seconds). Now at most one runs at a time per target branch; a hook that comes
//! while it runs makes it run once more, after it, instead of starting another (spec/cli.md, `check --coalesce`).
//!
//! The first test pins it: agents commit as fast as they can in several workspaces at once, and the log of the runs
//! (`auto/check-main.log` in the state directory) has no two runs that overlap, and a run that started after the
//! last commit (no event is lost). The second (ignored, run by hand) measures the pile-up: several agents making many
//! quick tool calls, with commits, under a load generator; it prints the agent hook's latency (p50, p95) and how many
//! check processes ran at once. MASCC_PILEUP_BIN runs it with another binary (an older build: the before).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::*;
use serde_json::{json, Value};

/// Tracked files besides the agents' own: a check reads a real project's worth of working tree.
const PAD: usize = 100;

fn wall_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn names(n: usize) -> Vec<String> {
    (0..n).map(|i| ((b'a' + i as u8) as char).to_string()).collect()
}

/// A sandbox mascc is set up in (agent hooks and git hooks) with `agents` workspaces, each with an agent holding open
/// work (a read and an uncommitted edit of its own file), so every check reads every workspace.
fn set_up(agents: usize, bin: Option<Vec<String>>) -> Sandbox {
    let ws = names(agents);
    let mut files: Vec<(String, String)> = (0..PAD).map(|i| (format!("pad/{:02}/f{i}.py", i % 20), format!("V{i} = {i}\n"))).collect();
    for w in &ws {
        files.push((format!("src/{w}.py"), format!("def f_{w}(x):\n    return x + 1\n")));
    }
    files.push(("src/shared.py".into(), "RATE = 3\n".into()));
    let refs: Vec<&str> = ws.iter().map(String::as_str).collect();
    let mut opts = RepoOptions::new().files(&files).workspaces(&refs).setup(&[]);
    if let Some(b) = bin {
        opts = opts.bin(b);
    }
    let sb = Sandbox::with(opts);
    write_local_policy(&sb, &json!({"automation": {"sync": "advise"}}));
    for w in &ws {
        let a = ClaudeAgent::new(&sb, &format!("agent-{w}"), sb.wt(w));
        a.read("src/shared.py");
        a.edit(&format!("src/{w}.py"), "x + 1", "x + 2");
    }
    sb
}

/// The state directory's coalesced check log for `main`: (start, end, pid) of each run.
fn check_runs(sb: &Sandbox) -> Vec<(i64, i64, u32)> {
    let log = sb.store_path().parent().expect("the state directory").join("auto").join("check-main.log");
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.parse().ok()?, w.next()?.parse().ok()?, w.next()?.parse().ok()?))
        })
        .collect()
}

fn pending(sb: &Sandbox) -> bool {
    sb.store_path().parent().expect("the state directory").join("auto").join("check-main.again").exists()
}

fn git_in(env: &BTreeMap<String, String>, cwd: &Path, args: &[&str]) -> bool {
    Command::new("git").args(args).current_dir(cwd).env_clear().envs(env).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// The mascc check processes that run now: `<bin> check --all` command lines (another test's count too).
fn checks_running(bin: &str) -> usize {
    let Ok(o) = Command::new("ps").args(["-axo", "command="]).output() else { return 0 };
    let pat = format!("{bin} check --all");
    String::from_utf8_lossy(&o.stdout).lines().filter(|l| l.starts_with(&pat)).count()
}

/// Wait until no check of this binary runs (or 60 s passed), so the sandbox is not removed under one.
fn wait_for_checks(bin: &str) {
    let until = Instant::now() + Duration::from_secs(60);
    while checks_running(bin) > 0 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
}

// Agents commit as fast as they can in three workspaces at once: every commit's post-commit hook asks for a check of
// all open work. Never do two checks run at once, and the last commit is checked by a run that started after it.
#[test]
fn hook_checks_never_overlap_and_the_last_commit_is_checked() {
    let sb = set_up(3, None);
    let bin = sb.bin.join(" ");
    let env = sb.process_env(&[]);
    let last_start = Arc::new(Mutex::new(0i64));
    let commits = 6;
    let threads: Vec<_> = names(3)
        .into_iter()
        .map(|w| {
            // A clone (`MASCC_TEST_WORKSPACE_KIND`) has git hooks of its own, copied from the main checkout's when
            // mascc made it: its commits ask for the same check, coalesced with the worktrees'.
            let (env, wt, last_start) = (env.clone(), sb.wt(&w), last_start.clone());
            std::thread::spawn(move || {
                for n in 0..commits {
                    let t = wall_ms();
                    {
                        let mut l = last_start.lock().unwrap();
                        *l = (*l).max(t);
                    }
                    assert!(git_in(&env, &wt, &["commit", "-q", "--allow-empty", "-m", &format!("{w} {n}")]), "git commit in wt-{w}");
                }
            })
        })
        .collect();
    for t in threads {
        t.join().expect("an agent");
    }
    let last = *last_start.lock().unwrap();
    // The check the last commit asked for: a run that started after it (a hook starts its check in the background).
    let until = Instant::now() + Duration::from_secs(120);
    loop {
        let runs = check_runs(&sb);
        if runs.iter().any(|r| r.0 >= last) && !pending(&sb) {
            break;
        }
        assert!(Instant::now() < until, "no check ran after the last commit (runs: {runs:?}, pending: {})", pending(&sb));
        std::thread::sleep(Duration::from_millis(100));
    }
    wait_for_checks(&bin);
    let runs = check_runs(&sb);
    eprintln!("{} commits: {} check runs", 3 * commits, runs.len());
    let mut sorted = runs.clone();
    sorted.sort();
    for w in sorted.windows(2) {
        assert!(w[1].0 >= w[0].1, "two checks ran at once: {:?} and {:?} (all: {sorted:?})", w[0], w[1]);
    }
    assert!(runs.len() <= 3 * commits, "more checks than events: {runs:?}");
    assert!(!pending(&sb), "a request was left unserved");
}

// A check asked for while one runs (this test holds its lock, as the running one does) exits 0 at once without
// checking, and leaves a request; the next one that gets the lock serves it. `--coalesce` without `--all` is wrong.
#[test]
fn a_coalesced_check_while_one_runs_leaves_a_request_and_returns() {
    let sb = set_up(2, None);
    let wrong = sb.mascc(&["check", "--coalesce", "--warn"], &sb.main);
    assert_eq!(wrong.code, 2, "--coalesce needs --all: {}", wrong.stderr);
    let auto = sb.store_path().parent().expect("the state directory").join("auto");
    std::fs::create_dir_all(&auto).expect("auto");
    let held = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(auto.join("check-main.lock")).expect("the lock");
    held.lock().expect("flock");
    let r = sb.mascc(&["check", "--all", "--warn", "--quiet", "--coalesce"], &sb.main);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(check_runs(&sb).is_empty(), "it checked while another held the lock: {:?}", check_runs(&sb));
    assert!(pending(&sb), "it left the running one a request");
    drop(held);
    // Closing `held` does not always let the lock go at once: a process another thread of this test binary is
    // starting (the other test's git and hooks) gets a copy of every descriptor open in it, `held`'s too, and keeps it
    // (and the flock) until its exec, which load delays. A check that comes meanwhile only leaves a request, as it
    // should; the next one that gets the lock serves both.
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let r = sb.mascc(&["check", "--all", "--warn", "--quiet", "--coalesce"], &sb.main);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        if !check_runs(&sb).is_empty() || Instant::now() > until {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(check_runs(&sb).len(), 1, "one run for both requests");
    assert!(!pending(&sb));
}

// ---------------------------------------------------------------- the measurement (by hand)

struct Hook {
    bin: Vec<String>,
    env: BTreeMap<String, String>,
}

impl Hook {
    /// One hook event as the harness sends it; its wall time in ms.
    fn send(&self, payload: &Value) -> f64 {
        let cwd = payload["cwd"].as_str().expect("cwd").to_string();
        let t0 = Instant::now();
        let mut c = Command::new(&self.bin[0])
            .args(&self.bin[1..])
            .args(["hook", "--agent", "claude-code"])
            .current_dir(cwd)
            .env_clear()
            .envs(&self.env)
            .env(env::HOOK_MARKER, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the hook");
        {
            use std::io::Write;
            let _ = c.stdin.take().expect("stdin").write_all(payload.to_string().as_bytes());
        }
        let _ = c.wait();
        t0.elapsed().as_secs_f64() * 1000.0
    }
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() as f64 - 1.0) * p).round() as usize]
}

fn env_num(name: &str, dflt: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(dflt)
}

// MASCC_PILEUP_AGENTS (4), MASCC_PILEUP_CALLS (tool calls per agent, 60), MASCC_PILEUP_LOAD (busy processes, 8),
// MASCC_PILEUP_BIN (the binary; default the build's). Every 4th call is an edit, every 6th a commit (which fires the
// post-commit hook's check).
#[test]
#[ignore]
fn measure_hook_pileup() {
    let agents = env_num("MASCC_PILEUP_AGENTS", 4);
    let calls = env_num("MASCC_PILEUP_CALLS", 60);
    let load = env_num("MASCC_PILEUP_LOAD", 8);
    let bin = std::env::var("MASCC_PILEUP_BIN").ok().map(|b| vec![b]);
    let sb = set_up(agents, bin);
    let binline = sb.bin.join(" ");
    let env = sb.process_env(&[]);
    let mut busy: Vec<std::process::Child> =
        (0..load).map(|_| Command::new("yes").stdout(Stdio::null()).stdin(Stdio::null()).spawn().expect("yes")).collect();
    let stop = Arc::new(AtomicBool::new(false));
    let most = Arc::new(AtomicUsize::new(0));
    let samples = Arc::new(Mutex::new(Vec::<usize>::new()));
    let sampler = {
        let (stop, most, samples, binline) = (stop.clone(), most.clone(), samples.clone(), binline.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let n = checks_running(&binline);
                most.fetch_max(n, Ordering::Relaxed);
                samples.lock().unwrap().push(n);
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let t0 = Instant::now();
    let threads: Vec<_> = names(agents)
        .into_iter()
        .map(|w| {
            let hook = Hook { bin: sb.bin.clone(), env: env.clone() };
            let (env, wt, transcript) = (env.clone(), sb.wt(&w), sb.home.join(format!("{w}.jsonl")));
            std::thread::spawn(move || {
                let mut ms = vec![];
                let base = |tool: &str, input: Value, id: &str| {
                    json!({"session_id": format!("agent-{w}"), "transcript_path": transcript.to_string_lossy(), "cwd": wt.to_string_lossy(),
                        "permission_mode": "default", "prompt_id": format!("p-{w}"), "tool_name": tool, "tool_input": input, "tool_use_id": id})
                };
                let file: PathBuf = wt.join(format!("src/{w}.py"));
                for n in 0..calls {
                    let id = format!("toolu_pileup_{w}_{n}");
                    let (tool, input) = if n % 6 == 5 {
                        ("Bash", json!({"command": format!("git commit -qam 'step {n}'")}))
                    } else if n % 4 == 3 {
                        ("Edit", json!({"file_path": file.to_string_lossy(), "old_string": "return", "new_string": "return"}))
                    } else {
                        ("Read", json!({"file_path": wt.join(format!("pad/{:02}/f{}.py", n % 20, n % PAD)).to_string_lossy()}))
                    };
                    let mut pre = base(tool, input.clone(), &id);
                    pre["hook_event_name"] = json!("PreToolUse");
                    ms.push(hook.send(&pre));
                    if tool == "Bash" {
                        let _ = std::fs::write(&file, format!("def f_{w}(x):\n    return x + {n}\n"));
                        git_in(&env, &wt, &["commit", "-qam", &format!("step {n}")]);
                    } else if tool == "Edit" {
                        let _ = std::fs::write(&file, format!("def f_{w}(x):\n    return x + {}\n", n + 100));
                    }
                    let mut post = base(tool, input, &id);
                    post["hook_event_name"] = json!("PostToolUse");
                    post["tool_response"] = json!({"ok": true});
                    ms.push(hook.send(&post));
                }
                ms
            })
        })
        .collect();
    let mut ms: Vec<f64> = threads.into_iter().flat_map(|t| t.join().expect("an agent")).collect();
    let work = t0.elapsed();
    wait_for_checks(&binline);
    let drain = t0.elapsed();
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    for b in busy.iter_mut() {
        let _ = b.kill();
        let _ = b.wait();
    }
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let s = samples.lock().unwrap();
    let mean = s.iter().sum::<usize>() as f64 / s.len().max(1) as f64;
    let runs = check_runs(&sb);
    let mut sorted = runs.clone();
    sorted.sort();
    let overlaps = sorted.windows(2).filter(|w| w[1].0 < w[0].1).count();
    let run_ms: Vec<i64> = runs.iter().map(|r| r.1 - r.0).collect();
    eprintln!(
        "PILEUP bin={} agents={agents} calls/agent={calls} load={load} hooks={} p50={:.0}ms p95={:.0}ms max={:.0}ms | check processes at once: max {} mean {mean:.2} | logged runs {} (overlapping {overlaps}, mean {} ms) | agents done {:.1}s, checks drained {:.1}s",
        sb.bin[0],
        ms.len(),
        pct(&ms, 0.5),
        pct(&ms, 0.95),
        ms.last().copied().unwrap_or(0.0),
        most.load(Ordering::Relaxed),
        runs.len(),
        run_ms.iter().sum::<i64>() / (run_ms.len().max(1) as i64),
        work.as_secs_f64(),
        drain.as_secs_f64(),
    );
}
