//! Conformance: text an agent can act on (spec/hooks.md "Commands in agent-facing text", "Warning delivery", "After a
//! pause"). A warning names a command only where its reader can run it: mascc's reads where mascc is on the hook's
//! PATH (`warn.commands`), never in an attached workspace, whose host merges and lands; its `Do:` says the action in
//! plain words. Another work of the reader's own agent is "your own other work". A block's first line says how many
//! warnings follow. (The note after a pause: tests/lease.rs.)

use std::fs;
use std::path::PathBuf;

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::*;
use serde_json::json;

const GUIDE: &str = "# Guide\n\nIntro.\n\n## Install\n\nRun make.\n\n## Usage\n\nCall the tool.\n\nRun it.\n";
const README: &str = "# demo\n\nSee the guide.\n";
const APP: &str = "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n";

fn sandbox(workspaces: &[&str]) -> Sandbox {
    Sandbox::with(RepoOptions::new().files(&[("docs/guide.md", GUIDE), ("README.md", README), ("src/app.py", APP)]).workspaces(workspaces))
}

/// A call that only asks for what is queued.
fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).context
}

/// Any command the text names, in backticks.
fn commands(text: &str) -> Vec<String> {
    regex::Regex::new(r"`(?:mascc|git) [^`]*`").unwrap().find_iter(text).map(|m| m.as_str().to_string()).collect()
}

/// alice links to bob's heading, which bob renames: alice's warning, judged by names, has the hunk and a `Do:`.
fn renamed_heading(sb: &Sandbox) -> String {
    let alice = ClaudeAgent::new(sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.start();
    bob.start();
    alice.edit("README.md", "See the guide.", "See the guide.\n\nInstall: [guide](docs/guide.md#install).");
    bob.edit("docs/guide.md", "## Install", "## Setup");
    poke(&alice)
}

#[test]
fn where_mascc_is_not_on_the_path_a_warning_names_no_command_and_its_do_is_plain_words() {
    // The sandbox's hooks find mascc on their PATH: the warning ends its `Do:` with how to look.
    let sb = sandbox(&["a", "b"]);
    let told = renamed_heading(&sb);
    assert!(told.contains("  Do: account for their change before you change README.md line 5 again. See their change: `mascc diff --uncommitted docs/guide.md`."), "{told}");

    // A host that runs the hook by its full path and gives the agent no mascc.
    let sb = sandbox(&["a", "b"]);
    sb.set_env("PATH", safe_path());
    let told = renamed_heading(&sb);
    assert!(told.starts_with("[mascc] 1 warning about parallel work in this repository:\n"), "{told}");
    assert!(told.contains("  Their change, docs/guide.md @@ -5,1 +5,1 @@:\n"), "the content is inline: {told}");
    assert!(told.ends_with("  Do: account for their change before you change README.md line 5 again."), "the action in plain words: {told}");
    assert_eq!(commands(&told), Vec::<String>::new(), "{told}");

    // warn.commands on: named anyway (a person reads them); off: never, even with mascc on the PATH.
    let sb = sandbox(&["a", "b"]);
    sb.set_env("PATH", safe_path());
    local_policy(&sb, &json!({ "warn": { "commands": "on" } }));
    assert!(renamed_heading(&sb).contains("`mascc diff --uncommitted docs/guide.md`"));
    let sb = sandbox(&["a", "b"]);
    local_policy(&sb, &json!({ "warn": { "commands": "off" } }));
    let told = renamed_heading(&sb);
    assert!(told.contains("  Do: account for their change"), "{told}");
    assert_eq!(commands(&told), Vec::<String>::new(), "{told}");
}

/// A host's own checkout of `main` (a repository of its own, no remote), attached to `task` for the agent `tag-a`.
fn attached(sb: &Sandbox, name: &str, task: &str, title: &str) -> (PathBuf, String) {
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = sb.base.join("host").join(name);
    fs::create_dir_all(&dir).unwrap();
    for f in git(&sb.main, &["ls-tree", "-r", "--name-only", &base]).lines() {
        sb.write_file(&dir, f, &format!("{}\n", git(&sb.main, &["show", &format!("{base}:{f}")])));
    }
    git(&dir, &["init", "-q", "-b", "work"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["-c", "user.name=host", "-c", "user.email=host@example.com", "commit", "-q", "-m", "attempt"]);
    let r = sb.mascc(&["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", task, "--agent", "tag-a", "--title", title], &sb.base);
    assert_eq!(r.code, 0, "{}", r.stderr);
    (dir, r.stdout.trim().to_string())
}

fn tag<'a>(sb: &'a Sandbox, session: &str, dir: &std::path::Path, id: &str, task: &str) -> ClaudeAgent<'a> {
    ClaudeAgent::new(sb, session, dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", id).env(env::AGENT, "tag-a").env(env::TASK, task)
}

#[test]
fn in_an_attached_workspace_no_warning_names_a_command_while_a_worktrees_agent_still_gets_them() {
    let sb = sandbox(&["b"]);
    let (dir, id) = attached(&sb, "attempt-1", "tag/work/1", "Faster foo");
    let t = tag(&sb, "s1", &dir, &id, "tag/work/1");
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    t.start();
    bob.start();
    t.read("src/app.py");
    bob.read("src/app.py");
    // Both change foo: each is told about the other's change.
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor=2):");
    let edit = t.edit("src/app.py", "return a * 2", "return a * 3");
    let told = format!("{}\n{}", edit.context, poke(&t));
    assert!(told.contains("bob (workspace wt-b, branch b)") && told.contains("src/app.py"), "the attached agent is warned: {told}");
    assert!(told.contains("  Now: `def foo(a, factor=2)`"), "with their code inline: {told}");
    assert_eq!(commands(&told), Vec::<String>::new(), "no mascc or git command in an attached workspace: {told}");
    // Bob, in a git worktree with mascc on his PATH, may still be told how to look.
    let told = poke(&bob);
    assert!(told.contains("tag-a (\"Faster foo\")"), "{told}");
    assert!(told.contains("`mascc diff --uncommitted"), "{told}");
}

#[test]
fn another_work_of_the_readers_own_agent_is_its_own_other_work() {
    let sb = sandbox(&["a", "b", "c"]);
    // One agent, "builder", with two works at once; and carol.
    let a = ClaudeAgent::new(&sb, "s-a", sb.wt("a")).env(env::AGENT, "builder");
    let b = ClaudeAgent::new(&sb, "s-b", sb.wt("b")).env(env::AGENT, "builder");
    let carol = ClaudeAgent::new(&sb, "carol", sb.wt("c")).env(env::AGENT, "carol");
    for x in [&a, &b, &carol] {
        x.start();
        x.read("src/app.py");
    }
    b.edit("src/app.py", "def foo(a):", "def foo(a, factor=2):");
    let told = poke(&a);
    assert!(told.starts_with("[mascc] 1 warning about parallel work in this repository:\n"), "{told}");
    assert!(told.contains("src/app.py: your own other work, \"b\" changed the signature of foo"), "{told}");
    assert!(!told.contains("builder (workspace"), "not named as another agent: {told}");
    // Carol is another agent: she reads the agent's name.
    let told = poke(&carol);
    assert!(told.contains("src/app.py: builder (workspace wt-b, branch b) changed the signature of foo"), "{told}");
}

#[test]
fn the_first_line_of_a_block_says_how_many_warnings_follow() {
    let sb = sandbox(&["a", "b"]);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.start();
    bob.start();
    alice.read("src/app.py");
    alice.read("README.md");
    bob.edit("src/app.py", "def foo(a):", "def foo(a, factor=2):");
    bob.edit("README.md", "See the guide.", "Read the guide.");
    let told = poke(&alice);
    let first = told.lines().next().unwrap_or_default();
    let items = told.lines().filter(|l| l.starts_with("- [")).count();
    assert_eq!(first, format!("[mascc] {items} warnings about parallel work in this repository:"), "{told}");
    assert!(items >= 2, "{told}");
}

/// Another work's agent without a label is "another agent", told apart by its workspace and branch: never a fragment of
/// its session id, nor a task key that is an opaque id (a ULID), in the first line or in "Their work:".
#[test]
fn a_warning_names_an_unlabelled_agent_by_its_workspace_and_branch_never_by_its_session_id() {
    let sb = sandbox(&["a", "b"]);
    let alice = ClaudeAgent::new(&sb, "0c1d2e3f-4a5b-7c6d-8e9f-a0b1c2d3e4f5", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "019a5e3c-1b2a-7cde-8f01-fc6165cdabcd", sb.wt("b")).env(env::TASK, "01M9Q31GD8SA44K6H79PQN002E");
    alice.start();
    bob.start();
    alice.edit("README.md", "See the guide.", "See the guide twice.");
    bob.edit("README.md", "See the guide.", "Read the guide.");
    let told = poke(&alice);
    let first = told.lines().find(|l| l.starts_with("- [")).unwrap_or_default();
    assert!(first.contains("README.md: another agent (workspace wt-b, branch b) "), "{told}");
    for id in ["fc6165cd", "agent 019a", "cdabcd", "01M9Q31GD8SA44K6H79PQN002E"] {
        assert!(!told.contains(id), "{id}: {told}");
    }
}
