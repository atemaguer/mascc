//! Conformance: the automation settings (automation.boundaries, automation.landing, automation.ready_check,
//! automation.green). What the hook does at green tests, a commit, a finished subagent or task, a turn end; what the
//! background runner (`mascc daemon`, run in the hook's process with MASCC_DAEMON=sync) does with committed work; and
//! `mascc test-status`, which says whether a shell line counts as green tests.

use std::fs;
use std::path::Path;

use mascc_conformance::scenario::{commit_all, land, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n"), ("README.md", "# demo\n")];

/// The background runner runs inside the hook process, before the hook answers.
const SYNC: (&str, &str) = (env::DAEMON, "sync");

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

#[track_caller]
fn assert_match(text: &str, pattern: &str) {
    assert!(re(pattern).is_match(text), "{pattern:?} does not match: {text}");
}

#[track_caller]
fn assert_no_match(text: &str, pattern: &str) {
    assert!(!re(pattern).is_match(text), "{pattern:?} matches: {text}");
}

/// The local policy: policy.json in the state directory, next to the store.
fn local_policy(sb: &Sandbox, extra: Value) {
    let mut o = serde_json::Map::new();
    o.insert("version".into(), json!(1));
    if let Value::Object(x) = extra {
        o.extend(x);
    }
    let f = sb.store_path().parent().unwrap().join("policy.json");
    fs::write(f, to_json(&Value::Object(o))).unwrap();
}

fn events(sb: &Sandbox, kind: &str) -> Vec<Value> {
    sb.sql("SELECT detail_json AS d FROM txn_event WHERE kind = ? ORDER BY id", &[json!(kind)])
        .iter()
        .map(|e| serde_json::from_str(e["d"].as_str().unwrap()).unwrap())
        .collect()
}

fn notes(sb: &Sandbox, kind: &str) -> Vec<Value> {
    sb.sql("SELECT message, delivered_at FROM notification WHERE kind = ? ORDER BY id", &[json!(kind)])
}

fn msg(n: &Value) -> &str {
    n["message"].as_str().unwrap()
}

/// A value as JavaScript's String() gives it.
fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

fn txn_of(sb: &Sandbox, wt: &Path) -> i64 {
    sb.sql("SELECT id FROM txn_workspace WHERE locator = ? ORDER BY id DESC LIMIT 1", &[json!(wt.s())])[0]["id"].as_i64().unwrap()
}

fn post_context(c: &CallResult) -> String {
    c.post.as_ref().map(|p| p.context.clone()).unwrap_or_default()
}

/// A Bash call whose effect `run` is (e.g. a commit).
fn bash(agent: &ClaudeAgent, command: &str, run: impl FnOnce()) -> CallResult {
    agent.bash(command, || {
        run();
        String::new()
    })
}

fn bash0(agent: &ClaudeAgent, command: &str) -> CallResult {
    bash(agent, command, || {})
}

/// A Bash call that failed: PreToolUse, then PostToolUseFailure.
fn failed_bash(sb: &Sandbox, agent: &ClaudeAgent, command: &str) -> String {
    let base = json!({"session_id": agent.session, "transcript_path": agent.transcript.s(), "cwd": agent.cwd.s(),
        "permission_mode": "default", "tool_name": "Bash", "tool_input": {"command": command},
        "tool_use_id": format!("toolu_fail_{}_{}", std::process::id(), command.len())});
    let mut pre = base.clone();
    pre["hook_event_name"] = json!("PreToolUse");
    sb.hook(&pre);
    let mut post = base;
    post["hook_event_name"] = json!("PostToolUseFailure");
    post["error"] = json!("Exit code 1");
    sb.hook(&post).context
}

/// The PostToolUse response of a Bash call that Claude Code moved to the background when it hit its timeout.
fn timed_out() -> Value {
    json!({"stdout": "", "stderr": "", "interrupted": false, "isImage": false, "noOutputExpected": false,
           "backgroundTaskId": "bjtytb4na", "timedOutAfterMs": 600000})
}

fn sb_files() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES))
}

// ---------------------------------------------------------------- describe: mascc test-status

// TS: 'the verdict and its reason; exit 0 green, 1 not green, 2 wrong usage; --json; stdin; Codex responses; the repo policy'
#[test]
fn test_status_the_verdict_and_its_reason_exit_codes_json_stdin_codex_responses_the_repo_policy() {
    let sb = Sandbox::with(RepoOptions::new().no_setup().workspaces(&[]));
    let ts = |args: &[&str], input: Option<&str>| sb.mascc_with(&argv![cmd::TEST_STATUS, args], &sb.main, input, &[]);
    let green = ts(&["npm run build && npm test"], None);
    assert_eq!(green.code, 0);
    assert_eq!(green.stdout, "green: `npm test` is the last command, so its status is the line's\n");
    let not = ts(&["npm test | tail"], None);
    assert_eq!(not.code, 1);
    assert_eq!(not.stdout, "not green: `npm test` is piped into `tail` without pipefail\n");
    let j = ts(&["--json", "npm test || true"], None);
    assert_eq!(j.code, 1);
    assert_eq!(
        stable(&serde_json::from_str(&j.stdout).unwrap()),
        stable(&json!({"line": "npm test || true", "green": false, "reason": "`||` after the test command: the line succeeds even when `npm test` fails"}))
    );
    let stdin = ts(&["--json", "-"], Some("cd x && pytest -q\n"));
    assert_eq!(stdin.code, 0);
    assert_eq!(serde_json::from_str::<Value>(&stdin.stdout).unwrap()["line"], "cd x && pytest -q");
    assert_eq!(ts(&[], None).code, 2);
    assert_eq!(ts(&["npm", "test"], None).code, 2);
    assert_eq!(ts(&["--nope", "npm test"], None).code, 2);
    assert_eq!(ts(&["--help"], None).code, 0);
    let unknown = ts(&["--agent", "codex", "npm test"], None);
    assert_eq!(unknown.code, 1);
    assert_match(&unknown.stdout, "result unknown");
    let codex = |response: &str, line: &str| ts(&["--agent", "codex", "--response", "-", line], Some(response));
    assert_eq!(codex("{\"exit_code\":0}", "npm test").code, 0);
    assert_match(&codex("{\"exit_code\":1}", "npm test").stdout, "Codex reported failure");
    assert_eq!(codex("{\"exit_code\":0}", "npm test; echo done").code, 1);
    assert_eq!(codex("# fail 0\n", "npm test").code, 1);
    assert_eq!(ts(&["--agent", "other", "npm test"], None).code, 2);
    assert_eq!(ts(&["--response", "-", "npm test"], None).code, 2);
    // The repo's policy applies: automation.green replaces the usual test runners.
    sb.write_file(&sb.main, ".mascc/policy.json", &to_json(&json!({"version": 1, "automation": {"green": ["^make ci$"]}})));
    assert_eq!(ts(&["make ci"], None).code, 0);
    let custom = ts(&["npm test"], None);
    assert_eq!(custom.code, 1);
    assert_match(&custom.stdout, r#"no test command \(automation\.green: \["\^make ci\$"\]\)"#);
    sb.write_file(&sb.main, ".mascc/policy.json", "{");
    assert_eq!(ts(&["npm test"], None).code, 2, "a policy that does not parse");
}

// TS: 'a green verdict says why, in a short sentence'
#[test]
fn test_status_a_green_verdict_says_why_in_a_short_sentence() {
    let sb = Sandbox::with(RepoOptions::new().no_setup().workspaces(&[]));
    let verdict = |line: &str| sb.json_codes(&argv![cmd::TEST_STATUS, line], &sb.main, &[0, 1]);
    let cases: &[(&str, bool, &str)] = &[
        ("npm run build && npm test", true, "`npm test` is the last command, so its status is the line's"),
        ("set -o pipefail; npm test | tail", true, "`npm test` is in a pipeline after `set -o pipefail`, so the pipeline fails when it fails"),
        ("node --test x.js | tail -20", false, "`node --test x.js` is piped into `tail -20` without pipefail"),
        ("npm test; echo done", false, "`echo done` runs after `npm test`, so the line's status is not the tests'"),
        ("npm test || true", false, "`||` after the test command: the line succeeds even when `npm test` fails"),
        ("npm run lint || npm test", false, "`npm test` runs after `||`, so the line can succeed without it"),
        ("npm test &", false, "`npm test` runs in the background (`&`)"),
        ("bash -lc 'npm test | tail'", false, "in `bash -lc`: `npm test` is piped into `tail` without pipefail"),
        ("if npm test; then echo ok; fi", false, "`if` makes a compound or negated command, and mascc doesn't judge those"),
        ("npm test &&", false, "the line ends with `&&`"),
        ("npm test -- --grep 'unterminated", false, "the line doesn't parse"),
        ("npm install", false, "no test command (automation.green: default)"),
        ("echo \"npm test | tail\"", false, "`echo` runs, `npm test` is only an argument"),
        ("git commit -m \"fix npm test flake\"", false, "`git` runs, `npm test` is only an argument"),
        ("cd x && npx vitest run", true, "`npx vitest run` is the last command, so its status is the line's"),
    ];
    for (line, green, reason) in cases {
        assert_eq!(stable(&verdict(line)), stable(&json!({"line": line, "green": green, "reason": reason})), "{line}");
    }
    sb.write_file(&sb.main, ".mascc/policy.json", &to_json(&json!({"version": 1, "landing": {"checks": ["./run-tests.sh"]}})));
    assert_eq!(verdict("ls")["reason"], "no test command (automation.green: default, plus landing.checks)");
    assert_eq!(verdict("echo ./run-tests.sh")["reason"], "`echo` runs, `./run-tests.sh` is only an argument");
    sb.write_file(
        &sb.main,
        ".mascc/policy.json",
        &to_json(&json!({"version": 1, "landing": {"checks": ["./run-tests.sh"]}, "automation": {"green": ["^make ci$"]}})),
    );
    assert_eq!(
        stable(&verdict("npm test")),
        stable(&json!({"line": "npm test", "green": false, "reason": "no test command (automation.green: [\"^make ci$\"])"}))
    );
}

// ---------------------------------------------------------------- describe: automation.boundaries

// TS: 'assisted (default): green tests after writes ask the agent to commit, once per batch of writes; nothing changes a branch'
#[test]
fn boundaries_assisted_green_tests_after_writes_ask_to_commit_once_per_batch_nothing_changes_a_branch() {
    let sb = sb_files();
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a);
    let head = git(&a, &["rev-parse", "HEAD"]);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    let t1 = post_context(&bash0(&s, "npm test"));
    assert_match(&t1, r"Checkpoint: `npm test` passed\. This is a good point to commit");
    assert_match(&t1, "mascc lands committed work into main when your session ends, if it passes the landing check");
    assert_eq!(post_context(&bash0(&s, "npm test")), "", "no new writes: no new note");
    assert_eq!(git(&a, &["rev-parse", "HEAD"]), head, "assisted never commits");
    assert_eq!(git(&a, &["status", "--porcelain"]), "M src/app.py");
    s.edit("src/app.py", "RATE = 4", "RATE = 5");
    assert_eq!(failed_bash(&sb, &s, "npm test"), "", "failing tests are no green point");
    assert_match(&post_context(&bash0(&s, "pytest")), r"Checkpoint: `pytest` passed\. This is a good point to commit");
    let ev: Vec<Value> = events(&sb, "boundary").iter().map(|e| json!([e["reason"], e["command"]])).collect();
    assert_eq!(stable(&json!(ev)), stable(&json!([["green", "npm test"], ["green", "pytest"]])));
}

// TS: 'assisted: a test command that is still running in the background is no green point'
#[test]
fn boundaries_assisted_a_test_command_still_running_in_the_background_is_no_green_point() {
    let sb = sb_files();
    let s = ClaudeAgent::new(&sb, "s", sb.wt("a"));
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    assert_eq!(post_context(&s.call("Bash", json!({"command": "npm test"}), timed_out)), "", "moved to the background at its timeout: no result yet");
    let started = s.call("Bash", json!({"command": "npm test", "run_in_background": true}), || {
        json!({"stdout": "", "stderr": "", "interrupted": false, "isImage": false, "backgroundTaskId": "b2"})
    });
    assert_eq!(post_context(&started), "", "started in the background: no result yet");
    assert_eq!(post_context(&bash0(&s, "npm test | tail -20")), "", "piped: the status is tail's, not the tests'");
    assert!(events(&sb, "boundary").is_empty());
    assert_match(&post_context(&bash0(&s, "npm test")), "Checkpoint: `npm test` passed");
}

// TS: 'manual: green tests are no boundary'
#[test]
fn boundaries_manual_green_tests_are_no_boundary() {
    let sb = sb_files();
    local_policy(&sb, json!({"automation": {"boundaries": "manual"}}));
    let s = ClaudeAgent::new(&sb, "s", sb.wt("a"));
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    assert_eq!(post_context(&bash0(&s, "npm test")), "");
    assert!(events(&sb, "boundary").is_empty());
}

// TS: 'a finished subagent with writes is a boundary (assisted); its note arrives with the next call'
#[test]
fn boundaries_a_finished_subagent_with_writes_is_a_boundary_its_note_arrives_with_the_next_call() {
    let sb = sb_files();
    let a = sb.wt("a");
    ClaudeAgent::new(&sb, "s", &a).agent_id("sub1").edit("src/app.py", "RATE = 3", "RATE = 4");
    let s = ClaudeAgent::new(&sb, "s", &a);
    s.event("SubagentStop", json!({"agent_id": "sub1", "agent_type": "Explore"}));
    let next = s.read("README.md");
    assert_match(&next.pre.context, r"Checkpoint: subagent `Explore` finished\. This is a good point to commit");
    let ev = &events(&sb, "boundary")[0];
    assert_eq!(stable(&json!([ev["reason"], ev["agent"]])), stable(&json!(["subagent", "Explore"])));
}

// A subagent that worked in a worktree of its own and committed there: its SubagentStop, whether Claude Code sends it
// from the parent's workspace or from the subagent's, asks the parent to commit nothing, though the parent's workspace
// has uncommitted changes of its own. A subagent that left its changes uncommitted in the parent's workspace: it does.
#[test]
fn boundaries_a_finished_subagent_is_a_checkpoint_only_for_its_uncommitted_changes_in_the_parents_workspace() {
    let sb = sb_files();
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    let s = ClaudeAgent::new(&sb, "s", &a);
    s.edit("README.md", "# demo", "# demo, by the parent");
    let sub = ClaudeAgent::new(&sb, "s", &b).agent_id("sub1");
    sub.edit("src/app.py", "RATE = 3", "RATE = 4");
    sub.commit("set the rate");
    for cwd in [&a, &b] {
        ClaudeAgent::new(&sb, "s", cwd).event("SubagentStop", json!({"agent_id": "sub1", "agent_type": "Explore"}));
        assert_no_match(&s.read("README.md").pre.context, "Checkpoint: subagent");
    }
    // A subagent that wrote nothing at all, in the parent's workspace where only the parent's changes are uncommitted.
    s.event("SubagentStop", json!({"agent_id": "sub2", "agent_type": "Plan"}));
    assert_no_match(&s.read("README.md").pre.context, "Checkpoint: subagent");
    assert!(notes(&sb, "checkpoint").iter().all(|n| !msg(n).contains("subagent")), "{:?}", notes(&sb, "checkpoint"));
    assert!(events(&sb, "boundary").iter().all(|e| e["reason"] != "subagent"), "{:?}", events(&sb, "boundary"));

    // A subagent in the parent's workspace whose change is still uncommitted there.
    ClaudeAgent::new(&sb, "s", &a).agent_id("sub3").edit("src/app.py", "RATE = 3", "RATE = 5");
    s.event("SubagentStop", json!({"agent_id": "sub3", "agent_type": "general-purpose"}));
    assert_match(&s.read("README.md").pre.context, r"Checkpoint: subagent `general-purpose` finished\. This is a good point to commit");

    // One that changed a file here and changed it back: nothing of its own to commit.
    let sub4 = ClaudeAgent::new(&sb, "s", &a).agent_id("sub4");
    sub4.write("notes.txt", "draft\n");
    sub4.bash("rm notes.txt", || {
        fs::remove_file(a.join("notes.txt")).unwrap();
        String::new()
    });
    s.event("SubagentStop", json!({"agent_id": "sub4", "agent_type": "Scratch"}));
    assert_no_match(&s.read("README.md").pre.context, "Checkpoint: subagent");
}

// TS: 'the note and the boundary event name the trigger: a long command shortened, a subagent by id, a task, a commit; log and status show it'
#[test]
fn boundaries_the_note_and_the_boundary_event_name_the_trigger_log_and_status_show_it() {
    let sb = sb_files();
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a);
    let tests: Vec<String> = (0..12).map(|i| format!("dist/test/t{i}.test.js")).collect();
    let long = format!("npm run build && node --no-warnings --test {}", tests.join(" "));
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    let m = post_context(&bash0(&s, &long));
    let cmd_shown = re(r"Checkpoint: `([^`]+)` passed\.").captures(&m).map(|c| c[1].to_string());
    let ok = cmd_shown.as_ref().is_some_and(|c| {
        c.chars().count() == 80 && c.ends_with('…') && long.starts_with(c.strip_suffix('…').unwrap())
    });
    assert!(ok, "{m}");
    let cmd_shown = cmd_shown.unwrap();

    // A subagent without agent_type: its id. A finished task: its subject.
    ClaudeAgent::new(&sb, "s", &a).agent_id("sub7").edit("src/app.py", "RATE = 4", "RATE = 5");
    s.event("SubagentStop", json!({"agent_id": "sub7"}));
    assert_match(&s.read("README.md").pre.context, r"Checkpoint: subagent `sub7` finished\.");
    s.edit("src/app.py", "RATE = 5", "RATE = 6");
    s.event("TaskCompleted", json!({"task_id": "t3", "task_subject": "Fix the rate"}));
    assert_match(&s.read("README.md").pre.context, r#"Checkpoint: task "Fix the rate" was completed\."#);

    bash(&s, "git commit -am \"set the rate\"", || {
        commit_all(&a, "set the rate");
    });
    let ev = events(&sb, "boundary");
    let reasons: Vec<&str> = ev.iter().map(|e| e["reason"].as_str().unwrap()).collect();
    assert_eq!(reasons, ["green", "subagent", "task", "commit"]);
    assert_eq!(ev[0]["command"], json!(cmd_shown));
    assert_eq!(ev[1]["agent"], "sub7");
    assert_eq!(ev[2]["task"], "Fix the rate");
    assert_eq!(
        stable(&ev[3]["commit"]),
        stable(&json!({"id": git(&a, &["rev-parse", "--short=7", "HEAD"]), "subject": "set the rate"}))
    );

    // log and status show the trigger.
    let tl = sb.mascc(cmd::LOG, &a).stdout;
    for p in [
        r"boundary\s+`npm run build && node",
        r"boundary\s+subagent `sub7` finished",
        r#"boundary\s+task "Fix the rate" was completed"#,
        r#"boundary\s+you committed [0-9a-f]{7} "set the rate""#,
    ] {
        assert_match(&tl, p);
    }
    assert!(tl.find("subagent `sub7`").unwrap() < tl.find("task \"Fix").unwrap(), "in time order");
    assert_no_match(&sb.mascc(&argv![cmd::LOG, "--tool", "Edit"], &a).stdout, "boundary");
    let st = sb.json(cmd::STATUS, &a);
    let hex = re("[0-9a-f]{7}");
    let got: Vec<Value> = st["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| match &t["boundary"] {
            Value::Null => Value::Null,
            b => json!([b["reason"], hex.replace(b["trigger"].as_str().unwrap(), "X")]),
        })
        .collect();
    assert_eq!(stable(&json!(got)), stable(&json!([["commit", "you committed X \"set the rate\""]])));
    assert_match(
        &sb.mascc(&argv![cmd::STATUS, "--verbose"], &a).stdout,
        r#"txn #\d+\s+a\s+.*last boundary: you committed [0-9a-f]{7} "set the rate""#,
    );
}

// TS: 'autonomous: at a turn end mascc commits the work itself, with a Mascc-Checkpoint trailer'
#[test]
fn boundaries_autonomous_at_a_turn_end_mascc_commits_the_work_itself_with_a_trailer() {
    let sb = sb_files();
    local_policy(&sb, json!({"automation": {"boundaries": "autonomous"}}));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    fs::write(a.join("notes.txt"), "new file\n").unwrap();
    s.stop();
    assert_eq!(git(&a, &["status", "--porcelain"]), "", "everything committed, new files too");
    assert_eq!(git(&a, &["log", "-1", "--format=%s"]), "mascc checkpoint: turn ended");
    assert_match(&git(&a, &["log", "-1", "--format=%b"]), r"(?m)^Mascc-Checkpoint: turn$");
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), git(&sb.main, &["rev-parse", "a~1"]), "main untouched (landing is manual)");
    let n = notes(&sb, "checkpoint");
    assert_eq!(n.len(), 1);
    assert_match(msg(&n[0]), r"mascc committed your changes as [0-9a-f]{7} \(automation\.boundaries is autonomous\)");
    s.stop();
    assert_eq!(git(&a, &["rev-list", "--count", "main..a"]), "1", "a turn end with nothing new commits nothing");
}

// TS: 'never on the integration branch itself: no commit, no note'
#[test]
fn boundaries_never_on_the_integration_branch_itself_no_commit_no_note() {
    let sb = sb_files();
    local_policy(&sb, json!({"automation": {"boundaries": "autonomous", "landing": "auto"}}));
    let head = git(&sb.main, &["rev-parse", "HEAD"]);
    let s = ClaudeAgent::new(&sb, "s", &sb.main).env(SYNC.0, SYNC.1);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    s.stop();
    assert_eq!(git(&sb.main, &["rev-parse", "HEAD"]), head);
    assert!(notes(&sb, "checkpoint").is_empty());
}

// ---------------------------------------------------------------- describe: mascc daemon

// TS: 'wrong usage exits 2: an unknown option, no --txn'
#[test]
fn daemon_wrong_usage_exits_2_an_unknown_option_no_txn() {
    let sb = sb_files();
    let bogus = sb.mascc(&argv![cmd::DAEMON, "--txn", "1", "--bogus"], &sb.main);
    assert_eq!(bogus.code, 2);
    assert_match(&bogus.stderr, "^mascc daemon: Unknown option '--bogus'");
    let none = sb.mascc(cmd::DAEMON, &sb.main);
    assert_eq!(none.code, 2);
    assert_match(&none.stderr, "^mascc daemon: --txn <id> is required");
}

// TS: 'one runner per work: a second one exits 0, and with --json says who holds it (spec/gaps.md U22); a dead holder is taken over'
#[test]
fn daemon_one_runner_per_work_a_second_one_exits_0_says_who_holds_it_a_dead_holder_is_taken_over() {
    let sb = sb_files();
    let dir = Path::new(sb.mascc(&argv![cmd::STORE_PATH, "--dir"], &sb.main).stdout.trim()).join("auto");
    fs::create_dir_all(&dir).unwrap();
    let lock = dir.join("txn-7.lock");
    let pid = std::process::id();
    fs::write(&lock, pid.to_string()).unwrap(); // a live process holds it
    let busy = sb.mascc(&argv![cmd::DAEMON, "--txn", "7", "--json"], &sb.main);
    assert_eq!(busy.code, 0, "{}", busy.stderr);
    assert_eq!(stable(&serde_json::from_str(&busy.stdout).unwrap()), stable(&json!([{"action": "busy", "pid": pid}])));
    assert_eq!(fs::read_to_string(&lock).unwrap(), pid.to_string(), "the holder keeps its lock");
    assert_eq!(sb.mascc(&argv![cmd::DAEMON, "--txn", "7"], &sb.main).stdout, "", "without --json: nothing");
    fs::write(&lock, "999999999").unwrap(); // a dead runner's lock
    let run = sb.json(&argv![cmd::DAEMON, "--txn", "7"], &sb.main);
    assert_eq!(stable(&run), stable(&json!([{"action": "skipped", "reason": "this work is not open"}])));
    assert!(!lock.exists(), "released when done");
}

// ---------------------------------------------------------------- describe: automation.landing and automation.ready_check

// TS: 'on-done (default): a commit mid-session starts a readiness probe that lands nothing and records no landing'
#[test]
fn landing_on_done_a_commit_mid_session_starts_a_readiness_probe_that_lands_nothing() {
    let sb = sb_files();
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    let main0 = git(&sb.main, &["rev-parse", "main"]);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    bash(&s, "git commit -am \"rate 4\"", || {
        commit_all(&a, "rate 4");
    });
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main0, "nothing lands before the session ends");
    let ready = events(&sb, "ready");
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0]["result"], land::WOULD_LAND);
    assert_eq!(ready[0]["tip"], json!(git(&a, &["rev-parse", "HEAD"])));
    assert_eq!(sb.sql("SELECT * FROM commit_rec", &[]).len(), 0, "a probe leaves no trace in the landing history");
    let next = s.read("README.md");
    assert_match(
        &next.pre.context,
        r"Ready to land into main \(checks not run; `mascc land` runs them\): your commits on a up to [0-9a-f]{7} pass validation and merge cleanly onto main\. mascc lands them when your session ends \(automation\.landing is on-done\), or run `mascc land`",
    );
    let st = sb.json(cmd::STATUS, &a);
    assert_eq!(stable(&st["automation"]), stable(&json!({"boundaries": "assisted", "landing": "on-done", "ready_check": "validate"})));
    assert_eq!(st["transactions"][0]["branch"], "a");
    assert_eq!(st["transactions"][0]["last"]["result"], land::WOULD_LAND);
    assert_eq!(st["transactions"][0]["last"]["checksSkipped"], true);
    assert_match(
        &sb.mascc(&argv![cmd::STATUS, "--verbose"], &a).stdout,
        r"txn #\d+\s+a\s+at [0-9a-f]{7}\s+ready to land into main \(checks not run\)",
    );
    // The same commits against the same target aren't probed twice.
    let again = sb.json(&argv![cmd::DAEMON, "--txn", txn_of(&sb, &a).to_string()], &a);
    assert_eq!(again[0]["reason"], "already checked");
    assert_eq!(events(&sb, "ready").len(), 1);
}

// TS: 'a full readiness probe uses the target policy after the old branch policy was deleted there'
#[test]
fn landing_a_full_readiness_probe_uses_the_target_policy_after_the_old_branch_policy_was_deleted_there() {
    let sb = Sandbox::with(
        RepoOptions::new().files(FILES).policy(json!({"version": 1, "landing": {"setup": ["exit 97"], "checks": ["exit 98"]}})),
    );
    git(&sb.main, &["rm", "-q", ".mascc/policy.json"]);
    commit_all(&sb.main, "remove policy");
    local_policy(&sb, json!({"automation": {"ready_check": "full"}}));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    bash(&s, "git commit -am x", || {
        commit_all(&a, "rate 4");
    });
    assert_eq!(events(&sb, "ready").last().unwrap()["result"], land::WOULD_LAND);
    assert_eq!(sb.sql("SELECT * FROM commit_rec", &[]).len(), 0);
}

// TS: 'manual, ready_check validate (default): the probe runs no setup or checks; a real landing does'
#[test]
fn landing_manual_ready_check_validate_the_probe_runs_no_setup_or_checks_a_real_landing_does() {
    let sb = sb_files();
    // The checks would fail; setup leaves a mark if it runs.
    let mark = sb.base.join("setup-ran");
    local_policy(&sb, json!({"landing": {"setup": [format!("touch '{}'", mark.s())], "checks": ["false"]}}));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    bash(&s, "git commit -am x", || {
        commit_all(&a, "rate 4");
    });
    let ready = events(&sb, "ready");
    assert_eq!(ready[0]["result"], land::WOULD_LAND);
    assert_eq!(ready[0]["checksSkipped"], true);
    assert!(!mark.exists(), "setup did not run");
    let landing = notes(&sb, "landing");
    assert_match(msg(&landing[0]), r"^Ready to land into main \(checks not run; `mascc land` runs them\)");
    assert_no_match(msg(&landing[0]), "the checks against");
    let out = sb.mascc(&argv![cmd::LAND, "--json"], &a);
    assert_eq!(out.code, land::exit::REJECTED);
    assert_match(&out.stdout, "check failed: false");
    assert!(mark.exists(), "mascc land runs setup");
}

// TS: 'manual, ready_check validate: a probe whose merge conflicts is not ready'
#[test]
fn landing_manual_ready_check_validate_a_probe_whose_merge_conflicts_is_not_ready() {
    let sb = sb_files();
    let a = sb.wt("a");
    let b = sb.wt("b");
    ClaudeAgent::new(&sb, "t", &b).edit("src/app.py", "RATE = 3", "RATE = 5");
    commit_all(&b, "rate 5");
    assert_eq!(land(&sb, &b, NO_ARGS).result, land::LANDED);
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    bash(&s, "git commit -am x", || {
        commit_all(&a, "rate 4");
    });
    // Validation: the landing check sends the finding itself.
    let last = events(&sb, "ready").last().unwrap().clone();
    assert_eq!(last["result"], land::REJECTED);
    assert_match(&text(&last["reason"]), r#"1 blocking finding \(rules at "error"\)"#);
    assert_match(msg(&notes(&sb, "ww")[0]), "overlapping your change to L1");
    // No validation: the merge itself conflicts.
    local_policy(&sb, json!({"landing": {"validate": false, "scope": "whole"}}));
    s.edit("README.md", "# demo", "# demo 2");
    bash(&s, "git commit -am y", || {
        commit_all(&a, "readme");
    });
    assert_eq!(events(&sb, "ready").last().unwrap()["result"], land::REJECTED);
    assert_match(msg(notes(&sb, "landing").last().unwrap()), r"^Not ready to land into main: textual conflict with main in src/app\.py");
}

// TS: 'manual: a probe that would be rejected tells the agent, and counts as no rejection'
#[test]
fn landing_manual_a_probe_that_would_be_rejected_tells_the_agent_and_counts_as_no_rejection() {
    let sb = sb_files();
    local_policy(&sb, json!({"automation": {"ready_check": "full"}, "landing": {"checks": ["grep -q \"RATE = 4\" src/app.py && false"]}}));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    bash(&s, "git commit -am x", || {
        commit_all(&a, "rate 4");
    });
    let ready = events(&sb, "ready");
    assert_eq!(ready[0]["result"], land::REJECTED);
    assert_match(&text(&ready[0]["reason"]), "check failed");
    assert_eq!(sb.sql("SELECT * FROM commit_rec", &[]).len(), 0);
    assert_match(msg(&notes(&sb, "landing")[0]), "Not ready to land into main: check failed");
}

/// TS: `${automatic ? 'auto landing' : 'readiness probe'} ignores untracked local hooks at a commit boundary`
fn ignores_untracked_local_hooks(automatic: bool) {
    let sb = sb_files();
    local_policy(&sb, json!({"automation": {"landing": if automatic { "auto" } else { "manual" }}}));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    bash(&s, "git commit -am x", || {
        commit_all(&a, "rate 4");
        for rel in [".claude/settings.local.json", ".codex/hooks.json"] {
            sb.write_file(&a, rel, "{}\n");
        }
    });
    let ev = events(&sb, if automatic { "auto" } else { "ready" });
    assert_eq!(ev.last().unwrap()["result"], if automatic { land::LANDED } else { land::WOULD_LAND });
    assert_eq!(notes(&sb, "checkpoint").len(), 0, "local hooks do not prompt another checkpoint");
}

// TS: 'readiness probe ignores untracked local hooks at a commit boundary'
#[test]
fn landing_readiness_probe_ignores_untracked_local_hooks_at_a_commit_boundary() {
    ignores_untracked_local_hooks(false);
}

// TS: 'auto landing ignores untracked local hooks at a commit boundary'
#[test]
fn landing_auto_landing_ignores_untracked_local_hooks_at_a_commit_boundary() {
    ignores_untracked_local_hooks(true);
}

// TS: 'auto: a commit lands into the integration branch in the background, logged like any landing'
#[test]
fn landing_auto_a_commit_lands_into_the_integration_branch_in_the_background_logged_like_any_landing() {
    let sb = sb_files();
    local_policy(&sb, json!({"automation": {"landing": "auto"}}));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    bash(&s, "git commit -am \"rate 4\"", || {
        commit_all(&a, "rate 4");
    });
    assert_eq!(git(&sb.main, &["merge-base", "--is-ancestor", "a", "main"]), "", "landed");
    assert!(sb.read_file(&sb.main, "src/app.py").contains("RATE = 4"), "into the checked-out main too");
    let results: Vec<Value> = sb.sql("SELECT result FROM commit_rec", &[]).iter().map(|x| x["result"].clone()).collect();
    assert_eq!(results, vec![json!(land::LANDED)]);
    assert_eq!(events(&sb, "auto")[0]["result"], land::LANDED);
    assert_match(msg(&notes(&sb, "landing")[0]), "mascc landed your commits on a into main");
}

// TS: 'autonomous + auto: edit, green tests, and the work is committed and landed without the agent doing either'
#[test]
fn landing_autonomous_and_auto_edit_green_tests_and_the_work_is_committed_and_landed() {
    let sb = sb_files();
    local_policy(&sb, json!({"automation": {"boundaries": "autonomous", "landing": "auto"}}));
    let a = sb.wt("a");
    let s = ClaudeAgent::new(&sb, "s", &a).env(SYNC.0, SYNC.1);
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    assert_match(&post_context(&bash0(&s, "pytest")), "so mascc committed your changes as [0-9a-f]{7}");
    assert_eq!(git(&sb.main, &["log", "-1", "--format=%s", "main"]), format!("mascc: land a (txn #{})", txn_of(&sb, &a)));
    assert_eq!(git(&sb.main, &["log", "-1", "--format=%s", "main^2"]), "mascc checkpoint: the tests passed");
}

// TS: 'auto: uncommitted work is never landed'
#[test]
fn landing_auto_uncommitted_work_is_never_landed() {
    let sb = sb_files();
    local_policy(&sb, json!({"automation": {"landing": "auto"}}));
    let a = sb.wt("a");
    let main0 = git(&sb.main, &["rev-parse", "main"]);
    let s = ClaudeAgent::new(&sb, "s", &a); // the background runner off
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    bash(&s, "git commit -am x", || {
        commit_all(&a, "x");
    });
    fs::write(a.join("README.md"), "# more\n").unwrap();
    let out = sb.json(&argv![cmd::DAEMON, "--txn", txn_of(&sb, &a).to_string()], &a);
    let got: Vec<Value> = out.as_array().unwrap().iter().map(|o| json!([o["action"], o["reason"]])).collect();
    assert_eq!(stable(&json!(got)), stable(&json!([["skipped", "uncommitted changes"]])));
    assert_eq!(git(&sb.main, &["rev-parse", "main"]), main0);
}
