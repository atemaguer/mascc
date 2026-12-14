//! Conformance: which shell lines count as a passing test run (a green point), through `mascc test-status --json`
//! (the line, the repo policy, Codex's response) and through hook events (Claude Code's and Codex's responses: finished,
//! failed, backgrounded, interrupted; Codex's argv commands). automation.rs has the verdicts' wording and what the
//! hook does at a green point.
//!
//! Each test has its own sandbox (the tests run on threads).

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[("src/app.py", "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n"), ("README.md", "# demo\n")];

/// A complete node:test TAP footer (passing), and a failing run, as Codex 0.163.0 sends them (stdout alone).
const FAILED: &str = "TAP version 13\nnot ok 1 - intentional failure\n# tests 1\n# pass 0\n# fail 1\n";
const PASSED: &str = "TAP version 13\nok 1 - intentional pass\n# tests 1\n# suites 0\n# pass 1\n# fail 0\n# cancelled 0\n# skipped 0\n# todo 0\n# duration_ms 12.5\n";

const CHECKPOINT: &str = r"Checkpoint: `[^`]+` passed";

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

fn post_context(c: &CallResult) -> String {
    c.post.as_ref().map(|p| p.context.clone()).unwrap_or_default()
}

/// The shared sandbox of "test-status, the shell line": no setup, no workspaces.
struct Lines {
    sb: Sandbox,
}

impl Lines {
    fn new() -> Lines {
        Lines { sb: Sandbox::with(RepoOptions::new().no_setup().workspaces(&[])) }
    }

    fn policy(&self, p: Option<Value>) {
        let mut o = serde_json::Map::new();
        o.insert("version".into(), json!(1));
        if let Some(Value::Object(x)) = p {
            o.extend(x);
        }
        self.sb.write_file(&self.sb.main, ".mascc/policy.json", &to_json(&Value::Object(o)));
    }

    /// The verdict of `test-status --json <line>`; its exit code agrees with it (0 green, 1 not).
    #[track_caller]
    fn green(&self, line: &str, opts: &[&str]) -> bool {
        let r = self.sb.mascc(&argv![cmd::TEST_STATUS, "--json", opts, line], &self.sb.main);
        assert!(r.code == 0 || r.code == 1, "{line}: exit {} {}", r.code, r.stderr);
        let v: Value = serde_json::from_str(&r.stdout).unwrap();
        assert_eq!(v["line"], line);
        assert_eq!(v["green"], json!(r.code == 0), "{line}");
        v["green"].as_bool().unwrap()
    }

    fn g(&self, line: &str) -> bool {
        self.green(line, &[])
    }

    #[track_caller]
    fn all_green(&self, lines: &[&str]) {
        for l in lines {
            assert!(self.g(l), "{l}");
        }
    }

    #[track_caller]
    fn none_green(&self, lines: &[&str]) {
        for l in lines {
            assert!(!self.g(l), "{l}");
        }
    }
}

// ---------------------------------------------------------------- describe: test-status, the shell line

// TS: 'test runners, landing.checks, automation.green (which replaces the defaults)'
#[test]
fn test_status_test_runners_landing_checks_automation_green_which_replaces_the_defaults() {
    let t = Lines::new();
    t.policy(None);
    t.all_green(&["npm test", "pnpm run test -- --watch=false", "pytest -q tests/", "python3 -m pytest", "cargo test", "go test ./...", "make check", "node --no-warnings --test dist/"]);
    t.none_green(&["npm install", "git status", "cat test.py", "ls tests"]);
    t.policy(Some(json!({"landing": {"checks": ["python3 run_tests.py"]}})));
    assert!(t.g("cd x && python3 run_tests.py"));
    t.policy(Some(json!({"landing": {"checks": ["python3 run_tests.py"]}, "automation": {"green": ["^make ci$"]}})));
    assert!(t.g("make ci"));
    assert!(!t.g("npm test"), "automation.green replaces the defaults");
    t.policy(None);
}

// TS: 'a test command counts only when it is the command being run, not quoted text or an argument'
#[test]
fn test_status_a_test_command_counts_only_when_it_is_the_command_being_run_not_quoted_text_or_an_argument() {
    let t = Lines::new();
    t.policy(None);
    t.all_green(&["npm test", "npx vitest run", "cd x && pytest -q", "bash -c 'cargo test'", "env CI=1 go test ./...", "pnpm exec jest", "npm run test", "time npx -y vitest", ".venv/bin/pytest -q", "./gradlew build test"]);
    t.none_green(&[
        "echo \"npm test | tail\"",
        "git commit -m \"fix npm test flake\"",
        "grep -rn \"pytest\" src/",
        "python3 - <<'PY'\nimport subprocess\nsubprocess.run(\"npm test\", shell=True)\nPY",
        "echo $(npm test)",
        "cat npm test",
        "rg \"cargo test\" && echo ok",
    ]);
    t.policy(Some(json!({"landing": {"checks": ["./run-tests.sh"]}})));
    assert!(t.g("cd x && ./run-tests.sh --fast"));
    assert!(!t.g("echo ./run-tests.sh"), "a gate check counts only as the command, too");
    t.policy(Some(json!({"automation": {"green": [r"make ci\b"]}})));
    assert!(t.g("cd x && make ci"), "automation.green: matched from the first word of each command");
    assert!(!t.g("echo make ci"));
    t.policy(None);
}

// TS: "a line is green only when its exit status is the test command's: pipes, chains, heredocs, quotes"
#[test]
fn test_status_a_line_is_green_only_when_its_exit_status_is_the_test_commands_pipes_chains_heredocs_quotes() {
    let t = Lines::new();
    t.policy(None);
    t.all_green(&[
        "npm test",
        "npm run build && npm test",
        "cd x && npm run build && node --no-warnings --test dist/test/x.test.js",
        "npm run build; npm test",
        "npm run build\nnpm test",
        "cd x && npm test 2>&1",
        "npm test &> out.log",
        "false || true && npm test",
        "set -o pipefail; npm test | tail -20",
        "set -euo pipefail && cd x && npm test 2>&1 | tee log | grep -v noise",
        "setopt pipefail; npm test | tail",
        "(cd x && npm test)",
        "bash -lc 'cd x && npm test'",
        "CI=1 npm test",
        "npm test # | tail",
        "sleep 1 & npm test",
        "npm test -- --grep 'a | b; c'",
        "npm test -- --grep \"a || b\"",
        "cat > notes.txt <<'EOF'\nnpm test | tail\nnpm test || true\nEOF\nnpm run build && npm test",
        "cat <<-EOF > x\n\tfoo; bar | baz\n\tEOF\nnpm test",
        "[[ -d dist ]] && npm test",
    ]);
    t.none_green(&[
        "node --test dist/test/x.test.js | tail -20",
        "npm test; echo done",
        "npm test && echo ok",
        "npm test || true",
        "npm run lint || npm test",
        "cd x && npm test 2>&1 | grep -v noise",
        "cat > f <<'EOF'\nhello\nEOF\nnpm run build && npm test | tail",
        "npm test | tail -20; set -o pipefail",
        "set -o pipefail; set +o pipefail; npm test | tail",
        "(set -o pipefail); npm test | tail",
        "npm test &",
        "(npm test || true)",
        "bash -lc 'npm test | tail'",
        "echo $(npm test)",
        "x=`npm test`; echo ok",
        "! npm test",
        "if npm test; then echo ok; fi",
        "for d in a b; do npm test; done",
        "{ npm test; } | tail",
        "npm test &&",
        "npm test -- --grep 'unterminated",
        "cat <<EOF\nnpm test\n",
        "cat > run.sh <<'EOF'\nnpm test\nEOF",
        "npm install",
    ]);
    // An empty line: not green (given on stdin, since an empty argument is no line).
    let empty = t.sb.mascc_with(&argv![cmd::TEST_STATUS, "--json", "-"], &t.sb.main, Some("\n"), &[]);
    assert_eq!(empty.code, 1, "{}", empty.stderr);
    assert_eq!(serde_json::from_str::<Value>(&empty.stdout).unwrap()["green"], false);
    t.policy(Some(json!({"landing": {"checks": ["npm run build && ./run-tests.sh"]}})));
    assert!(t.g("npm run build && ./run-tests.sh"), "a gate check: its last command decides");
    assert!(!t.g("npm run build && ./run-tests.sh | tail"));
    t.policy(None);
}

// TS: 'Codex: an explicit status, or a complete summary from one isolated command'
#[test]
fn test_status_codex_an_explicit_status_or_a_complete_summary_from_one_isolated_command() {
    let t = Lines::new();
    t.policy(None);
    // `test-status --agent codex --response -`, the response on stdin (JSON, or raw stdout); None: no --response.
    let codex = |response: Option<&str>, line: &str| -> bool {
        match response {
            None => t.green(line, &["--agent", "codex"]),
            Some(response) => {
                let r = t.sb.mascc_with(
                    &argv![cmd::TEST_STATUS, "--json", "--agent", "codex", "--response", "-", line],
                    &t.sb.main,
                    Some(response),
                    &[],
                );
                assert!(r.code == 0 || r.code == 1, "{line} {response}: exit {} {}", r.code, r.stderr);
                serde_json::from_str::<Value>(&r.stdout).unwrap()["green"].as_bool().unwrap()
            }
        }
    };
    let c = |response: &str| codex(Some(response), "npm test");
    let j = |v: Value| to_json(&v);
    // Real 0.163.0 responses: separate `node --test` calls exited 1 and 0, but neither payload had the exit status.
    let failed_exit0 = format!("{FAILED}Exit code: 0\n");
    let not_green: Vec<Option<String>> = vec![
        Some(FAILED.into()),
        Some(failed_exit0),
        Some(String::new()),
        None,
        Some(j(json!(null))),
        Some(j(json!(0))),
        Some(j(json!(true))),
        Some(j(json!({}))),
        Some(j(json!([]))),
        Some(j(json!({"output": {"exit_code": 0}}))),
        Some("Exit code: 0oops".into()),
        Some("Exit code: 0.5".into()),
    ];
    for response in &not_green {
        assert!(!codex(response.as_deref(), "npm test"), "{response:?}");
    }
    for key in ["exit_code", "exitCode", "returnCode", "code"] {
        assert!(c(&j(json!({key: 0}))), "{key}");
        for value in [json!(1), json!(-1), json!(null), json!("0"), json!(false)] {
            assert!(!c(&j(json!({key: value}))), "{key}: {value}");
        }
    }
    assert!(!c(&j(json!({"exit_code": 0, "code": 1}))), "a conflicting failure wins");
    assert!(c("Exit code: 0\nWall time: 0 seconds\nOutput:\nok 1\n"));
    assert!(!c("Exit code: 1\nWall time: 0 seconds\nOutput:\nnot ok 1\n"));
    for r in [
        json!({"exit_code": 0, "interrupted": true}),
        json!({"exit_code": 0, "is_error": true}),
        json!({"exit_code": 0, "backgroundTaskId": "b1"}),
        json!({"exit_code": 0, "timedOutAfterMs": 600000}),
    ] {
        assert!(!c(&j(r.clone())), "{}", j(r));
    }
    // A complete passing summary from an isolated test command proves success.
    assert!(c(PASSED));
    assert!(codex(Some(&j(json!({"stdout": PASSED}))), "node --test pass.test.js"));
    let truncated = format!("Warning: truncated output\n{PASSED}");
    for response in [
        FAILED.to_string(),
        PASSED.replace("# fail 0", "# fail 1"),
        PASSED[..PASSED.len() - 12].to_string(),
        truncated,
        j(json!({"stdout": PASSED, "truncated": true})),
        j(json!({"exit_code": 1, "stdout": PASSED})),
        j(json!({"exit_code": 0, "stdout": FAILED})),
    ] {
        assert!(!c(&response), "{response}");
    }
    // Chains, redirects, pipes and nested shells can hide the test command's result: never green for Codex.
    for line in ["npm test; echo done", "cat old.log; npm test > new.log", "npm run build && npm test", "npm test | tail", "npm test > log", "bash -c 'npm test'"] {
        assert!(!codex(Some(PASSED), line), "{line}");
        assert!(!codex(None, line), "{line}");
    }
}

// ---------------------------------------------------------------- describe: green points from hook events

// TS: 'Claude Code: a finished foreground run is green; failed, interrupted or backgrounded runs are not'
#[test]
fn hook_events_claude_code_a_finished_foreground_run_is_green_failed_interrupted_or_backgrounded_runs_are_not() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let s = ClaudeAgent::new(&sb, "s", sb.wt("a"));
    s.edit("src/app.py", "RATE = 3", "RATE = 4");
    let idle = json!({"stdout": "", "stderr": "", "interrupted": false, "isImage": false});
    let mut bg = idle.clone();
    bg["backgroundTaskId"] = json!("b1");
    let cases = [
        (json!({"command": "npm test"}), json!({"exit_code": 2}), "a failing exit code"),
        (json!({"command": "npm test"}), json!({"stdout": "ok", "interrupted": true}), "interrupted"),
        (json!({"command": "npm test"}), bg, "started in the background"),
        (json!({"command": "npm test", "run_in_background": true}), idle, "run_in_background, whatever the response"),
    ];
    for (input, response, why) in cases {
        let ctx = post_context(&s.call("Bash", input, || response));
        assert!(!re(CHECKPOINT).is_match(&ctx), "{why}: {ctx}");
    }
    assert_eq!(sb.sql("SELECT COUNT(*) AS n FROM txn_event WHERE kind = 'boundary'", &[])[0]["n"], 0);
    let fg = post_context(&s.call("Bash", json!({"command": "npm test", "run_in_background": false}), || json!({"stdout": "ok", "interrupted": false})));
    assert!(re(r"Checkpoint: `npm test` passed").is_match(&fg), "in the foreground, no exit code: succeeded: {fg}");
    s.edit("src/app.py", "RATE = 4", "RATE = 5");
    let sum = post_context(&s.call("Bash", json!({"command": "npm test"}), || json!({"stdout": PASSED, "interrupted": false})));
    assert!(re(CHECKPOINT).is_match(&sum), "Claude Code: success by event, a summary is not needed: {sum}");
}

// TS: 'Codex: run_in_background and a failure event are no green point; argv commands are judged as a quoted line'
#[test]
fn hook_events_codex_run_in_background_and_a_failure_event_are_no_green_point_argv_commands_are_judged_as_a_quoted_line() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let cx = CodexAgent::new(&sb, "cx", sb.wt("a"));
    cx.patch("src/app.py", "RATE = 3", "RATE = 4");
    let bg = cx.call("Bash", json!({"command": "npm test", "run_in_background": true}), || json!({"exit_code": 0}));
    assert!(!re(CHECKPOINT).is_match(&post_context(&bg)));
    assert!(re(r"Ran the tests \(`npm test`\); result unknown\.").is_match(&post_context(&bg)), "{}", post_context(&bg));
    let base = json!({"session_id": cx.session, "cwd": cx.cwd.s(), "tool_name": "Bash", "tool_input": {"command": "npm test"},
        "tool_use_id": format!("exec-fail-{}", std::process::id()), "turn_id": cx.turn, "transcript_path": null});
    let mut pre = base.clone();
    pre["hook_event_name"] = json!("PreToolUse");
    sb.hook_as(&pre, AgentKind::Codex, &[]);
    let mut fail = base;
    fail["hook_event_name"] = json!("PostToolUseFailure");
    fail["tool_response"] = json!({"exit_code": 0});
    assert!(!re(CHECKPOINT).is_match(&sb.hook_as(&fail, AgentKind::Codex, &[]).context));

    // Codex sends argv: mascc quotes it back into a line, so `bash -lc`'s script is judged as a line.
    let unknown = cx.call("Bash", json!({"command": ["bash", "-lc", "npm test | tail"]}), || json!(""));
    assert!(re(r"Ran the tests \(`bash -lc 'npm test \| tail'`\); result unknown\.").is_match(&post_context(&unknown)), "{}", post_context(&unknown));
    let piped = cx.call("Bash", json!({"command": ["bash", "-lc", "npm test | tail"]}), || json!({"exit_code": 0}));
    assert!(!re(CHECKPOINT).is_match(&post_context(&piped)));
    let script = "cd x && npm test -- --grep 'it''s'";
    let quoted = format!("bash -lc '{}'", script.replace('\'', "'\\''"));
    let ran = post_context(&cx.call("Bash", json!({"command": ["bash", "-lc", script]}), || json!("")));
    assert!(re(&format!(r"Ran the tests \(`{}`\)", regex::escape(&quoted))).is_match(&ran), "{ran}");
    let status = sb.mascc(&argv![cmd::TEST_STATUS, "--json", &quoted], &sb.main);
    assert_eq!(status.code, 0, "the quoted line is green for Claude Code: {}", status.stdout);
    assert_eq!(sb.sql("SELECT COUNT(*) AS n FROM txn_event WHERE kind = 'boundary'", &[])[0]["n"], 0);
    let py = post_context(&cx.call("Bash", json!({"command": ["pytest", "-q"]}), || json!({"exit_code": 0})));
    assert!(re(r"Checkpoint: `pytest -q` passed").is_match(&py), "{py}");
}
