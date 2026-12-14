//! Conformance: mascc's git hooks never hold a lock an agent's own git needs. The hooks `mascc setup` installs
//! (post-commit, post-merge, post-rewrite: `mascc check --all --warn` in the background) read every workspace,
//! including ones whose agents are running git there at that moment. A read that takes a workspace's `index.lock` (a
//! porcelain `git status` or `git diff` against the working tree refreshes the index and writes it back) makes the
//! agent's `git merge` there fail: "Unable to create '…/index.lock': File exists".
//!
//! Each test races an agent's merges in one workspace with mascc's hooks fired from another workspace and from the
//! same one, many rounds, and asserts that no merge failed. Passing does not depend on timing: mascc takes none of the
//! workspace's locks, so no interleaving makes a merge fail. (Before the fix, where mascc's `git diff <base>` refreshed
//! wt-a's index, 2 to 4 of the agent's git commands failed per test in 5 runs out of 6.)

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::scenario::is_ancestor;
use mascc_conformance::*;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "def foo(a):\n    return a * 2\n"),
    ("src/util.py", "from app import foo\n\nRATE = 3\n\n\ndef triple_foo(x):\n    return foo(x) * RATE\n"),
    ("src/one.py", "ONE = 1\n"),
    ("src/two.py", "TWO = 2\n"),
    ("src/three.py", "THREE = 3\n"),
];

/// Tracked files besides FILES: a refresh of the index (what takes index.lock) takes as long as a real project's.
const PAD: usize = 200;

/// Rounds of each racer (MASCC_MERGE_LOCK_ROUNDS overrides).
fn rounds() -> usize {
    std::env::var("MASCC_MERGE_LOCK_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(16)
}

struct Git {
    env: BTreeMap<String, String>,
}

struct Out {
    ok: bool,
    stderr: String,
}

impl Git {
    fn run(&self, cwd: &Path, args: &[&str]) -> Out {
        let o = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(&self.env)
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
        Out { ok: o.status.success(), stderr: String::from_utf8_lossy(&o.stderr).into_owned() }
    }

    fn must(&self, cwd: &Path, args: &[&str]) -> String {
        let o = Command::new("git").args(args).current_dir(cwd).env_clear().envs(&self.env).stdin(Stdio::null()).output().expect("git");
        assert!(o.status.success(), "git {args:?} in {}: {}", cwd.display(), String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }
}

/// A sandbox mascc is set up in (agent hooks and git hooks), with an agent in wt-a holding open work (a read and an
/// uncommitted edit), so that every `mascc check --all` reads wt-a's working tree.
fn set_up() -> (Sandbox, Git) {
    let pad: Vec<(String, String)> = (0..PAD).map(|i| (format!("pad/{:02}/f{i}.txt", i % 50), format!("{i}\n"))).collect();
    let mut files: Vec<(String, String)> = FILES.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    files.extend(pad);
    let sb = Sandbox::with(RepoOptions::new().files(&files));
    let setup = sb.mascc(cmd::SETUP, &sb.main);
    assert_eq!(setup.code, 0, "{}{}", setup.stdout, setup.stderr);
    write_local_policy(&sb, &json!({"automation": {"sync": "advise"}}));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    alice.read("src/util.py");
    alice.edit("src/app.py", "a * 2", "a * 3");
    ClaudeAgent::new(&sb, "bob", sb.wt("b")).edit("src/util.py", "RATE = 3", "RATE = 4");
    let git = Git { env: sb.process_env(&[]) };
    git.must(&sb.main, &["branch", "side", "main"]);
    (sb, git)
}

/// A new commit on `side` (a file of its own), made without a checkout: no hook runs, no workspace's index is used.
fn advance_side(git: &Git, main: &Path, n: usize) {
    let tip = git.must(main, &["rev-parse", "refs/heads/side"]);
    let blob = {
        let mut c = Command::new("git")
            .args(["hash-object", "-w", "--stdin"])
            .current_dir(main)
            .env_clear()
            .envs(&git.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("git hash-object");
        use std::io::Write;
        c.stdin.take().expect("stdin").write_all(format!("N = {n}\n").as_bytes()).expect("write");
        let o = c.wait_with_output().expect("hash-object");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let base = git.must(main, &["rev-parse", &format!("{tip}^{{tree}}")]);
    let tree = {
        let ls = git.must(main, &["ls-tree", &base]);
        let mut c = Command::new("git")
            .args(["mktree"])
            .current_dir(main)
            .env_clear()
            .envs(&git.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("git mktree");
        use std::io::Write;
        let mut entries: Vec<String> = ls.lines().filter(|l| !l.ends_with(&format!("\tside{n}.py"))).map(str::to_string).collect();
        entries.push(format!("100644 blob {blob}\tside{n}.py"));
        c.stdin.take().expect("stdin").write_all((entries.join("\n") + "\n").as_bytes()).expect("write");
        let o = c.wait_with_output().expect("mktree");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let commit = git.must(main, &["commit-tree", &tree, "-p", &tip, "-m", &format!("side {n}")]);
    git.must(main, &["update-ref", "refs/heads/side", &commit, &tip]);
}

/// In a clone (`MASCC_TEST_WORKSPACE_KIND`), the workspace `wt` has a repository of its own: `side` (made in the main
/// checkout's) is fetched into it, and its `main` brought to the main checkout's, as a person in a clone fetches what
/// they merge. A git worktree shares the main checkout's refs: nothing to do.
fn fetch_into(git: &Git, main: &Path, wt: &Path) {
    let Some(c) = kinds::clone_at(wt) else { return };
    kinds::refresh_target(&c, &git.env);
    git.must(wt, &["fetch", "-q", "--no-tags", &main.to_string_lossy(), "+refs/heads/side:refs/heads/side"]);
}

/// Touch tracked files without changing them: their index entries no longer match the files' times, so a porcelain
/// read of the workspace (status, diff) refreshes the index and writes it back, taking index.lock to do so. An
/// agent's formatter or build does this all the time; a merge's own writes make entries "racily clean" the same way.
fn touch(root: &Path) {
    let later = std::time::SystemTime::now() + Duration::from_secs(1);
    let pad = (0..PAD).map(|i| format!("pad/{:02}/f{i}.txt", i % 50));
    for f in ["src/util.py", "src/one.py", "src/two.py", "src/three.py"].into_iter().map(str::to_string).chain(pad) {
        let file = std::fs::OpenOptions::new().write(true).open(root.join(&f)).expect("open");
        file.set_times(std::fs::FileTimes::new().set_modified(later)).expect("set times");
    }
}

/// The agent in wt-a: `rounds` times, its files touched, a commit of its own (its post-commit hook starts a check
/// while it goes on), then a merge of `side` (whose post-merge hook starts another). Every failure is returned, with
/// git's message.
fn agent_merges(git: &Git, main: &Path, wt: &Path, rounds: usize, own_commits: bool) -> Vec<String> {
    let mut failures = vec![];
    for n in 0..rounds {
        advance_side(git, main, n);
        fetch_into(git, main, wt);
        touch(wt);
        if own_commits {
            let c = git.run(wt, &["commit", "-q", "--allow-empty", "-m", &format!("a {n}")]);
            if !c.ok {
                failures.push(format!("round {n}: git commit: {}", c.stderr.trim()));
            }
            touch(wt);
        }
        let m = git.run(wt, &["merge", "-q", "--no-edit", "side"]);
        if !m.ok {
            failures.push(format!("round {n}: git merge: {}", m.stderr.trim()));
        }
    }
    failures
}

/// Another agent, in wt-b, committing while wt-a merges: each commit's post-commit hook runs `mascc check --all
/// --warn`, which reads wt-a.
fn other_commits(git: Git, wt: PathBuf, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<Vec<String>> {
    std::thread::spawn(move || {
        let mut failures = vec![];
        let mut n = 0;
        while !stop.load(Ordering::Relaxed) {
            let c = git.run(&wt, &["commit", "-q", "--allow-empty", "-m", &format!("b {n}")]);
            if !c.ok {
                failures.push(format!("wt-b commit {n}: {}", c.stderr.trim()));
            }
            n += 1;
            std::thread::sleep(Duration::from_millis(300));
        }
        failures
    })
}

/// The background checks the hooks started are over (no `mascc check --all --warn` of this binary runs: another
/// test's may count too), or 30 s have passed.
fn wait_for_hooks(sb: &Sandbox) {
    let bin = sb.bin.join(" ");
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        let o = Command::new("pgrep").args(["-f", &format!("{bin} check --all --warn --quiet")]).output();
        let running = o.as_ref().map(|o| o.status.success()).unwrap_or(false);
        if !running {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// mascc's git hooks ran in the race: the coalesced check of `main` has run at least once (its log in the state
/// directory). In a clone (`MASCC_TEST_WORKSPACE_KIND`), the hooks are the clone's own.
fn assert_hooks_checked(sb: &Sandbox) {
    let log = sb.store_path().parent().expect("the state directory").join("auto").join("check-main.log");
    let runs = std::fs::read_to_string(&log).unwrap_or_default().lines().count();
    assert!(runs > 0, "no check of mascc's git hooks ran ({} is empty or missing)", log.display());
}

fn assert_no_failures(failures: &[String]) {
    assert!(failures.is_empty(), "{} git command(s) of an agent failed while mascc's hooks ran:\n{}", failures.len(), failures.join("\n"));
}

// An agent merges in its workspace while another agent's commits fire mascc's post-commit hook, which checks every
// workspace (its own as well): no merge fails for a lock mascc holds.
#[test]
fn an_agents_merge_never_fails_for_a_lock_mascc_holds() {
    let (sb, git) = set_up();
    let stop = Arc::new(AtomicBool::new(false));
    let other = other_commits(Git { env: git.env.clone() }, sb.wt("b"), stop.clone());
    let mut failures = agent_merges(&git, &sb.main, &sb.wt("a"), rounds(), false);
    stop.store(true, Ordering::Relaxed);
    failures.extend(other.join().expect("the other agent"));
    wait_for_hooks(&sb);
    assert_no_failures(&failures);
    assert_hooks_checked(&sb);
    // The merges happened (wt-a has every side commit) and the agent's uncommitted edit is still there.
    let a = sb.wt("a");
    assert_eq!(git.must(&a, &["rev-list", "--count", "HEAD..side"]), "0");
    assert_eq!(sb.read_file(&a, "src/app.py"), "def foo(a):\n    return a * 3\n");
}

// The same, with the agent's own commits between its merges: the check its own post-commit hook started (in the
// background) is still reading the workspace when the agent's next git command runs there.
#[test]
fn an_agents_merge_right_after_its_own_commit_never_fails_for_a_lock_mascc_holds() {
    let (sb, git) = set_up();
    let stop = Arc::new(AtomicBool::new(false));
    let other = other_commits(Git { env: git.env.clone() }, sb.wt("b"), stop.clone());
    let mut failures = agent_merges(&git, &sb.main, &sb.wt("a"), rounds(), true);
    stop.store(true, Ordering::Relaxed);
    failures.extend(other.join().expect("the other agent"));
    wait_for_hooks(&sb);
    assert_no_failures(&failures);
    assert_hooks_checked(&sb);
    assert_eq!(git.must(&sb.wt("a"), &["rev-list", "--count", "HEAD..side"]), "0");
}

/// The hook's PostToolUse of a Read by `a` of `rel`, as its own process (run on another thread, which joins it), with
/// `env` added. Its PreToolUse is run at once, here.
fn read_post_later(sb: &Sandbox, a: &ClaudeAgent, rel: &str, id: &str, env: &[(&str, &str)]) -> impl FnOnce() -> Run + Send {
    let file = a.cwd.join(rel);
    let mut p = json!({"session_id": a.session, "transcript_path": a.transcript.s(), "cwd": a.cwd.s(), "permission_mode": "default",
        "prompt_id": a.prompt, "tool_name": "Read", "tool_input": {"file_path": file.s()}, "tool_use_id": id});
    let argv = argv![&sb.bin, cmd::HOOK, "--agent", AgentKind::ClaudeCode.as_str()];
    let mut e = vec![(env::HOOK_MARKER, "1")];
    e.extend_from_slice(env);
    let env = sb.process_env(&e);
    p["hook_event_name"] = json!("PreToolUse");
    let pre = process::spawn(&argv, &a.cwd, Some(&to_json(&p)), Some(&env));
    assert_eq!(pre.code, 0, "{}", pre.stderr);
    let content = std::fs::read_to_string(&file).expect("read");
    p["hook_event_name"] = json!("PostToolUse");
    p["tool_response"] = json!({"type": "text", "file": {"filePath": file.s(), "content": content}});
    let cwd = a.cwd.clone();
    move || process::spawn(&argv, &cwd, Some(&to_json(&p)), Some(&env))
}

fn refresh_events(sb: &Sandbox) -> Vec<(String, serde_json::Value)> {
    sb.sql("SELECT kind, detail_json AS d FROM txn_event WHERE kind IN ('refresh', 'refresh_skip') ORDER BY id", &[])
        .iter()
        .map(|e| (e["kind"].as_str().unwrap().to_string(), serde_json::from_str(e["d"].as_str().unwrap()).unwrap()))
        .collect()
}

// The same agent (automation.sync auto): its hook works out the merge of main while, beside that call, another call of
// its own starts and runs `git merge` in the workspace (a parallel tool call). The sync writes nothing while that call
// runs (git's index.lock and HEAD are the agent's), and merges main at the next step once the call has ended. Each
// round, the other call starts after the sync's checks and before its writes (MASCC_TEST_SYNC_PAUSE_MS: the sync waits
// there until the test lets it go on), the moment the hook's earlier look for calls in flight can't see.
#[test]
fn an_agents_own_call_in_flight_holds_back_its_syncs_writes_until_it_ends() {
    let (sb, git) = set_up();
    write_local_policy(&sb, &json!({"automation": {"sync": "auto"}}));
    let a = sb.wt("a");
    let git_dir = PathBuf::from(git.must(&a, &["rev-parse", "--absolute-git-dir"]));
    let paused = git_dir.join("mascc-test-sync-paused");
    let alice = ClaudeAgent::new(&sb, "alice", &a);
    let pause = [(env::TEST_SYNC_PAUSE_MS, "7000"), (env::SYNC_BUDGET_MS, "8000")];
    for n in 0..rounds().min(3) {
        // main moves: a function the work read changes.
        let util = sb.main.join("src/util.py");
        let text = std::fs::read_to_string(&util).expect("read");
        let body = text.lines().find(|l| l.starts_with("    return foo(x)")).expect("triple_foo").to_string();
        std::fs::write(&util, text.replace(&body, &format!("    return foo(x) * RATE + {n}"))).expect("write");
        git.must(&sb.main, &["commit", "-q", "-am", &format!("main {n}")]);
        advance_side(&git, &sb.main, n);
        fetch_into(&git, &sb.main, &a);
        let seen = refresh_events(&sb).len();
        // A call whose hook syncs: it pauses once the merge is ready.
        let read = read_post_later(&sb, &alice, "src/one.py", &format!("toolu_ml_read_{n}"), &pause);
        let (post, merge_head) = std::thread::scope(|s| {
            let post = s.spawn(read);
            let t0 = Instant::now();
            while !paused.exists() {
                assert!(t0.elapsed() < Duration::from_secs(30), "round {n}: the sync never got to its writes");
                assert!(!post.is_finished(), "round {n}: the hook ended without pausing before the writes: {:?}", refresh_events(&sb)[seen..].to_vec());
                std::thread::sleep(Duration::from_millis(10));
            }
            // Meanwhile another call of the same agent starts, and runs git merge while the sync is still pending.
            let (_, bash) = alice.pre("Bash", json!({"command": "git merge --no-edit side"}));
            touch(&a);
            let m = git.run(&a, &["merge", "-q", "--no-edit", "side"]);
            assert!(m.ok, "round {n}: the agent's git merge failed: {}", m.stderr);
            let merge_head = git.must(&a, &["rev-parse", "HEAD"]);
            assert!(paused.exists(), "round {n}: the sync stopped pausing before the call started (load?)");
            std::fs::remove_file(&paused).expect("let the sync go on");
            let post = post.join().expect("the hook");
            (post, (bash, merge_head))
        });
        assert_eq!(post.code, 0, "{}", post.stderr);
        let (bash, merge_head) = merge_head;
        // The sync wrote nothing: HEAD is the agent's merge, without main's commit; it says why, to retry.
        assert_eq!(git.must(&a, &["rev-parse", "HEAD"]), merge_head, "round {n}: the sync moved HEAD under the call in flight");
        assert!(!is_ancestor(&a, "main", "HEAD"), "round {n}: main came in while the call ran");
        let evs = refresh_events(&sb)[seen..].to_vec();
        let skip = evs.iter().find(|(k, _)| k == "refresh_skip").unwrap_or_else(|| panic!("round {n}: no skip: {evs:?}"));
        assert_eq!(skip.1["reason"], "in_progress_op", "round {n}: {evs:?}");
        assert_eq!(skip.1["detail"], "another tool call is running in this workspace", "round {n}: {evs:?}");
        assert_eq!(skip.1["busy"], "Bash", "round {n}: {evs:?}");
        assert_eq!(skip.1["retry"], true, "round {n}: {evs:?}");
        assert!(!evs.iter().any(|(k, _)| k == "refresh"), "round {n}: {evs:?}");
        // The call ends: the sync merges main at that step.
        let r = alice.post(&bash, json!({"stdout": "", "stderr": "", "interrupted": false}));
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert!(is_ancestor(&a, "main", "HEAD"), "round {n}: the call ended, main is merged: {:?}", refresh_events(&sb)[seen..].to_vec());
        assert!(is_ancestor(&a, "side", "HEAD"), "round {n}: the agent's merge is kept");
    }
    assert_eq!(sb.read_file(&a, "src/app.py"), "def foo(a):\n    return a * 3\n", "the uncommitted edit is kept");
    wait_for_hooks(&sb);
}

/// The hook's PreToolUse of a call of `a`, as its own process (run on another thread), and the call, to end it.
fn pre_later(sb: &Sandbox, a: &ClaudeAgent, tool: &str, input: Value, id: &str) -> (impl FnOnce() -> Run + Send, PendingCall) {
    let p = json!({"session_id": a.session, "transcript_path": a.transcript.s(), "cwd": a.cwd.s(), "permission_mode": "default",
        "prompt_id": a.prompt, "tool_name": tool, "tool_input": input, "tool_use_id": id, "hook_event_name": "PreToolUse"});
    let argv = argv![&sb.bin, cmd::HOOK, "--agent", AgentKind::ClaudeCode.as_str()];
    let env = sb.process_env(&[(env::HOOK_MARKER, "1")]);
    let cwd = a.cwd.clone();
    (move || process::spawn(&argv, &cwd, Some(&to_json(&p)), Some(&env)), PendingCall { id: id.to_string(), tool: tool.to_string(), input })
}

/// main moves: a function the work read changes (round `n`).
fn move_main(git: &Git, sb: &Sandbox, n: usize) {
    let util = sb.main.join("src/util.py");
    let text = std::fs::read_to_string(&util).expect("read");
    let body = text.lines().find(|l| l.starts_with("    return foo(x)")).expect("triple_foo").to_string();
    std::fs::write(&util, text.replace(&body, &format!("    return foo(x) * RATE + {n}"))).expect("write");
    git.must(&sb.main, &["commit", "-q", "-am", &format!("main {n}")]);
}

// The same agent (automation.sync auto): a call of its own that may write (a Bash `git merge`) starts while its sync is
// already writing (read-tree, update-ref, read-tree: past the last look for calls in flight). Its PreToolUse waits until
// the writes are done, so the call starts after them: the sync merges main, and the agent's merge then runs on top of
// it. Each round, the sync pauses in its writes (MASCC_TEST_SYNC_PAUSE_AT=writes) until the test lets it go on; without
// the wait, the Pre returns at once, the merge runs under the sync's writes, and one of the two fails.
#[test]
fn a_call_that_starts_during_its_syncs_writes_waits_for_them() {
    let (sb, git) = set_up();
    write_local_policy(&sb, &json!({"automation": {"sync": "auto"}}));
    let a = sb.wt("a");
    let git_dir = PathBuf::from(git.must(&a, &["rev-parse", "--absolute-git-dir"]));
    let paused = git_dir.join("mascc-test-sync-paused");
    let alice = ClaudeAgent::new(&sb, "alice", &a);
    let pause = [(env::TEST_SYNC_PAUSE_MS, "7000"), (env::TEST_SYNC_PAUSE_AT, "writes"), (env::SYNC_BUDGET_MS, "8000")];
    for n in 0..rounds().min(3) {
        move_main(&git, &sb, n);
        advance_side(&git, &sb.main, n);
        fetch_into(&git, &sb.main, &a);
        let seen = refresh_events(&sb).len();
        let read = read_post_later(&sb, &alice, "src/one.py", &format!("toolu_mlw_read_{n}"), &pause);
        let (post, bash, waited) = std::thread::scope(|s| {
            let post = s.spawn(read);
            let t0 = Instant::now();
            while !paused.exists() {
                assert!(t0.elapsed() < Duration::from_secs(30), "round {n}: the sync never got to its writes");
                assert!(!post.is_finished(), "round {n}: the hook ended without pausing in the writes: {:?}", refresh_events(&sb)[seen..].to_vec());
                std::thread::sleep(Duration::from_millis(10));
            }
            // The sync is writing: another call of the same agent starts.
            let (pre, bash) = pre_later(&sb, &alice, "Bash", json!({"command": "git merge --no-edit side"}), &format!("toolu_mlw_bash_{n}"));
            let pre = s.spawn(pre);
            let t1 = Instant::now();
            while !pre.is_finished() && t1.elapsed() < Duration::from_millis(1000) {
                std::thread::sleep(Duration::from_millis(10));
            }
            // A Pre that returned lets its call run at once (here: still under the sync's writes); one still waiting
            // is let go by the sync's end.
            let waited = !pre.is_finished();
            if waited {
                std::fs::remove_file(&paused).expect("let the sync go on");
            }
            let r = pre.join().expect("the Pre");
            assert_eq!(r.code, 0, "{}", r.stderr);
            let m = git.run(&a, &["merge", "-q", "--no-edit", "side"]);
            if !waited {
                let _ = std::fs::remove_file(&paused);
            }
            assert!(m.ok, "round {n}: the agent's git merge failed: {}", m.stderr);
            (post.join().expect("the hook"), bash, waited)
        });
        assert_eq!(post.code, 0, "{}", post.stderr);
        let evs = refresh_events(&sb)[seen..].to_vec();
        assert!(evs.iter().any(|(k, _)| k == "refresh"), "round {n}: the sync did not merge: {evs:?}");
        assert!(waited, "round {n}: the Pre of a call that may write did not wait for the sync's writes");
        assert!(is_ancestor(&a, "main", "HEAD"), "round {n}: main is merged");
        assert!(is_ancestor(&a, "side", "HEAD"), "round {n}: the agent's merge is kept");
        let r = alice.post(&bash, json!({"stdout": "", "stderr": "", "interrupted": false}));
        assert_eq!(r.code, 0, "{}", r.stderr);
    }
    assert_eq!(sb.read_file(&a, "src/app.py"), "def foo(a):\n    return a * 3\n", "the uncommitted edit is kept");
    wait_for_hooks(&sb);
}

// The same agent runs a shell in the background (Claude Code's `run_in_background`: its PostToolUse comes at once, the
// shell keeps running, here a `git merge`). While it runs, the automatic sync writes nothing: skipped, to retry, as for
// a call in flight. It merges main at the next step once mascc learns that the shell ended: Claude Code's
// `<task-notification>` in the session's transcript, a `TaskStop` of it, or a `TaskOutput` that shows it completed.
#[test]
fn an_agents_background_shell_holds_back_its_syncs_writes_until_it_ends() {
    let (sb, git) = set_up();
    write_local_policy(&sb, &json!({"automation": {"sync": "auto"}}));
    let a = sb.wt("a");
    let alice = ClaudeAgent::new(&sb, "alice", &a);
    std::fs::create_dir_all(alice.transcript.parent().expect("a parent")).expect("mkdir");
    std::fs::write(&alice.transcript, "{\"type\":\"user\"}\n").expect("transcript");
    for (n, end) in ["transcript", "TaskStop", "TaskOutput"].into_iter().enumerate() {
        let id = format!("bml{n}x7k");
        let command = "git merge --no-edit side";
        let bg = alice.call("Bash", json!({"command": command, "run_in_background": true}), || {
            json!({"stdout": "", "stderr": "", "interrupted": false, "isImage": false, "noOutputExpected": false, "backgroundTaskId": id})
        });
        assert_eq!(bg.post.as_ref().expect("a Post").code, 0);
        // The shell runs: it merges side (its first part), while main moves.
        advance_side(&git, &sb.main, n);
        move_main(&git, &sb, n);
        fetch_into(&git, &sb.main, &a);
        let seen = refresh_events(&sb).len();
        let head = git.must(&a, &["rev-parse", "HEAD"]);
        let r = alice.read("src/one.py");
        assert_eq!(r.post.as_ref().expect("a Post").code, 0);
        let evs = refresh_events(&sb)[seen..].to_vec();
        assert_eq!(git.must(&a, &["rev-parse", "HEAD"]), head, "round {n}: the sync wrote under the background shell: {evs:?}");
        let skip = evs.iter().find(|(k, _)| k == "refresh_skip").unwrap_or_else(|| panic!("round {n}: no skip: {evs:?}"));
        assert_eq!(skip.1["reason"], "in_progress_op", "round {n}: {evs:?}");
        assert_eq!(skip.1["detail"], "a background shell is running in this workspace", "round {n}: {evs:?}");
        assert_eq!(skip.1["busy"], "Bash", "round {n}: {evs:?}");
        assert_eq!(skip.1["retry"], true, "round {n}: {evs:?}");
        let m = git.run(&a, &["merge", "-q", "--no-edit", "side"]);
        assert!(m.ok, "round {n}: the shell's git merge failed: {}", m.stderr);
        // The shell ends; mascc learns it.
        match end {
            "transcript" => {
                let mut t = std::fs::read_to_string(&alice.transcript).expect("transcript");
                t.push_str(&format!(
                    "{}\n",
                    to_json(&json!({"type": "queue-operation", "operation": "enqueue", "sessionId": alice.session,
                        "content": format!("<task-notification>\n<task-id>{id}</task-id>\n<tool-use-id>{}</tool-use-id>\n<status>completed</status>\n<summary>Background command \"{command}\" completed (exit code 0)</summary>\n</task-notification>", bg.tool_use_id)}))
                ));
                std::fs::write(&alice.transcript, t).expect("transcript");
            }
            "TaskStop" => {
                let r = alice.call("TaskStop", json!({"task_id": id}), || json!({"message": format!("Successfully stopped task: {id} ({command})"), "task_id": id, "task_type": "local_bash", "command": command}));
                assert_eq!(r.post.as_ref().expect("a Post").code, 0);
            }
            _ => {
                let r = alice.call("TaskOutput", json!({"task_id": id, "block": true, "timeout": 30000}), || {
                    json!({"retrieval_status": "success", "task": {"task_id": id, "task_type": "local_bash", "status": "completed", "description": command, "output": "", "exitCode": 0}})
                });
                assert_eq!(r.post.as_ref().expect("a Post").code, 0);
            }
        }
        let r = alice.read("src/two.py");
        assert_eq!(r.post.as_ref().expect("a Post").code, 0);
        assert!(is_ancestor(&a, "main", "HEAD"), "round {n} ({end}): the shell ended, main is merged: {:?}", refresh_events(&sb)[seen..].to_vec());
        assert!(is_ancestor(&a, "side", "HEAD"), "round {n}: the shell's merge is kept");
    }
    assert_eq!(sb.read_file(&a, "src/app.py"), "def foo(a):\n    return a * 3\n", "the uncommitted edit is kept");
    wait_for_hooks(&sb);
}
