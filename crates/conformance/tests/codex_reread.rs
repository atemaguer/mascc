//! Conformance: a Codex agent that merges main, re-reads the changed file and fixes its calls must land: the replay of
//! the first rejected attempt of the November 7 Codex benchmark (Codex Terra, warn+check, seed 1,
//! task 2). Codex reads and writes through its shell (`cat`, `printf >>`, `python3 -c`), so the text of its
//! writes is not in the hook input; the Claude equivalent (Read, Edit) is checked alongside.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::scenario::{land, LandResult, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("pkg/__init__.py", ""),
    ("pkg/h0.py", "# helper h0\n\n\ndef h0(x):\n    return x + 7\n"),
    ("pkg/m10.py", "# module m10\nfrom pkg import h0\n\n\ndef f10_0(x):\n    return h0.h0(x) + 2\n\n\ndef f10_1(x):\n    return x + 9\n"),
    ("pkg/m11.py", "# module m11\nfrom pkg import h0\n\n\ndef f11_0(x):\n    return h0.h0(x) + 2\n\n\ndef f11_1(x):\n    return x + 4\n"),
];

static SEQ: AtomicU64 = AtomicU64::new(0);

fn next_id() -> String {
    format!("exec-{}-r{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed) + 1)
}

fn with_event(base: &Value, event: &str) -> Value {
    let mut p = base.clone();
    p["hook_event_name"] = json!(event);
    p
}

/// One Codex `exec` call: Codex 0.163 hands its hooks the `cmd` of `tools.exec_command` as a Bash command. Returns the
/// command's output and the Post hook's stdout.
fn exec(sb: &Sandbox, session: &str, wt: &Path, command: &str, response: Option<&dyn Fn(&str) -> Value>) -> (String, String) {
    let base = json!({
        "session_id": session, "cwd": wt.s(), "tool_name": "Bash", "tool_input": {"command": command}, "tool_use_id": next_id(),
        "turn_id": format!("turn-{session}"), "model": "gpt-5.6-terra", "permission_mode": "default", "transcript_path": null,
    });
    let pre = sb.hook_as(&with_event(&base, "PreToolUse"), AgentKind::Codex, &[]);
    assert_eq!(pre.code, 0, "{}", pre.stderr);
    let run = process::spawn(&argv!["/bin/sh", "-c", command], wt, None, Some(&sb.process_env(&[])));
    assert_eq!(run.code, 0, "sh -c {command}: {}", run.stderr);
    let output = run.stdout;
    let mut post_p = with_event(&base, "PostToolUse");
    post_p["tool_response"] = match response {
        Some(f) => f(&output),
        None => json!(output),
    };
    let post = sb.hook_as(&post_p, AgentKind::Codex, &[]);
    assert_eq!(post.code, 0, "{}", post.stderr);
    (output, post.stdout)
}

/// main changes h0's signature and updates its callers (the concurrent task that landed first).
fn change_h0_on_main(sb: &Sandbox) {
    let put = |rel: &str, from: &str, to: &str| sb.write_file(&sb.main, rel, &sb.read_file(&sb.main, rel).replacen(from, to, 1));
    put("pkg/h0.py", "def h0(x):\n    return x + 7", "def h0(x, scale):\n    return (x + 7) * scale");
    put("pkg/m10.py", "h0.h0(x) + 2", "h0.h0(x, 1) + 2");
    put("pkg/m11.py", "h0.h0(x) + 2", "h0.h0(x, 1) + 2");
    git(&sb.main, &["commit", "-q", "-am", "h0: add scale"]);
}

fn read_committed(sb: &Sandbox) {
    write_local_policy(sb, &json!({"landing": {"reads": "read-committed"}}));
}

/// The text a `printf '…' >>` appends: a function feat2_<n> calling `call` (escapes for printf).
fn feat(n: u32, call: &str) -> String {
    format!("\\n\\ndef feat2_{n}(x):\\n    return 2 * {call} + 9\\n")
}

fn py_fix(ns: &[u32]) -> String {
    let list: Vec<String> = ns.iter().map(u32::to_string).collect();
    format!(
        "python3 -c 'from pathlib import Path\nfor n in ({},):\n p = Path(f\"pkg/m{{n}}.py\")\n p.write_text(p.read_text().replace(\"2 * h0.h0(x) + 9\", \"2 * h0.h0(x, 1) + 9\"))'",
        list.join(", ")
    )
}

fn writes_of(sb: &Sandbox, command: &str) -> Vec<Value> {
    sb.sql(
        "SELECT res.path, json_extract(a.detail_json, '$.text') AS text FROM access a JOIN call c ON c.id = a.call_id JOIN resource res ON res.id = a.resource_id
                 WHERE a.mode = 'write' AND json_extract(c.input_json, '$.command') = ? ORDER BY a.id",
        &[json!(command)],
    )
}

fn stale_reads(res: &LandResult) -> Vec<Value> {
    res.blocking.iter().filter(|f| f["kind"] == finding::STALE_READ).cloned().collect()
}

fn pretty(v: &[Value]) -> String {
    serde_json::to_string_pretty(v).unwrap()
}

/// Steps 1–7 of the replay: read h0, append calls with its old arity, main changes h0, merge main.
fn before_reread(sb: &Sandbox, wt: &Path) {
    read_committed(sb);
    exec(sb, "cx", wt, "cat pkg/h0.py pkg/m10.py", None);
    exec(sb, "cx", wt, &format!("printf '{}' >> pkg/m10.py\npython3 -c 'print(\"31 passed, 0 failed\")'", feat(10, "h0.h0(x)")), None);
    exec(sb, "cx", wt, "cat pkg/m11.py", None);
    exec(sb, "cx", wt, &format!("printf '{}' >> pkg/m11.py\npython3 -c 'print(\"32 passed, 0 failed\")'", feat(11, "h0.h0(x)")), None);
    change_h0_on_main(sb);
    exec(sb, "cx", wt, "git merge --autostash main", None);
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

// ---------------------------------------------------------------- Codex, a re-read after a merge makes the agent fresh

// TS: 'replay (terra-2, warn+check seed 1 t2): cat, printf, git merge --autostash main, cat again, python3 -c fix: no stale_read'
#[test]
fn codex_replay_terra_2_cat_printf_git_merge_autostash_main_cat_again_python3_c_fix_no_stale_read() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let wt = sb.wt("a");
    before_reread(&sb, &wt);
    assert_eq!(writes_of(&sb, "git merge --autostash main"), Vec::<Value>::new(), "the merge's changes are git's, not the agent's writes");
    let (seen, _) = exec(&sb, "cx", &wt, "cat pkg/h0.py pkg/m10.py pkg/m11.py", None);
    assert!(re(r"def h0\(x, scale\)").is_match(&seen), "{seen}");
    exec(&sb, "cx", &wt, &py_fix(&[10, 11]), None);
    // The script said nothing mascc could parse, but it rewrote files the agent had written: recorded, with the text.
    assert_eq!(
        writes_of(&sb, &py_fix(&[10, 11])),
        vec![
            json!({"path": "pkg/m10.py", "text": "    return 2 * h0.h0(x, 1) + 9"}),
            json!({"path": "pkg/m11.py", "text": "    return 2 * h0.h0(x, 1) + 9"}),
        ]
    );
    exec(&sb, "cx", &wt, &format!("printf '{}' >> pkg/m10.py", feat(12, "h0.h0(x, 1)")), None);
    git(&wt, &["commit", "-q", "-am", "feat2"]);
    let res = land(&sb, &wt, NO_ARGS);
    assert_eq!(stale_reads(&res), Vec::<Value>::new(), "{}", pretty(&res.blocking));
    assert_eq!(res.result, land::LANDED);
}

// TS: 'the same fix made with apply_patch (luna-2): its diffed lines count as written after the re-read'
#[test]
fn codex_the_same_fix_made_with_apply_patch_luna_2_its_diffed_lines_count_as_written_after_the_reread() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let wt = sb.wt("a");
    before_reread(&sb, &wt);
    exec(&sb, "cx", &wt, "cat pkg/h0.py; tail -n 8 pkg/m10.py; tail -n 8 pkg/m11.py", None);
    for n in [10, 11] {
        let file = wt.join(format!("pkg/m{n}.py"));
        let patch = format!(
            "*** Begin Patch\n*** Update File: pkg/m{n}.py\n@@\n def feat2_{n}(x):\n-    return 2 * h0.h0(x) + 9\n+    return 2 * h0.h0(x, 1) + 9\n*** End Patch"
        );
        let base = json!({
            "session_id": "cx", "cwd": wt.s(), "tool_name": "apply_patch", "tool_input": {"command": patch}, "tool_use_id": next_id(),
            "turn_id": "turn-cx", "model": "gpt-5.6-luna", "permission_mode": "default", "transcript_path": null,
        });
        sb.hook_as(&with_event(&base, "PreToolUse"), AgentKind::Codex, &[]);
        fs::write(&file, fs::read_to_string(&file).unwrap().replacen("2 * h0.h0(x) + 9", "2 * h0.h0(x, 1) + 9", 1)).unwrap();
        let mut post = with_event(&base, "PostToolUse");
        post["tool_response"] = json!("Success. Updated the following files:\n");
        sb.hook_as(&post, AgentKind::Codex, &[]);
    }
    git(&wt, &["commit", "-q", "-am", "feat2"]);
    let res = land(&sb, &wt, NO_ARGS);
    assert_eq!(stale_reads(&res), Vec::<Value>::new(), "{}", pretty(&res.blocking));
    assert_eq!(res.result, land::LANDED);
}

// TS: 'a re-read without the fix is still a stale read: the old calls were written before it'
#[test]
fn codex_a_reread_without_the_fix_is_still_a_stale_read_the_old_calls_were_written_before_it() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let wt = sb.wt("a");
    before_reread(&sb, &wt);
    exec(&sb, "cx", &wt, "cat pkg/h0.py", None);
    exec(
        &sb,
        "cx",
        &wt,
        "python3 -c 'from pathlib import Path\np = Path(\"pkg/m10.py\")\np.write_text(p.read_text() + \"\\n\\ndef other(x):\\n    return x\\n\")'",
        None,
    );
    git(&wt, &["commit", "-q", "-am", "feat2"]);
    let res = land(&sb, &wt, NO_ARGS);
    assert_eq!(res.result, land::REJECTED);
    assert!(stale_reads(&res).iter().any(|f| f["path"] == "pkg/h0.py" && f["severity"] == "high"), "{}", pretty(&res.blocking));
}

// TS: 'a backgrounded command (Codex session_id, "Process running") is not a finished test run'
#[test]
fn codex_a_backgrounded_command_codex_session_id_process_running_is_not_a_finished_test_run() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    write_local_policy(&sb, &json!({"automation": {"green": ["python3 run_tests.py"]}}));
    let wt = sb.wt("a");
    fs::write(wt.join("run_tests.py"), "print(\"3 passed, 0 failed\")\n").unwrap();
    exec(&sb, "cx", &wt, &format!("printf '{}' >> pkg/m10.py", feat(10, "h0.h0(x)")), None);
    // Still running when exec returned (yield_time_ms): Codex gives the agent a session_id to poll with write_stdin.
    for response in [json!("Process running with session ID 4242\n"), json!({"session_id": 4242, "output": ""})] {
        let (_, post) = exec(&sb, "cx", &wt, "python3 run_tests.py", Some(&|_: &str| response.clone()));
        assert!(!re("Checkpoint:").is_match(&post), "{post}");
        assert!(re("result unknown").is_match(&post), "{post}");
    }
    let (_, post) = exec(&sb, "cx", &wt, "python3 run_tests.py", Some(&|output: &str| json!({"exit_code": 0, "output": output})));
    assert!(re("Checkpoint:.*passed").is_match(&post), "the finished run is a green point: {post}");
}

// ---------------------------------------------------------------- Claude Code, the same sequence with Read and Edit

fn cc_feat(n: u32, call: &str) -> String {
    format!("    return x + {}\n\n\ndef feat2_{n}(x):\n    return 2 * {call} + 9", if n == 10 { 9 } else { 4 })
}

/// The fix as a whole-line edit, as an edit inside the line (the line it leaves counts), or none.
fn claude_sequence(fix: Option<(&str, &str)>) {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    read_committed(&sb);
    let wt = sb.wt("a");
    let cc = ClaudeAgent::new(&sb, "cc", &wt);
    cc.read("pkg/h0.py");
    for n in [10, 11] {
        cc.edit(&format!("pkg/m{n}.py"), &format!("    return x + {}", if n == 10 { 9 } else { 4 }), &cc_feat(n, "h0.h0(x)"));
    }
    change_h0_on_main(&sb);
    cc.bash("git merge --autostash main", || git(&wt, &["merge", "-q", "--autostash", "main"]));
    cc.read("pkg/h0.py");
    if let Some((from, to)) = fix {
        for n in [10, 11] {
            cc.edit(&format!("pkg/m{n}.py"), from, to);
        }
    }
    git(&wt, &["commit", "-q", "-am", "feat2"]);
    let res = land(&sb, &wt, NO_ARGS);
    if fix.is_some() {
        assert_eq!(stale_reads(&res), Vec::<Value>::new(), "{}", pretty(&res.blocking));
        assert_eq!(res.result, land::LANDED);
    } else {
        assert_eq!(res.result, land::REJECTED);
        assert!(stale_reads(&res).iter().any(|f| f["path"] == "pkg/h0.py" && f["severity"] == "high"), "{}", pretty(&res.blocking));
    }
}

// TS: 'merge, re-read, fix the calls (whole): lands'
#[test]
fn claude_merge_reread_fix_the_calls_whole_lands() {
    claude_sequence(Some(("return 2 * h0.h0(x) + 9", "return 2 * h0.h0(x, 1) + 9")));
}

// TS: 'merge, re-read, fix the calls (inside the line): lands'
#[test]
fn claude_merge_reread_fix_the_calls_inside_the_line_lands() {
    claude_sequence(Some(("h0.h0(x) + 9", "h0.h0(x, 1) + 9")));
}

// TS: 'merge, re-read, no fix: stale_read'
#[test]
fn claude_merge_reread_no_fix_stale_read() {
    claude_sequence(None);
}

// ---------------------------------------------------------------- Codex, every write through a python3 heredoc

/// A `python3 - <<'PY'` script (Codex luna's way to write, 2026-11-23): `body` is its Python.
fn heredoc(body: &str) -> String {
    format!("python3 - <<'PY'\nfrom pathlib import Path\n{body}\nPY")
}

/// Append feat2_<n> calling `call` to pkg/m<file>.py with a heredoc script.
fn heredoc_feat(file: u32, n: u32, call: &str) -> String {
    heredoc(&format!("p=Path('pkg/m{file}.py'); p.write_text(p.read_text() + '\\n\\ndef feat2_{n}(x):\\n    return 2 * {call} + 9\\n')"))
}

/// Steps 1–5 of the replay of delay-codex (2026-11-23, warn+check seed 1, delay 2 s, task 2): read h0, append calls with
/// its old arity through heredoc scripts (files the work had not written yet), main changes h0, merge main, re-read.
fn heredoc_before_fix(sb: &Sandbox, wt: &Path) {
    read_committed(sb);
    exec(sb, "cx", wt, "sed -n '1,160p' pkg/h0.py", None);
    exec(sb, "cx", wt, &heredoc_feat(10, 10, "h0.h0(x)"), None);
    exec(sb, "cx", wt, &heredoc_feat(11, 11, "h0.h0(x)"), None);
    change_h0_on_main(sb);
    exec(sb, "cx", wt, "git merge --autostash main", None);
    let (seen, _) = exec(sb, "cx", wt, "cat pkg/h0.py; tail -n 12 pkg/m10.py; tail -n 12 pkg/m11.py; git status --short", None);
    assert!(re(r"def h0\(x, scale\)").is_match(&seen), "{seen}");
}

// The rejection that would have passed (delay-codex, warn+check seed 1, delay 2 s, t2): Codex wrote every line with a
// `python3 - <<'PY'` script. mascc can't follow one, and watched only the files the work had already written, so none
// of its writes were recorded: its calls written for the new h0 after the merge and the re-read counted as written
// before them, and the stale read of h0 never cleared (three rejections, each probe passed). A file the script changed
// that was HEAD's before it is now diffed against HEAD: the lines are recorded with their text and time.
#[test]
fn codex_replay_delay_codex_heredoc_writes_after_the_merge_and_reread_land() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let wt = sb.wt("a");
    heredoc_before_fix(&sb, &wt);
    let fix = heredoc("for n in (10, 11):\n p=Path(f'pkg/m{n}.py'); p.write_text(p.read_text().replace('2 * h0.h0(x) + 9', '2 * h0.h0(x, 1) + 9'))");
    exec(&sb, "cx", &wt, &fix, None);
    exec(&sb, "cx", &wt, &heredoc_feat(10, 12, "h0.h0(x, 1)"), None);
    git(&wt, &["commit", "-q", "-am", "feat2"]);
    let res = land(&sb, &wt, NO_ARGS);
    assert_eq!(stale_reads(&res), Vec::<Value>::new(), "{}", pretty(&res.blocking));
    assert_eq!(res.result, land::LANDED);
    assert_eq!(
        writes_of(&sb, &heredoc_feat(10, 10, "h0.h0(x)")),
        vec![json!({"path": "pkg/m10.py", "text": "\n\ndef feat2_10(x):\n    return 2 * h0.h0(x) + 9"})],
        "the first write of a file the work had not written: diffed against HEAD"
    );
}

// Recording those writes doesn't clear a stale read they don't earn: the old calls, written with heredoc scripts before
// the merge and the re-read and left as they were, still rest on the old h0.
#[test]
fn codex_heredoc_writes_before_the_reread_left_unfixed_are_still_a_stale_read() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let wt = sb.wt("a");
    heredoc_before_fix(&sb, &wt);
    exec(&sb, "cx", &wt, &heredoc("p=Path('pkg/m10.py'); p.write_text(p.read_text() + '\\n\\ndef other(x):\\n    return x\\n')"), None);
    git(&wt, &["commit", "-q", "-am", "feat2"]);
    let res = land(&sb, &wt, NO_ARGS);
    assert_eq!(res.result, land::REJECTED);
    assert!(stale_reads(&res).iter().any(|f| f["path"] == "pkg/h0.py" && f["severity"] == "high"), "{}", pretty(&res.blocking));
}
