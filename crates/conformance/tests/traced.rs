//! Conformance: traced access (spec/hooks.md §11). When a workspace's shell commands run under a tracer, the files an
//! opaque command's processes read (an interpreter, a heredoc script, a test run) are reads of the work like any
//! other: a peer's change to one of them lands first, and the work's landing is rejected as a stale read. Without the
//! tracer the same work lands (what mascc did before).
//!
//! The tests that run everywhere put a recorded trace where `mascc trace exec` would (`MASCC_TRACE_DIR`): no Linux and
//! no strace. The tests marked `#[ignore]` run the command under strace for real, on Linux:
//! `scripts/trace/container-test.sh` runs them in a container.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::scenario::{commit_all, land, LandResult, NO_ARGS};
use mascc_conformance::*;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("src/config.py", "RATE = 3\nLIMIT = 10\n"),
    ("src/app.py", "from config import RATE\n\n\ndef price(x):\n    return x * RATE\n"),
    ("README.md", "# demo\n"),
];

/// The agent's opaque command: a Python script on stdin that reads the configuration and writes a report from it.
const SCRIPT: &str = "python3 - <<'EOF'\nimport os\nrate = open('src/config.py').read().split()[2]\nos.makedirs('docs', exist_ok=True)\nopen('docs/rate.md', 'w').write('The rate is ' + rate + '.\\n')\nEOF";

fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
}

/// A sandbox with workspace `a`, and its trace directory, set for every mascc process when `traced`.
fn scene(traced: bool) -> (Sandbox, PathBuf) {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a"]));
    let trace_dir = sb.base.join("traces");
    if traced {
        sb.set_env(env::TRACE_DIR, trace_dir.s());
    }
    // Reads are validated against the target as of the landing (landing.reads: snapshot), by the lines read
    // (stale_reads: lines): the script uses what it read in a document, not in code, so neither the resting rule
    // (read-set) nor the symbol match sees the use; the lines it read changed.
    local_policy(&sb, &json!({"landing": {"reads": "snapshot", "stale_reads": "lines"}}));
    (sb, trace_dir)
}

/// What `mascc trace exec` leaves for one command: its header and a trace, as strace 6.1 writes it on Linux, of
/// `python3` reading `src/config.py` and writing `docs/rate.md` in the workspace `wt`, with the toolchain, the
/// bytecode cache and git's own reads that capture leaves out.
fn record_trace(dir: &Path, wt: &Path, command: &str) {
    let w = fs::canonicalize(wt).unwrap();
    let w = w.s();
    fs::create_dir_all(dir).unwrap();
    let id = format!("{}-1-0", now_ms());
    let header = json!({"v": 1, "id": id, "argv": ["/bin/bash", "-c", command], "command": command, "cwd": w, "call": null, "started_ms": now_ms() as i64});
    fs::write(dir.join(format!("{id}.json")), header.to_string()).unwrap();
    let trace = format!(
        r#"40    execve("/usr/bin/bash", ["/bin/bash", "-c", ""...], 0xffffe2b0 /* 12 vars */) = 0
40    clone(child_stack=NULL, flags=CLONE_CHILD_CLEARTID|CLONE_CHILD_SETTID|SIGCHLD, child_tidptr=0xffffaf36d0f0) = 41
40    wait4(-1,  <unfinished ...>
41    execve("/usr/bin/python3", ["python3", "-"], 0xaaaae /* 12 vars */) = 0
41    openat(AT_FDCWD<{w}>, "/usr/lib/python3.11/os.py", O_RDONLY|O_CLOEXEC) = 3</usr/lib/python3.11/os.py>
41    read(3</usr/lib/python3.11/os.py>, ""..., 8192) = 8192
41    close(3</usr/lib/python3.11/os.py>) = 0
41    read(0<pipe:[9174892]>, ""..., 4096) = 120
41    openat(AT_FDCWD<{w}>, "src/config.py", O_RDONLY|O_CLOEXEC) = 3<{w}/src/config.py>
41    lseek(3<{w}/src/config.py>, 0, SEEK_CUR) = 0
41    read(3<{w}/src/config.py>, ""..., 8192) = 20
41    read(3<{w}/src/config.py>, "", 8172) = 0
41    close(3<{w}/src/config.py>)       = 0
41    openat(AT_FDCWD<{w}>, "src/__pycache__/config.cpython-311.pyc", O_WRONLY|O_CREAT|O_TRUNC|O_CLOEXEC, 0666) = 4<{w}/src/__pycache__/config.cpython-311.pyc>
41    openat(AT_FDCWD<{w}>, "docs/rate.md", O_WRONLY|O_CREAT|O_TRUNC|O_CLOEXEC, 0666) = 4<{w}/docs/rate.md>
41    write(4<{w}/docs/rate.md>, ""..., 17)  = 17
41    close(4<{w}/docs/rate.md>)        = 0
41    exit_group(0)                     = ?
40    <... wait4 resumed>[{{WIFEXITED(s) && WEXITSTATUS(s) == 0}}], 0, NULL) = 41
40    clone(child_stack=NULL, flags=CLONE_CHILD_CLEARTID|CLONE_CHILD_SETTID|SIGCHLD, child_tidptr=0xffffaf36d0f0) = 42
42    execve("/usr/bin/git", ["git", "status"], 0xaaaaf /* 12 vars */) = 0
42    openat(AT_FDCWD<{w}>, "README.md", O_RDONLY) = 3<{w}/README.md>
42    read(3<{w}/README.md>, ""..., 7) = 7
"#
    );
    fs::write(dir.join(format!("{id}.strace")), trace).unwrap();
    fs::write(dir.join(format!("{id}.done")), r#"{"code": 0}"#).unwrap();
}

/// What the script does to the workspace.
fn run_script(wt: &Path) {
    let rate = fs::read_to_string(wt.join("src/config.py")).unwrap().split_whitespace().nth(2).unwrap().to_string();
    fs::create_dir_all(wt.join("docs")).unwrap();
    fs::write(wt.join("docs/rate.md"), format!("The rate is {rate}.\n")).unwrap();
}

/// The agent runs the script, commits; then a peer's change to the configuration lands on main; then the agent lands.
fn scenario(sb: &Sandbox, run: impl FnOnce()) -> LandResult {
    let alice = ClaudeAgent::new(sb, "alice", sb.wt("a"));
    alice.bash(SCRIPT, || {
        run();
        String::new()
    });
    commit_all(sb.wt("a"), "the rate in the docs");
    sb.write_file(&sb.main, "src/config.py", "RATE = 4\nLIMIT = 10\n");
    commit_all(&sb.main, "a peer changes the rate");
    land(sb, sb.wt("a"), NO_ARGS)
}

fn stale_read_of_config(r: &LandResult) -> bool {
    r.blocking.iter().any(|f| f["kind"] == finding::STALE_READ && f["path"] == "src/config.py")
}

/// The accesses the store has for the work's shell call: (mode, path, line_start, line_end, detail).
fn accesses(sb: &Sandbox) -> Vec<Value> {
    let rows = sb.sql(
        "SELECT json_object('mode', a.mode, 'path', r.path, 'start', a.line_start, 'end', a.line_end, 'detail', json(a.detail_json)) AS j \
         FROM access a JOIN call c ON c.id = a.call_id LEFT JOIN resource r ON r.id = a.resource_id \
         WHERE c.tool_name = 'Bash' ORDER BY a.id",
        &[],
    );
    rows.iter().map(|r| serde_json::from_str(r["j"].as_str().unwrap()).unwrap()).collect()
}

// ------------------------------------------------------------------------- recorded traces (every platform)

#[test]
fn without_tracing_a_stale_read_through_a_script_lands() {
    let (sb, _) = scene(false);
    let r = scenario(&sb, || run_script(&sb.wt("a")));
    assert_eq!(r.result, land::LANDED, "{}", to_json(&r.raw));
}

#[test]
fn with_tracing_a_stale_read_through_a_script_is_rejected() {
    let (sb, dir) = scene(true);
    let wt = sb.wt("a");
    let r = scenario(&sb, || {
        record_trace(&dir, &wt, SCRIPT);
        run_script(&wt);
    });
    assert_eq!(r.result, land::REJECTED, "{}", to_json(&r.raw));
    assert!(stale_read_of_config(&r), "{}", to_json(&json!(r.blocking)));
}

#[test]
fn traced_reads_and_writes_are_recorded_and_the_call_is_no_longer_opaque() {
    let (sb, dir) = scene(true);
    let wt = sb.wt("a");
    let alice = ClaudeAgent::new(&sb, "alice", &wt);
    alice.bash(SCRIPT, || {
        record_trace(&dir, &wt, SCRIPT);
        run_script(&wt);
        String::new()
    });
    let got = accesses(&sb);
    let mut paths: Vec<(String, String)> = got.iter().filter(|a| a["mode"] != "exec").map(|a| (a["mode"].as_str().unwrap().to_string(), a["path"].as_str().unwrap_or("").to_string())).collect();
    paths.sort();
    // Not the toolchain, the bytecode cache, or what git read; the write was found by the diff after the call as before.
    assert_eq!(paths, vec![("read".to_string(), "src/config.py".to_string()), ("write".into(), "docs/rate.md".into())], "{}", to_json(&json!(got)));
    let read = &got.iter().find(|a| a["mode"] == "read").unwrap();
    assert_eq!((read["start"].clone(), read["end"].clone(), read["detail"]["via"].clone(), read["detail"]["program"].clone()), (json!(1), json!(2), json!("trace"), json!("python3")));
    let exec = &got.iter().find(|a| a["mode"] == "exec").unwrap()["detail"];
    assert_eq!((exec["opaque"].clone(), exec["traced"].clone()), (json!(false), json!(true)));
    assert_eq!(fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0), 0, "the call's trace was consumed");
}

#[test]
fn a_call_without_a_trace_is_captured_as_before() {
    let (sb, _) = scene(true);
    let wt = sb.wt("a");
    ClaudeAgent::new(&sb, "alice", &wt).bash(SCRIPT, || {
        run_script(&wt);
        String::new()
    });
    let got = accesses(&sb);
    assert!(got.iter().all(|a| a["mode"] != "read"), "{}", to_json(&json!(got)));
    assert_eq!(got.iter().find(|a| a["mode"] == "exec").unwrap()["detail"]["opaque"], json!(true));
}

// ------------------------------------------------------------------------- strace for real (Linux; ignored)

/// The agent's shell command, run as a harness does with `CLAUDE_CODE_SHELL_PREFIX="mascc trace exec --"`.
fn run_traced(sb: &Sandbox, wt: &Path, command: &str) {
    let r = sb.mascc_with(&argv![cmd::TRACE_EXEC, "--", command], wt, None, &[]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
}

#[test]
#[ignore = "Linux with strace and python3: scripts/trace/container-test.sh"]
fn linux_a_python_heredoc_under_strace_is_a_stale_read() {
    let (sb, _) = scene(true);
    let wt = sb.wt("a");
    let r = scenario(&sb, || run_traced(&sb, &wt, SCRIPT));
    assert_eq!(fs::read_to_string(wt.join("docs/rate.md")).unwrap(), "The rate is 3.\n", "the script ran");
    assert_eq!(r.result, land::REJECTED, "{}", to_json(&r.raw));
    assert!(stale_read_of_config(&r), "{}", to_json(&json!(r.blocking)));
}

#[test]
#[ignore = "Linux with strace and python3: scripts/trace/container-test.sh"]
fn linux_a_test_run_reads_the_modules_it_imports() {
    let (sb, _) = scene(true);
    let wt = sb.wt("a");
    sb.write_file(&wt, "src/test_app.py", "import unittest\nfrom app import price\n\n\nclass T(unittest.TestCase):\n    def test_price(self):\n        self.assertEqual(price(2), 6)\n");
    let command = "cd src && python3 -m unittest -q test_app";
    ClaudeAgent::new(&sb, "alice", &wt).bash(command, || {
        run_traced(&sb, &wt, command);
        String::new()
    });
    let got = accesses(&sb);
    let reads: Vec<&str> = got.iter().filter(|a| a["mode"] == "read").filter_map(|a| a["path"].as_str()).collect();
    for p in ["src/test_app.py", "src/app.py", "src/config.py"] {
        assert!(reads.contains(&p), "{p} not read: {}", to_json(&json!(got)));
    }
    assert!(got.iter().all(|a| !a["path"].as_str().unwrap_or("").contains("__pycache__")), "{}", to_json(&json!(got)));
}
