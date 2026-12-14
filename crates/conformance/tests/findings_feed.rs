//! Conformance: the findings feed (spec/cli.md `findings`, spec/schemas/findings.json). A host reads, from outside any
//! hook, the warnings queued for a work (or for every open work) as the warning objects of `MASCC_ANSWER=full`, with
//! a cursor; reading marks nothing delivered, and the work's next hook still tells its agent.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use serde_json::Value;

const BILLING: &str = "def charge(amount):\n    return amount * 100\n\n\ndef refund(amount):\n    return -charge(amount)\n";
const FILES: &[(&str, &str)] = &[("src/billing.rs", BILLING), ("src/app.py", "def foo(a):\n    return a * 2\n"), ("README.md", "# demo\n")];

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b"]))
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

/// Attach `dir` for `task` at main's tip; the agent of its sessions.
fn attached<'a>(sb: &'a Sandbox, dir: &Path, task: &str, agent: &str) -> ClaudeAgent<'a> {
    let base = git(&sb.main, &["rev-parse", "main"]);
    let r = sb.mascc(&["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", task, "--agent", agent, "--json"], &sb.base);
    assert_eq!(r.code, 0, "attach: {}{}", r.stdout, r.stderr);
    let id = serde_json::from_str::<Value>(&r.stdout).unwrap()["id"].as_str().unwrap().to_string();
    ClaudeAgent::new(sb, agent, dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", &id).env(env::AGENT, agent).env(env::TASK, task).env("MASCC_ANSWER", "full")
}

/// `mascc findings <args> --json`, from outside the repository.
fn findings(sb: &Sandbox, args: &[&str]) -> Value {
    let mut a = vec!["findings"];
    a.extend_from_slice(args);
    a.extend_from_slice(&["--repo", sb.main.s()]);
    sb.json(&a, &sb.base)
}

fn ids(ws: &Value) -> Vec<String> {
    ws.as_array().unwrap().iter().map(|w| w["id"].as_str().unwrap().to_string()).collect()
}

/// SuperTag's case: work B read src/billing.rs at main@A and went idle; another work lands a change to it and main
/// moves. B's feed shows the conflict at once, without B calling prepare or making a call; reading the feed marks
/// nothing delivered, and B's next hook tells its agent the same warning.
#[test]
fn an_idle_attached_work_sees_a_landing_over_what_it_read_in_its_feed() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir_a = host_checkout(&sb, "a", &base);
    let dir_b = host_checkout(&sb, "b", &base);
    let a = attached(&sb, &dir_a, "tag/a", "writer");
    let b = attached(&sb, &dir_b, "tag/b", "reader");
    b.start();
    b.read("src/billing.rs");
    b.edit("src/billing.rs", "return -charge(amount)", "return -charge(amount) - 1");
    a.start();
    a.read("src/billing.rs");
    a.edit("src/billing.rs", "return amount * 100", "return amount * 101");

    // Before the landing: B is told of A's uncommitted change to what it read (its hook would say so); a cursor.
    let before = findings(&sb, &["--task", "tag/b"]);
    assert_eq!(before["task"].as_str(), Some("tag/b"), "{before:#}");
    let cursor = before["cursor"].as_str().unwrap().to_string();
    assert!(before["warnings"].as_array().unwrap().iter().all(|w| w["other"]["state"] == "uncommitted"), "nothing landed yet: {before:#}");

    // A's host lands it: main moves to a commit that changes src/billing.rs.
    let landed = {
        sb.write_file(&sb.main, "src/billing.rs", &BILLING.replace("return amount * 100", "return amount * 101"));
        git(&sb.main, &["commit", "-q", "-am", "A's work"]);
        git(&sb.main, &["rev-parse", "HEAD"])
    };
    let rec = sb.mascc(&["land", "--record", &landed, "--task", "tag/a", "--repo", sb.main.s()], &sb.base);
    assert_eq!(rec.code, 0, "{}{}", rec.stdout, rec.stderr);

    // B's feed shows it right away: a conflict on the file it read, from the landed work.
    let feed = findings(&sb, &["--task", "tag/b", "--since", &cursor]);
    let ws = feed["warnings"].as_array().unwrap();
    let w = ws.iter().find(|w| w["path"] == "src/billing.rs" && w["severity"] == "conflict").unwrap_or_else(|| panic!("a conflict on src/billing.rs: {feed:#}"));
    assert!(w["id"].as_str().unwrap().starts_with("w-"), "{w:#}");
    assert!(w["label"].is_string() && w["kind"].is_string() && w["text"].as_str().is_some_and(|t| !t.is_empty()), "{w:#}");
    assert_eq!((w["other"]["task"].as_str(), w["other"]["state"].as_str()), (Some("tag/a"), Some("landed")), "{w:#}");
    assert!(["interrupt", "digest"].contains(&w["delivery"].as_str().unwrap()), "{w:#}");
    assert_ne!(feed["cursor"].as_str(), Some(cursor.as_str()), "the cursor moved");

    // Reading again changes nothing: the same warnings; after the new cursor, nothing new (an empty list, exit 0).
    let again = findings(&sb, &["--task", "tag/b"]);
    assert!(ids(&again["warnings"]).contains(&w["id"].as_str().unwrap().to_string()), "still queued: {again:#}");
    let cur = feed["cursor"].as_str().unwrap();
    let none = findings(&sb, &["--task", "tag/b", "--since", cur]);
    assert_eq!((none["warnings"].as_array().unwrap().len(), none["gone"].as_array().unwrap().len()), (0, 0), "{none:#}");
    let none_all = findings(&sb, &["--all", "--since", cur]);
    assert_eq!(none_all["works"], serde_json::json!([]), "{none_all:#}");

    // Every open work, grouped by task key: B's, with the same object.
    let all = findings(&sb, &["--all", "--attached"]);
    let works = all["works"].as_array().unwrap();
    let mine = works.iter().find(|g| g["task"] == "tag/b").unwrap_or_else(|| panic!("{all:#}"));
    assert!(mine["warnings"].as_array().unwrap().iter().any(|x| x == w), "the same object: {all:#}");
    assert!(works.iter().all(|g| g["task"] != "tag/a"), "a landed work is not open: {all:#}");

    // The host wakes B with a prompt of its own; B may answer without any tool call, so the prompt's hook delivers the
    // warning (it interrupts), with the same id, and B's next tool call does not repeat it. Then it has left the feed,
    // and --since says so.
    assert_eq!(w["delivery"].as_str(), Some("interrupt"), "{w:#}");
    let woken = b.event("UserPromptSubmit", serde_json::json!({ "prompt": "Main moved; carry on." }));
    let answer: Value = serde_json::from_str(&woken.stdout).unwrap();
    assert!(answer["mascc"]["warnings"].as_array().unwrap().iter().any(|d| d["id"] == w["id"]), "the prompt tells the agent the same warning: {answer:#}");
    assert!(woken.context.contains("src/billing.rs"), "{}", woken.context);
    let told = b.read("README.md");
    let again: Vec<Value> = std::iter::once(&told.pre)
        .chain(told.post.as_ref())
        .filter_map(|r| serde_json::from_str::<Value>(&r.stdout).ok())
        .flat_map(|a| a["mascc"]["warnings"].as_array().cloned().unwrap_or_default())
        .collect();
    assert!(!again.iter().any(|d| d["id"] == w["id"]), "once: {again:#?}");
    let after = findings(&sb, &["--task", "tag/b", "--since", cur]);
    assert!(after["gone"].as_array().unwrap().iter().any(|g| g["id"] == w["id"] && g["why"] == "delivered"), "{after:#}");
    assert!(!ids(&findings(&sb, &["--task", "tag/b"])["warnings"]).contains(&w["id"].as_str().unwrap().to_string()), "no longer queued");
}

#[test]
fn the_feed_of_every_open_work_and_its_usage() {
    let sb = sandbox();
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.start();
    bob.start();
    let empty = findings(&sb, &["--all"]);
    assert_eq!(empty["works"], serde_json::json!([]), "{empty:#}");
    let c0 = empty["cursor"].as_str().unwrap().to_string();
    alice.read("src/app.py");
    alice.edit("src/app.py", "return a * 2", "return a * 3");
    bob.read("src/app.py");
    bob.edit("src/app.py", "return a * 2", "return a * 4");

    // Both are queued a warning about the other's change of the same lines; grouped by work (no task key: null).
    let all = findings(&sb, &["--all", "--since", &c0]);
    let works = all["works"].as_array().unwrap();
    assert!(!works.is_empty(), "{all:#}");
    for g in works {
        assert!(g["task"].is_null() && g["txn_id"].is_i64(), "{g:#}");
        for w in g["warnings"].as_array().unwrap() {
            assert!(["conflict", "awareness"].contains(&w["severity"].as_str().unwrap()), "{w:#}");
            assert!(w["other"]["agent"] == "alice" || w["other"]["agent"] == "bob", "{w:#}");
        }
    }
    // --attached: none here.
    assert_eq!(findings(&sb, &["--all", "--attached"])["works"], serde_json::json!([]));
    // The text: one line per warning, the cursor last.
    let text = sb.mascc(&["findings", "--all"], &sb.main);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(text.stdout.lines().last().unwrap().starts_with("cursor: "), "{}", text.stdout);
    // A task with no work: an empty list.
    let nobody = findings(&sb, &["--task", "nobody"]);
    assert_eq!((nobody["warnings"].as_array().unwrap().len(), nobody["txn_id"].clone()), (0, Value::Null), "{nobody:#}");
    // Usage: one of --task or --all; --attached with --all; a cursor of mascc's.
    for bad in [vec!["findings"], vec!["findings", "--task", "x", "--all"], vec!["findings", "--task", "x", "--attached"], vec!["findings", "--all", "--since", "nope"]] {
        assert_eq!(sb.mascc(&bad, &sb.main).code, 1, "{bad:?}");
    }
}

/// The target moves over lines a work changed: the work can't land as it is, and its feed says so at once (the
/// landing check's finding, queued when the other work landed), before the work calls prepare or makes a call.
#[test]
fn a_landing_over_lines_an_idle_work_changed_is_a_conflict_in_its_feed() {
    let sb = sandbox();
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir_a = host_checkout(&sb, "a", &base);
    let dir_b = host_checkout(&sb, "b", &base);
    let a = attached(&sb, &dir_a, "tag/a", "writer");
    let b = attached(&sb, &dir_b, "tag/b", "reader");
    b.start();
    b.read("src/billing.rs");
    b.edit("src/billing.rs", "return amount * 100", "return amount * 102");
    let cursor = findings(&sb, &["--all"])["cursor"].as_str().unwrap().to_string();
    // A changes the same line, not reading B's change; its host lands it.
    a.start();
    a.read("README.md");
    let landed = {
        sb.write_file(&sb.main, "src/billing.rs", &BILLING.replace("return amount * 100", "return amount * 101"));
        git(&sb.main, &["commit", "-q", "-am", "A's work"]);
        git(&sb.main, &["rev-parse", "HEAD"])
    };
    let rec = sb.mascc(&["land", "--record", &landed, "--task", "tag/a", "--repo", sb.main.s()], &sb.base);
    assert_eq!(rec.code, 0, "{}{}", rec.stdout, rec.stderr);
    let all = findings(&sb, &["--all", "--attached", "--since", &cursor]);
    let g = all["works"].as_array().unwrap().iter().find(|g| g["task"] == "tag/b").unwrap_or_else(|| panic!("B's work: {all:#}"));
    let w = g["warnings"].as_array().unwrap().iter().find(|w| w["path"] == "src/billing.rs").unwrap_or_else(|| panic!("{all:#}"));
    assert_eq!((w["severity"].as_str(), w["delivery"].as_str()), (Some("conflict"), Some("interrupt")), "{w:#}");
    assert!(["landed_over", "cannot_land"].contains(&w["tier"].as_str().unwrap()), "can't land as it is: {w:#}");
}

