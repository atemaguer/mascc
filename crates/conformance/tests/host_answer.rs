//! Conformance: data for a host that consumes the hook's answer itself (spec/hooks.md "The answer for a host",
//! spec/schemas/warning.json) and presence for hosts and operators (spec/cli.md `status --task`, `status --all`,
//! spec/schemas/presence.json). With `MASCC_ANSWER=full` the answer carries the warnings it delivered as data, beside
//! an unchanged `hookSpecificOutput`; without it the answer is the harness's, with no other key.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use serde_json::Value;

const FILES: &[(&str, &str)] =
    &[("src/app.py", "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n"), ("README.md", "# demo\n")];

const FULL: (&str, &str) = ("MASCC_ANSWER", "full");

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b", "c"]))
}

/// The answer as printed: one JSON object.
fn answer(r: &HookResult) -> Value {
    serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("the hook printed no JSON ({e}): {:?}", r.stdout))
}

/// The warnings of a call's answers (Pre, then Post), as data.
fn warnings(c: &CallResult) -> Vec<Value> {
    let mut out = vec![];
    for r in std::iter::once(&c.pre).chain(c.post.as_ref()) {
        let a = answer(r);
        out.extend(a["mascc"]["warnings"].as_array().unwrap_or_else(|| panic!("no mascc.warnings: {a}")).iter().cloned());
    }
    out
}

/// A host's checkout of `commit`: the repository's files in a fresh git repository of its own.
fn host_checkout(sb: &Sandbox, name: &str, commit: &str) -> PathBuf {
    let dir = sb.base.join("host").join(name);
    fs::create_dir_all(&dir).unwrap();
    for f in git(&sb.main, &["ls-tree", "-r", "--name-only", commit]).lines() {
        let text = git(&sb.main, &["show", &format!("{commit}:{f}")]);
        sb.write_file(&dir, f, &format!("{text}\n"));
    }
    git(&dir, &["init", "-q", "-b", "work"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["-c", "user.name=host", "-c", "user.email=host@example.com", "commit", "-q", "-m", "attempt"]);
    dir
}

fn attach(sb: &Sandbox, dir: &Path, task: &str, extra: &[&str]) -> Value {
    let base = git(&sb.main, &["rev-parse", "main"]);
    let mut args = vec!["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", task, "--json"];
    args.extend_from_slice(extra);
    let r = sb.mascc(&args, &sb.base);
    assert_eq!(r.code, 0, "attach: {}{}", r.stdout, r.stderr);
    serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("attach --json ({e}): {}", r.stdout))
}

#[test]
fn full_answer_carries_the_delivered_warnings_beside_an_unchanged_answer() {
    let sb = sandbox();
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a")).env(env::AGENT, "alice").env(FULL.0, FULL.1);
    let carol = ClaudeAgent::new(&sb, "carol", sb.wt("c")).env(env::AGENT, "carol");
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.start();
    carol.start();
    bob.start();

    // Nothing to say: under the switch, the key is there with no warning; without it, nothing at all.
    let quiet = alice.read("README.md");
    assert_eq!(quiet.pre.stdout, r#"{"mascc":{"warnings":[]}}"#, "no hookSpecificOutput, an empty list");
    assert_eq!(carol.read("README.md").pre.stdout, "", "without the switch: no answer");

    alice.read("src/app.py");
    carol.read("src/app.py");
    bob.edit("src/app.py", "return a * 2", "return a * 3");

    // Both are told; alice's answer has the same hookSpecificOutput a harness gets, and the warnings beside it.
    let told_c = carol.read("README.md");
    let told_a = alice.read("README.md");
    assert!(told_c.context.contains("bob") && told_c.context.contains("src/app.py"), "{}", told_c.context);
    for r in std::iter::once(&told_c.pre).chain(told_c.post.as_ref()) {
        if !r.stdout.is_empty() {
            let keys: Vec<String> = answer(r).as_object().unwrap().keys().cloned().collect();
            assert_eq!(keys, ["hookSpecificOutput"], "without the switch, only the harness's key: {}", r.stdout);
        }
    }
    let ws = warnings(&told_a);
    assert!(!ws.is_empty(), "alice's warnings as data: {}", told_a.context);
    let a = answer(told_a.post.as_ref().filter(|p| p.stdout.contains("hookSpecificOutput")).unwrap_or(&told_a.pre));
    let keys: Vec<String> = a.as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["hookSpecificOutput", "mascc"], "{a}");
    assert_eq!(a["hookSpecificOutput"]["additionalContext"].as_str(), Some(told_a.context.as_str()));
    let w = ws.iter().find(|w| w["kind"] == "stale_read").unwrap_or_else(|| panic!("a stale read: {ws:#?}"));
    let id = w["id"].as_str().unwrap();
    assert!(id.starts_with("w-") && id.len() == 18, "{w:#}");
    assert_eq!((w["severity"].as_str(), w["label"].as_str(), w["path"].as_str()), (Some("awareness"), Some("read before it changed"), Some("src/app.py")), "a read of what bob has not landed: {w:#}");
    assert!(["high", "medium", "low"].contains(&w["rank"].as_str().unwrap()), "{w:#}");
    assert!(w["tier"].is_string() && (w["lines"].is_null() || w["lines"].as_array().is_some_and(|l| l.len() == 2)), "{w:#}");
    assert_eq!((w["other"]["agent"].as_str(), w["other"]["state"].as_str(), w["other"]["task"].clone()), (Some("bob"), Some("uncommitted"), Value::Null), "{w:#}");
    let text = w["text"].as_str().unwrap();
    assert!(!text.is_empty() && told_a.context.contains(text.lines().next().unwrap()), "its own text, as in the answer: {text:?}\n{}", told_a.context);

    // The same conflict told again has the same id: bob changes the same lines again.
    bob.edit("src/app.py", "return a * 3", "return a * 4");
    let again = warnings(&alice.read("README.md"));
    let w2 = again.iter().find(|w| w["kind"] == "stale_read").unwrap_or_else(|| panic!("told again: {again:#?}"));
    assert_eq!(w2["id"].as_str(), Some(id), "{w2:#}");
}

#[test]
fn an_attached_work_is_named_by_its_task_key_in_the_data_only() {
    let sb = sandbox();
    let dir = host_checkout(&sb, "attempt-1", &git(&sb.main, &["rev-parse", "main"]));
    let task = "tag-7/work/42";
    let id = attach(&sb, &dir, task, &["--agent", "reviewer", "--title", "Move billing", "--for", "Alice"])["id"].as_str().unwrap().to_string();
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob").env(FULL.0, FULL.1);
    bob.start();
    bob.read("src/app.py");
    let tag = ClaudeAgent::new(&sb, "s1", &dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", &id).env(env::AGENT, "reviewer").env(env::TASK, task).env(FULL.0, FULL.1);
    tag.start();
    tag.read("src/app.py");
    tag.edit("src/app.py", "return a * 2", "return a * 3");
    let told = bob.read("README.md");
    let ws = warnings(&told);
    let w = ws.iter().find(|w| w["other"]["task"] == task).unwrap_or_else(|| panic!("a warning about the attached work: {ws:#?}"));
    assert_eq!(
        (w["other"]["agent"].as_str(), w["other"]["title"].as_str(), w["other"]["for"].as_str(), w["other"]["state"].as_str(), w["severity"].as_str()),
        (Some("reviewer"), Some("Move billing"), Some("Alice"), Some("uncommitted"), Some("awareness")),
        "{w:#}"
    );
    assert!(!told.context.contains(task) && !w["text"].as_str().unwrap().contains(task), "the key is data, never text: {}", told.context);

    // Presence: the task's work, from outside the repository.
    let one = sb.json(&["status", "--task", task, "--repo", sb.main.s()], &sb.base);
    let work = &one["work"];
    assert_eq!((one["task"].as_str(), work["state"].as_str(), work["agent"].as_str(), work["title"].as_str(), work["for"].as_str()), (Some(task), Some("open"), Some("reviewer"), Some("Move billing"), Some("Alice")), "{one:#}");
    assert_eq!(work["paths_written"], serde_json::json!(["src/app.py"]), "{one:#}");
    assert!(work["paths_read"].as_array().unwrap().iter().any(|p| p == "src/app.py"), "{one:#}");
    assert!(work["last_activity"].is_i64() && work["queued_warnings"].is_i64(), "{one:#}");
    assert_eq!((work["attached"]["attached"].as_bool(), work["attached"]["dir_present"].as_bool()), (Some(true), Some(true)), "{one:#}");
    assert!(work["attached"]["last_attached_at"].is_i64(), "{one:#}");
    // Every open work: bob's (a git worktree, no attachment) and the attached one; a task attached with nothing
    // recorded yet is listed too.
    let dir2 = host_checkout(&sb, "attempt-2", &git(&sb.main, &["rev-parse", "main"]));
    attach(&sb, &dir2, "tag-7/work/43", &["--agent", "reviewer"]);
    let all = sb.json(&["status", "--all"], &sb.main);
    let works = all["works"].as_array().unwrap();
    let of = |t: &str| works.iter().find(|w| w["task"] == t).unwrap_or_else(|| panic!("{t}: {all:#}"));
    assert!(works.iter().any(|w| w["agent"] == "bob" && w["attached"].is_null() && w["state"] == "open"), "{all:#}");
    assert_eq!(of(task)["attached"]["attached"].as_bool(), Some(true));
    assert_eq!((of("tag-7/work/43")["state"].clone(), of("tag-7/work/43")["attached"]["attached"].as_bool()), (Value::Null, Some(true)), "{all:#}");
    // The text: one line per work.
    let text = sb.mascc(&["status", "--all"], &sb.main);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(text.stdout.contains(&format!("{task}: open, reviewer (for Alice; \"Move billing\")")), "{}", text.stdout);

    // Its host ends it: abandoned, no directory attached; a task never seen: null.
    sb.json(&["abort", "--task", task], &sb.main);
    let one = sb.json(&["status", "--task", task, "--repo", sb.main.s()], &sb.base);
    assert_eq!((one["work"]["state"].as_str(), one["work"]["attached"]["attached"].as_bool()), (Some("abandoned"), Some(false)), "{one:#}");
    assert_eq!(sb.json(&["status", "--task", "nobody"], &sb.main)["work"], Value::Null);
    assert_eq!(sb.mascc(&["status", "--task", task, "--all"], &sb.main).code, 1, "one or the other");
    assert_eq!(sb.mascc(&["status", "--repo", sb.main.s()], &sb.main).code, 1, "--repo goes with --task or --all");
}

#[test]
fn prepare_json_gives_its_findings_as_warning_objects() {
    let sb = sandbox();
    let dir = host_checkout(&sb, "attempt-1", &git(&sb.main, &["rev-parse", "main"]));
    let id = attach(&sb, &dir, "session-1", &["--agent", "tag-a"])["id"].as_str().unwrap().to_string();
    let tag = ClaudeAgent::new(&sb, "s1", &dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", &id).env(env::AGENT, "tag-a").env(env::TASK, "session-1");
    tag.read("src/app.py");
    tag.edit("src/app.py", "return a * 2", "return a * 3");
    // The target changes the same lines.
    sb.write_file(&sb.main, "src/app.py", &FILES[0].1.replace("return a * 2", "return a * 4"));
    git(&sb.main, &["commit", "-q", "-am", "the same lines"]);
    let j = sb.json_codes(&["prepare", "--task", "session-1", "--target", "main"], &sb.main, &[1]);
    let (findings, ws) = (j["findings"].as_array().unwrap(), j["warnings"].as_array().unwrap());
    assert_eq!(findings.len(), ws.len(), "one object per finding: {j:#}");
    let w = ws.iter().find(|w| w["kind"] == "ww").unwrap_or_else(|| panic!("{j:#}"));
    assert!(w["id"].as_str().unwrap().starts_with("w-"), "{w:#}");
    assert_eq!((w["severity"].as_str(), w["path"].as_str(), w["label"].as_str()), (Some("conflict"), Some("src/app.py"), Some("changed the same code")), "the target changed its lines: {w:#}");
    // The same check again: the same ids.
    let j2 = sb.json_codes(&["prepare", "--task", "session-1", "--target", "main"], &sb.main, &[1]);
    assert_eq!(j2["warnings"].as_array().unwrap().iter().map(|w| w["id"].clone()).collect::<Vec<_>>(), ws.iter().map(|w| w["id"].clone()).collect::<Vec<_>>());
}

#[test]
fn attaching_a_directory_of_another_task_says_which_attachment_it_closed() {
    let sb = sandbox();
    let dir = host_checkout(&sb, "shared", &git(&sb.main, &["rev-parse", "main"]));
    let first = attach(&sb, &dir, "task-a", &[]);
    assert_eq!(first["replaced"], Value::Null, "{first:#}");
    let base = git(&sb.main, &["rev-parse", "main"]);
    let r = sb.mascc(&["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", "task-b", "--json"], &sb.base);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(v["replaced"], serde_json::json!({ "task": "task-a" }), "{v:#}");
    assert!(r.stderr.contains("task-a") && r.stderr.contains("closed"), "said on stderr: {}", r.stderr);
    // Again for the same task: nothing replaced.
    assert_eq!(attach(&sb, &dir, "task-b", &[])["replaced"], Value::Null);
}
