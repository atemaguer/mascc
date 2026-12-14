//! Conformance: a work its host holds (`mascc workspace hold --task <key>`, spec/store.md §5.2 "Held"): it waits, for
//! a person most often, with its work uncommitted. While held, its lease does not expire (its write locks and its
//! task's reservation stay), an attached work is not abandoned for idleness, and other agents' warnings and `status`
//! say it is paused and why, never that it may not land. `workspace resume`, or the next hook event of its sessions
//! that shows its agent working (not a Stop), resumes it; `--until` ends the hold by itself, and the normal rules apply
//! from then.
//!
//! The clock is set per hook event and per command (MASCC_NOW).

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::*;
use serde_json::{json, Value};

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
/// A fixed "now" for the start of each scenario: Date.UTC(2026, 10, 2, 9, 0, 0).
const T0: i64 = 1_793_610_000_000;

const FILES: &[(&str, &str)] = &[("README.md", "# demo\n"), ("notes.md", "one\ntwo\nthree\nfour\nfive\nsix\n")];

fn at(sb: &Sandbox, t: i64) {
    sb.set_env(env::NOW, t.to_string());
}

fn txn_of(sb: &Sandbox, wt: &Path) -> i64 {
    sb.sql("SELECT id FROM txn_workspace WHERE locator = ? AND status = 'open' ORDER BY id DESC", &[json!(wt.s())])[0]["id"].as_i64().unwrap()
}

fn lease_of(sb: &Sandbox, txn: i64) -> Value {
    sb.json(cmd::STATUS, &sb.main)["leases"].as_array().unwrap().iter().find(|l| l["txnId"] == json!(txn)).cloned().unwrap_or(Value::Null)
}

fn events(sb: &Sandbox, txn: i64) -> Vec<(String, Value)> {
    sb.sql("SELECT kind, detail_json AS d FROM txn_event WHERE txn_id = ? AND kind IN ('hold', 'resume', 'expire', 'abort') ORDER BY id", &[json!(txn)])
        .into_iter()
        .map(|e| (e["kind"].as_str().unwrap().to_string(), e["d"].as_str().map(|d| serde_json::from_str(d).unwrap()).unwrap_or(Value::Null)))
        .collect()
}

fn kinds(sb: &Sandbox, txn: i64) -> Vec<String> {
    events(sb, txn).into_iter().map(|e| e.0).collect()
}

/// A PreToolUse alone (the tool never runs): the permission decision for an Edit of `rel`.
fn edit_decision(a: &ClaudeAgent, rel: &str, id: &str) -> Option<Value> {
    let file = a.cwd.join(rel);
    let r = a.sb.hook(&json!({
        "session_id": a.session, "transcript_path": a.transcript.s(), "cwd": a.cwd.s(), "hook_event_name": "PreToolUse",
        "tool_name": "Edit", "tool_input": {"file_path": file.s(), "old_string": "#", "new_string": "##"}, "tool_use_id": id,
    }));
    r.output.as_ref().and_then(|o| o.get("permissionDecision")).cloned()
}

fn hold(sb: &Sandbox, args: &[&str]) -> Value {
    let mut a = vec!["workspace", "hold"];
    a.extend_from_slice(args);
    a.push("--json");
    sb.json(&a, &sb.main)
}

/// README.md is locked for 2h after its writer's last activity; the lease is 10m: only an expiry releases it early.
fn sandbox() -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    local_policy(&sb, &json!({"warn": {"relevance": "lines"}, "lease": {"ttl": "10m"}, "path_rules": [{"paths": ["README.md"], "on_conflict": "deny", "lease_ttl": "2h"}]}));
    sb
}

#[test]
fn a_held_work_keeps_its_locks_past_the_ttl_and_others_are_told_it_is_paused() {
    let sb = sandbox();
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice").env(env::TASK, "t-alice");
    let bob = ClaudeAgent::new(&sb, "sess-bob", sb.wt("b")).env(env::AGENT, "bob");
    at(&sb, T0);
    alice.edit("README.md", "# demo", "# alice");
    alice.edit("notes.md", "one", "ONE");
    let id = txn_of(&sb, &sb.wt("a"));
    // Alice asks a person a question: her turn ends, and her host holds her work.
    at(&sb, T0 + 2 * MIN);
    alice.stop();
    let h = hold(&sb, &["--task", "t-alice", "--reason", "waiting on Alice"]);
    assert_eq!(json!({"task": h["task"], "txnId": h["txnId"], "held": h["held"], "reason": h["reason"], "until": h["until"]}), json!({"task": "t-alice", "txnId": id, "held": true, "reason": "waiting on Alice", "until": null}));
    // A Stop that comes after the hold (the host's order of events) does not resume it.
    alice.stop();

    // Three hours later, long past the 10 minutes of the lease: still active, nothing expired, the lock held.
    at(&sb, T0 + 3 * HOUR);
    let lease = lease_of(&sb, id);
    assert_eq!(lease["state"], "active", "{lease:#}");
    assert_eq!(lease["paused"]["reason"], "waiting on Alice", "{lease:#}");
    let text = lease["paused"]["text"].as_str().unwrap();
    assert!(text.starts_with("alice ") && text.ends_with(" is paused: waiting on Alice"), "{text}");
    assert_eq!(kinds(&sb, id), vec!["hold"], "no expire");
    assert_eq!(edit_decision(&bob, "README.md", "toolu_hold_bob_1"), Some(json!("deny")), "alice still holds the lock");
    let denied = bob.edit("README.md", "# demo", "# bob");
    let reason = denied.pre.output.as_ref().and_then(|o| o.get("permissionDecisionReason")).and_then(Value::as_str).unwrap_or_default().to_string();
    assert!(denied.denied && reason.contains("(paused: waiting on Alice)"), "the lock's holder is paused, not gone: {reason}");

    // Bob changes a line alice changed: his warning says her work is paused, and why.
    let w = bob.edit("notes.md", "one", "uno");
    let told = format!("{}\n{}", w.pre.context, w.post.as_ref().map(|p| p.context.clone()).unwrap_or_default());
    assert!(told.contains("is paused: waiting on Alice"), "{told}");
    assert!(!told.contains("still being worked on") && !told.contains("not worked on now") && !told.contains("may not land"), "{told}");

    // status names it as paused, and so does status --task (as data too).
    let st = sb.mascc(cmd::STATUS, &sb.main);
    assert!(st.stdout.lines().any(|l| l.contains("alice") && l.contains("is paused: waiting on Alice")), "{}", st.stdout);
    let one = sb.json(&["status", "--task", "t-alice", "--json"], &sb.main);
    assert_eq!(one["work"]["paused"]["reason"], "waiting on Alice", "{one:#}");
    let line = sb.mascc(&["status", "--task", "t-alice"], &sb.main).stdout;
    assert!(line.contains("paused: waiting on Alice"), "{line}");

    // Her host resumes it: the TTL starts again, and the normal rules apply.
    let r = sb.json(&["workspace", "resume", "--task", "t-alice", "--json"], &sb.main);
    assert_eq!(r["resumed"], json!(true), "{r:#}");
    assert_eq!(sb.json(&["workspace", "resume", "--task", "t-alice", "--json"], &sb.main)["resumed"], json!(false), "not held any more");
    assert_eq!(lease_of(&sb, id)["paused"], Value::Null);
    at(&sb, T0 + 3 * HOUR + 9 * MIN);
    assert_eq!(lease_of(&sb, id)["state"], "active");
    at(&sb, T0 + 3 * HOUR + 11 * MIN);
    assert_eq!(lease_of(&sb, id)["state"], "expired", "ten minutes after the resume");
    let ev = events(&sb, id);
    assert_eq!(ev.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), vec!["hold", "resume", "expire"]);
    assert_eq!(ev[1].1, json!({"explicit": true}));
}

#[test]
fn the_next_event_of_the_work_resumes_it() {
    let sb = sandbox();
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice").env(env::TASK, "t-alice");
    at(&sb, T0);
    alice.edit("README.md", "# demo", "# alice");
    let id = txn_of(&sb, &sb.wt("a"));
    hold(&sb, &["--task", "t-alice", "--reason", "waiting on Alice"]);
    // The person answers an hour later: the agent's next prompt resumes the work, without its host saying so.
    at(&sb, T0 + HOUR);
    alice.event("UserPromptSubmit", json!({"prompt": "yes, go on"}));
    let ev = events(&sb, id);
    assert_eq!(ev.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), vec!["hold", "resume"], "{ev:?}");
    assert_eq!(ev[1].1, json!({"explicit": false, "event": "UserPromptSubmit"}));
    assert_eq!(lease_of(&sb, id)["paused"], Value::Null);
    // Not held any more: its lease runs out ten minutes after its last event.
    at(&sb, T0 + HOUR + 11 * MIN);
    assert_eq!(lease_of(&sb, id)["state"], "expired");
}

#[test]
fn a_hold_until_ends_by_itself_and_the_normal_rules_apply_from_then() {
    let sb = sandbox();
    let alice = ClaudeAgent::new(&sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice").env(env::TASK, "t-alice");
    let bob = ClaudeAgent::new(&sb, "sess-bob", sb.wt("b")).env(env::AGENT, "bob");
    at(&sb, T0);
    alice.edit("README.md", "# demo", "# alice");
    let id = txn_of(&sb, &sb.wt("a"));
    let h = hold(&sb, &["--task", "t-alice", "--until", "1h"]);
    assert_eq!(h["until"], json!(T0 + HOUR));
    assert_eq!(h["reason"], Value::Null);
    at(&sb, T0 + 59 * MIN);
    let lease = lease_of(&sb, id);
    assert_eq!((lease["state"].as_str(), lease["paused"]["until"].as_i64()), (Some("active"), Some(T0 + HOUR)), "{lease:#}");
    assert!(lease["paused"]["text"].as_str().unwrap().ends_with(" is paused"), "{lease:#}");
    assert_eq!(edit_decision(&bob, "README.md", "toolu_until_bob_1"), Some(json!("deny")));
    // The hour has passed: its lease ran out long ago, so it expires at the first process that notices.
    at(&sb, T0 + HOUR + 1);
    let lease = lease_of(&sb, id);
    assert_eq!((lease["state"].as_str(), &lease["paused"]), (Some("expired"), &Value::Null), "{lease:#}");
    assert_eq!(kinds(&sb, id), vec!["hold", "expire"]);
    assert_eq!(edit_decision(&bob, "README.md", "toolu_until_bob_2"), None, "the expiry released the lock");
}

#[test]
fn hold_and_resume_refuse_what_they_cannot_do() {
    let sb = sandbox();
    let no = |args: &[&str]| {
        let r = sb.mascc(args, &sb.main);
        assert_eq!(r.code, 2, "{args:?}: {}{}", r.stdout, r.stderr);
        r.stderr
    };
    assert!(no(&["workspace", "hold", "--task", "nobody"]).contains("no open work for task nobody"));
    assert!(no(&["workspace", "resume", "--task", "nobody"]).contains("no open work for task nobody"));
    assert!(no(&["workspace", "hold"]).contains("--task is required"));
    assert!(no(&["workspace", "hold", "--task", "x", "--until", "soon"]).contains("--until"));
    assert!(no(&["workspace", "resume", "--task", "x", "--reason", "r"]).contains("go with hold"));
}

/// A host's checkout of `commit`: the repository's files at that commit, in a fresh git repository of its own.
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

#[test]
fn a_held_attached_work_is_not_abandoned_until_its_hold_ends() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["b"]));
    local_policy(&sb, &json!({"warn": {"relevance": "lines"}, "lease": {"abandon_attached_after": "1h"}}));
    let base = git(&sb.main, &["rev-parse", "main"]);
    let dir = host_checkout(&sb, "s1", &base);
    at(&sb, T0);
    let r = sb.mascc(&["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", "session-1", "--agent", "Builder", "--title", "Add a glossary"], &sb.base);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let id = r.stdout.trim().to_string();
    let builder = ClaudeAgent::new(&sb, "s1", &dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", &id).env(env::AGENT, "Builder").env(env::TASK, "session-1");
    builder.edit("notes.md", "one", "ONE");
    let txn = sb.sql("SELECT id FROM txn WHERE workspace_id = ? AND status = 'open'", &[json!(id)])[0]["id"].as_i64().unwrap();
    let status = || sb.sql("SELECT status FROM txn WHERE id = ?", &[json!(txn)])[0]["status"].as_str().unwrap().to_string();
    // Held from outside the repository, as for prepare, land and abort: --repo.
    let r = sb.mascc(&["workspace", "hold", "--task", "session-1", "--repo", sb.main.s(), "--reason", "waiting on Alice"], &sb.base);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("paused: waiting on Alice"), "{}", r.stdout);

    // Another agent's warning names it by its labels, as paused.
    let bob = ClaudeAgent::new(&sb, "sess-bob", sb.wt("b")).env(env::AGENT, "bob");
    at(&sb, T0 + 5 * MIN);
    let w = bob.edit("notes.md", "one", "uno");
    let told = format!("{}\n{}", w.pre.context, w.post.as_ref().map(|p| p.context.clone()).unwrap_or_default());
    assert!(told.contains("Builder (\"Add a glossary\") is paused: waiting on Alice"), "{told}");

    // Three hours: past lease.abandon_attached_after (1h), still open.
    at(&sb, T0 + 3 * HOUR);
    sb.mascc(&["workspace", "list"], &sb.main);
    assert_eq!(status(), "open");
    let st = sb.mascc(cmd::STATUS, &sb.main).stdout;
    assert!(st.contains("Builder (\"Add a glossary\") is paused: waiting on Alice"), "{st}");

    // Held again, for 2 hours at most: then idle from the hold's end, abandoned an hour later.
    let r = sb.mascc(&["workspace", "hold", "--task", "session-1", "--repo", sb.main.s(), "--until", "2h"], &sb.base);
    assert_eq!(r.code, 0, "{}", r.stderr);
    at(&sb, T0 + 5 * HOUR + 59 * MIN);
    sb.mascc(&["workspace", "list"], &sb.main);
    assert_eq!(status(), "open", "an hour after the hold's end is not over yet");
    at(&sb, T0 + 6 * HOUR + MIN);
    sb.mascc(&["workspace", "list"], &sb.main);
    assert_eq!(status(), "aborted");
}
