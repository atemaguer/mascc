//! Conformance: the detached mascc processes (spec/daemon.md "Detached processes"). A clone's background publisher
//! (`mascc workspace publish --background`, which its hooks start) is listed by `mascc status` while it runs, and exits
//! when what it works for is gone: its clone removed (or removed and made again at the same path), or the
//! repository's store. Before, one ran for 1 day 22 hours after its worktree was gone.

use std::path::Path;
use std::time::{Duration, Instant};

use mascc_conformance::*;
use serde_json::Value;

const GEOMETRY: &str = "def area(width, height):\n    return width * height\n";

/// Two clones, a and b, and a publish interval long enough that a write keeps the publisher waiting (the clone was
/// published when it was made: the next push is due an interval later; it lingers twice the interval).
fn sandbox() -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/geometry.py", GEOMETRY)]).workspaces(&[]).env(env::TEST_PUBLISH_INTERVAL_MS, "30000"));
    sb.add_clone_from("a", "main");
    sb.add_clone_from("b", "main");
    sb
}

/// The background processes `mascc status --json` lists.
fn background(sb: &Sandbox) -> Vec<Value> {
    let s = sb.json(&argv![cmd::STATUS, "--json"], &sb.main);
    s["background"].as_array().cloned().unwrap_or_default()
}

fn alive(pid: i64) -> bool {
    std::process::Command::new("kill").args(["-0", &pid.to_string()]).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
}

fn eventually(secs: u64, f: impl Fn() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    f()
}

/// Alice writes in clone a: its publisher starts. Its pid, once `mascc status` lists it.
fn publisher_of_a(sb: &Sandbox) -> i64 {
    let alice = ClaudeAgent::new(sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice");
    alice.write("src/geometry.py", &format!("{GEOMETRY}\nN = 1\n"));
    let a = std::fs::canonicalize(sb.wt("a")).unwrap();
    let mine = |p: &Value| p["kind"] == "publish" && p["cwd"].as_str().and_then(|c| std::fs::canonicalize(c).ok()).as_deref() == Some(a.as_path());
    assert!(eventually(15, || background(sb).iter().any(mine)), "listed: {:#?}", background(sb));
    let p = background(sb).into_iter().find(mine).unwrap();
    let pid = p["pid"].as_i64().unwrap();
    assert!(alive(pid));
    assert!(p["started"].as_i64().is_some() && p["watching"].as_array().is_some_and(|w| !w.is_empty()), "{p:#}");
    let text = sb.mascc(&argv![cmd::STATUS], &sb.main);
    assert!(text.stdout.contains("Running in the background") && text.stdout.contains(&format!("pid {pid}  publishes a clone's state")), "{}", text.stdout);
    pid
}

#[test]
fn a_publisher_is_listed_and_exits_when_its_clone_is_removed_and_made_again() {
    let sb = sandbox();
    let pid = publisher_of_a(&sb);
    // The clone removed, and another directory made at its place with a `.git` (what a removed and re-created
    // worktree looks like to a process that only asks whether `.git` exists).
    let a = sb.wt("a");
    std::fs::remove_dir_all(&a).unwrap();
    std::fs::create_dir_all(a.join(".git")).unwrap();
    assert!(eventually(20, || !alive(pid)), "the publisher of a removed clone exits");
    assert!(background(&sb).iter().all(|p| p["pid"].as_i64() != Some(pid)), "and is no longer listed");
    std::fs::remove_dir_all(&a).unwrap();
}

#[test]
fn a_publisher_exits_when_the_repositorys_store_is_gone() {
    let sb = sandbox();
    let pid = publisher_of_a(&sb);
    let store = sb.store_path();
    let dir = store.parent().unwrap().to_path_buf();
    for f in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{f}", store.display()));
    }
    assert!(eventually(20, || !alive(pid)), "the publisher of a repository whose store is gone exits");
    let errors = std::fs::read_to_string(Path::new(&dir).join("errors.log")).unwrap_or_default();
    assert!(errors.contains(&format!("mascc (pid {pid}): exiting:")), "it says why: {errors}");
}

/// The harness stops what its tests started: the detached processes registered under a sandbox go with it, at once
/// (not when their lifeline notices). Before, publishers outlived their sandboxes by days.
#[test]
fn the_harness_stops_the_publishers_a_sandbox_started() {
    let sb = sandbox();
    let pid = publisher_of_a(&sb);
    let stopped = process::stop_detached(&sb.base);
    assert!(stopped.contains(&pid), "stopped {stopped:?}, not the publisher {pid}");
    assert!(eventually(3, || !alive(pid)), "the publisher is stopped");
}

/// A forwarding process (a clone joined through a gateway) stuck in a call that never returns (the gateway is frozen:
/// it holds the connection and never answers) still exits once its clone is removed: its lifeline thread ends it. The
/// processes leaked from sandboxes.rs and machines.rs ran days in such calls.
#[test]
fn a_forwarder_stuck_in_a_call_exits_when_its_clone_is_removed() {
    use mascc_conformance::gateway_kit::*;
    let w = World::with(&[], |sb| {
        sb.set_env("MASCC_USER", "dave");
        sb.set_env("MASCC_TEST_PUBLISH_INTERVAL_MS", "0");
        sb
    });
    let g = w.gateway(&w.gateway_token, &[(SANDBOX, USER, AGENT, true)]);
    let s = w.sandbox("box");
    let (dir, _) = w.new_sandbox(&s, &w.socket(SANDBOX), "a");
    let a = w.agent(&s, "sess-a", &dir);
    a.read("pkg/shop.py");
    let procs = dir.join(".git/mascc-remote/procs");
    let pid_of = || -> Option<i64> {
        std::fs::read_dir(&procs).ok()?.flatten().filter_map(|e| serde_json::from_str::<Value>(&std::fs::read_to_string(e.path()).ok()?).ok()).find(|v| v["kind"] == "forward")?["pid"].as_i64().filter(|&p| alive(p))
    };
    assert!(eventually(15, || pid_of().is_some()), "a forwarding process starts");
    let pid = pid_of().unwrap();
    // The gateway frozen; the agent writes: the forwarder sends to it and waits for an answer that never comes.
    let gw = g.child.id().to_string();
    let signal = |sig: &str| assert!(std::process::Command::new("kill").args([sig, &gw]).status().unwrap().success());
    signal("-STOP");
    a.edit("pkg/shop.py", "return \"item\"", "return \"thing\"");
    std::thread::sleep(Duration::from_secs(3));
    assert!(alive(pid), "the forwarder waits on the frozen gateway");
    std::fs::remove_dir_all(&dir).unwrap();
    let gone = eventually(40, || !alive(pid));
    signal("-CONT");
    assert!(gone, "the forwarder of a removed clone exits, even stuck in a call");
}

/// A forwarding process whose coordinator takes the connection and never answers, while its clone is still there:
/// each `Forward`/`News` call fails at its deadline (`MASCC_FORWARD_CALL_MS`) and is tried again on a new connection,
/// so the process's own loop goes on, and it exits soon after its clone is removed (before its lifeline thread, the
/// backstop, would: that one waits 10 s). Before, the call waited for ever while the clone was there.
#[test]
fn a_forwarder_whose_coordinator_never_answers_retries_and_exits_when_its_clone_is_removed() {
    use mascc_conformance::gateway_kit::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let w = World::with(&[], |sb| {
        sb.set_env("MASCC_USER", "dave");
        sb.set_env("MASCC_TEST_PUBLISH_INTERVAL_MS", "0");
        sb
    });
    let _g = w.gateway(&w.gateway_token, &[(SANDBOX, USER, AGENT, true)]);
    let s = w.sandbox("box");
    let (dir, _) = w.new_sandbox(&s, &w.socket(SANDBOX), "a");
    // The hung coordinator: it accepts every connection and keeps it, and never reads or answers.
    let hung_dir = tempfile::tempdir().unwrap();
    let hung = hung_dir.path().join("hung.sock");
    let listener = std::os::unix::net::UnixListener::bind(&hung).unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let n = accepted.clone();
    std::thread::spawn(move || {
        let mut held = vec![];
        for c in listener.incoming().flatten() {
            n.fetch_add(1, Ordering::SeqCst);
            held.push(c);
        }
    });
    let a = w.agent(&s, "sess-a", &dir).env("MASCC_SERVER", &format!("unix:{}", hung.display())).env("MASCC_FORWARD_CALL_MS", "500");
    a.read("pkg/shop.py");
    let procs = dir.join(".git/mascc-remote/procs");
    let pid_of = || -> Option<i64> {
        std::fs::read_dir(&procs).ok()?.flatten().filter_map(|e| serde_json::from_str::<Value>(&std::fs::read_to_string(e.path()).ok()?).ok()).find(|v| v["kind"] == "forward")?["pid"].as_i64().filter(|&p| alive(p))
    };
    assert!(eventually(15, || pid_of().is_some()), "a forwarding process starts");
    let pid = pid_of().unwrap();
    a.edit("pkg/shop.py", "return \"item\"", "return \"thing\"");
    // It times out and tries again, on new connections, while the clone is there.
    let status = dir.join(".git/mascc-remote/status.json");
    let timed_out = || std::fs::read_to_string(&status).is_ok_and(|t| t.contains("no answer within 500 ms"));
    assert!(eventually(20, || timed_out() && accepted.load(Ordering::SeqCst) >= 3), "calls time out and are retried: {} connections, status {:?}", accepted.load(Ordering::SeqCst), std::fs::read_to_string(&status));
    assert!(alive(pid), "the forwarder goes on while its clone is there");
    // Its own loop, not the lifeline thread, sees the clone gone.
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(eventually(8, || !alive(pid)), "the forwarder exits soon after its clone is removed");
}
