//! Conformance: many mascc processes at once against one repository. `worktree new` for N agents started at the same
//! moment, while N other agents' hooks record their tool calls: every command succeeds, every hook records its event,
//! and nobody sees "database is locked". `MASCC_CONCURRENCY_N` sets N (default 8).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

fn n() -> usize {
    std::env::var("MASCC_CONCURRENCY_N").ok().and_then(|v| v.parse().ok()).filter(|&n| n > 0).unwrap_or(8)
}

/// Run mascc (on another thread; the caller joins it), with the time it took added to stderr when it fails.
fn start(sb: &Sandbox, args: Vec<String>, cwd: PathBuf, input: Option<String>, env: &[(&str, &str)]) -> impl FnOnce() -> Run + Send {
    let argv = argv![&sb.bin, &args];
    let env = sb.process_env(env);
    move || {
        let t0 = Instant::now();
        let mut r = process::spawn(&argv, &cwd, input.as_deref(), Some(&env));
        if r.code != 0 {
            r.stderr.push_str(&format!(" [{} ms]", t0.elapsed().as_millis()));
        }
        r
    }
}

/// One agent's events in order (SessionStart, then a Read as PreToolUse and PostToolUse), each a hook process.
fn agent_events(sb: &Sandbox, a: &ClaudeAgent, i: usize) -> impl FnOnce() -> Vec<Run> + Send {
    let base = json!({"session_id": a.session, "transcript_path": a.transcript.s(), "cwd": a.cwd.s(), "permission_mode": "default", "prompt_id": a.prompt});
    let file = a.cwd.join("README.md");
    let mut read = base.clone();
    read["tool_name"] = json!("Read");
    read["tool_input"] = json!({"file_path": file.s()});
    read["tool_use_id"] = json!(format!("toolu_conc_{i}"));
    let mut start_ev = base;
    start_ev["hook_event_name"] = json!("SessionStart");
    start_ev["source"] = json!("startup");
    let mut pre = read.clone();
    pre["hook_event_name"] = json!("PreToolUse");
    let mut post = read;
    post["hook_event_name"] = json!("PostToolUse");
    post["tool_response"] = json!({"type": "text", "file": {"filePath": file.s(), "content": ""}});
    let runs: Vec<_> = [start_ev, pre, post]
        .iter()
        .map(|e| start(sb, argv![cmd::HOOK], a.cwd.clone(), Some(to_json(e)), &[(env::HOOK_MARKER, "1")]))
        .collect();
    move || runs.into_iter().map(|r| r()).collect()
}

// TS: `${N} worktree new and ${N} agents' hooks at once: all succeed, all recorded, no "database is locked"`
#[test]
fn n_workspace_new_and_n_agents_hooks_at_once_all_succeed_all_recorded_no_database_is_locked() {
    let n = n();
    let names: Vec<String> = (0..n).map(|i| format!("h{i}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let sb = Sandbox::with(RepoOptions::new().workspaces(&refs));
    let agents: Vec<ClaudeAgent> = (0..n).map(|i| ClaudeAgent::new(&sb, &format!("conc-{i}"), sb.wt(&format!("h{i}")))).collect();
    // Half named, half not: unnamed ones started in the same millisecond want the same name, and get different ones.
    let news: Vec<_> = (0..n)
        .map(|i| {
            let named: Vec<String> = if i % 2 == 1 { vec![] } else { vec![format!("n{i}")] };
            start(&sb, argv![cmd::WORKTREE, "new", named, "--json"], sb.main.clone(), None, &[])
        })
        .collect();
    let hooks: Vec<_> = agents.iter().enumerate().map(|(i, a)| agent_events(&sb, a, i)).collect();
    let (news, hooks): (Vec<Run>, Vec<Vec<Run>>) = std::thread::scope(|s| {
        let nh: Vec<_> = news.into_iter().map(|f| s.spawn(f)).collect();
        let hh: Vec<_> = hooks.into_iter().map(|f| s.spawn(f)).collect();
        (nh.into_iter().map(|h| h.join().unwrap()).collect(), hh.into_iter().map(|h| h.join().unwrap()).collect())
    });
    for (i, r) in news.iter().enumerate() {
        assert_eq!(r.code, 0, "worktree new #{i} failed ({}): {}", r.code, r.stderr);
    }
    let locked = Regex::new("(?i)locked|busy").unwrap();
    for r in news.iter().chain(hooks.iter().flatten()) {
        assert!(!locked.is_match(&r.stderr), "{}", r.stderr);
    }
    for r in hooks.iter().flatten() {
        assert_eq!(r.code, 0, "{}", r.stderr);
    }
    assert_eq!(sb.errors_log(), None, "no hook gave up");

    let paths: Vec<String> =
        news.iter().map(|r| serde_json::from_str::<Value>(&r.stdout).unwrap()["path"].as_str().unwrap().to_string()).collect();
    assert_eq!(paths.iter().collect::<BTreeSet<_>>().len(), n);
    let mut rows: Vec<String> = sb
        .sql("SELECT locator AS workspace_root FROM workspace WHERE origin = 'mascc' AND kind = 'git-worktree'", &[])
        .iter()
        .map(|r| r["workspace_root"].as_str().unwrap().to_string())
        .collect();
    rows.sort();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(rows, sorted);
    let calls: Vec<(String, String)> = sb
        .sql("SELECT session_id, status FROM call WHERE tool_name = 'Read' ORDER BY session_id", &[])
        .iter()
        .map(|c| (c["session_id"].as_str().unwrap().to_string(), c["status"].as_str().unwrap().to_string()))
        .collect();
    let mut want: Vec<(String, String)> = agents.iter().map(|a| (a.session.clone(), "ok".to_string())).collect();
    want.sort();
    assert_eq!(calls, want);
}

// TS: 'a hook that cannot get the store\'s write lock gives up in time: exit 0, no answer, nothing recorded'
#[test]
fn a_hook_that_cannot_get_the_stores_write_lock_gives_up_in_time_exit_0_no_answer_nothing_recorded() {
    let sb = Sandbox::new();
    let lock = rusqlite::Connection::open(sb.store_path()).unwrap();
    let a = ClaudeAgent::new(&sb, "conc-blocked", sb.wt("a"));
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let t0 = Instant::now();
    let payload = json!({"session_id": a.session, "transcript_path": a.transcript.s(), "cwd": a.cwd.s(), "hook_event_name": "PreToolUse",
        "tool_name": "Read", "tool_input": {"file_path": Path::new(&a.cwd).join("README.md").s()}, "tool_use_id": "toolu_conc_blocked"});
    let pre = start(&sb, argv![cmd::HOOK], a.cwd.clone(), Some(to_json(&payload)), &[(env::HOOK_MARKER, "1")])();
    let ms = t0.elapsed().as_millis();
    lock.execute_batch("ROLLBACK").unwrap();
    assert_eq!(pre.code, 0);
    assert_eq!(pre.stdout, "");
    assert!(ms < 9500, "the hook gave up within its 10 s timeout ({ms} ms)");
    assert!(sb.sql("SELECT id FROM call WHERE tool_use_id = 'toolu_conc_blocked'", &[]).is_empty());
    let log = sb.errors_log().unwrap_or_default();
    assert!(log.contains("store is busy"), "{log}");
    if std::env::var_os("MASCC_CONCURRENCY_DEBUG").is_some() {
        eprint!("hook gave up after {ms} ms: {log}");
    }
    assert!(!Regex::new(r"\n\s+at ").unwrap().is_match(&log), "a busy store is logged in one line, without a stack: {log}");
    drop(lock);
}

// conf-land's landing (txn #110): `mascc land` moved main, then found the store's write lock held by other mascc
// processes for more than 30 s, and printed "the mascc store is busy: … so nothing was recorded; try again" — but it had
// landed. Once the target has moved, a store that won't take the record is reported in the result, not as a failure.
#[test]
fn a_landing_that_cannot_record_itself_after_moving_main_says_it_landed_and_what_was_not_recorded() {
    let sb = Sandbox::new();
    let a = ClaudeAgent::new(&sb, "conc-land", sb.wt("a"));
    a.write("feature.txt", "a feature\n");
    let tip = mascc_conformance::scenario::commit_all(sb.wt("a"), "feature");
    let sync = tempfile::tempdir().unwrap();
    let (started, go) = (sync.path().join("started"), sync.path().join("go"));
    // The landing check: says it has started, then waits for the test to hold the store's write lock.
    let check = format!("touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done", started.s(), go.s());
    mascc_conformance::anomaly_kit::local_policy(&sb, &json!({"landing": {"checks": [check]}}));
    let land = std::thread::spawn(start(&sb, argv![cmd::LAND, "--json"], sb.wt("a").to_path_buf(), None, &[]));
    let t0 = Instant::now();
    while !started.exists() {
        assert!(t0.elapsed().as_secs() < 60, "the landing check never started");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let lock = rusqlite::Connection::open(sb.store_path()).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    std::fs::write(&go, "").unwrap();
    let r = land.join().unwrap();
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);

    assert_eq!(r.code, 0, "{}{}", r.stderr, r.stdout);
    assert!(!r.stderr.contains("nothing was recorded"), "{}", r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|_| panic!("no JSON: {}{}", r.stdout, r.stderr));
    let res = &v["results"][0];
    assert_eq!(res["result"], "landed", "{}", r.stdout);
    let unrecorded: Vec<&str> = res["unrecorded"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    assert_eq!(unrecorded.len(), 1, "{}", r.stdout);
    assert!(
        Regex::new(r"^the landing itself: the mascc store was busy \(other mascc processes held its write lock for more than \d+ s\)\. main has it; ")
            .unwrap()
            .is_match(unrecorded[0]),
        "{}",
        unrecorded[0]
    );
    assert!(mascc_conformance::scenario::is_ancestor(&sb.main, &tip, "main"), "main has the work");
    // The next mascc command sees the branch in main and records the work as done.
    let again = sb.mascc(&argv![cmd::LAND], sb.wt("a"));
    assert!(again.stderr.contains("no open work"), "{}{}", again.stderr, again.stdout);
    assert_eq!(sb.sql("SELECT status FROM txn", &[])[0]["status"], "committed");
}
