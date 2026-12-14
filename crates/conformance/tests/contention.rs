//! Conformance: contention management in the landing gate: a landing waits
//! (deferred, exit 3) on a dirty read instead of being rejected, bounded by max_wait and the wait-for graph; and
//! reservations give a repeatedly rejected task priority on its files.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::scenario::commit_all;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Map, Value};

const APP: &str = "RATE = 3\n\n\ndef foo(a):\n    return a * RATE\n\n\ndef bar():\n    return foo(1) + foo(2)\n";
const FILES: &[(&str, &str)] = &[
    ("src/app.py", APP),
    ("src/util.py", "from app import foo\n\n\ndef triple(x):\n    return foo(x) * 3\n"),
    ("src/more.py", "from app import bar\n\n\ndef quad():\n    return bar() * 4\n"),
];

fn edit_env(sb: &Sandbox, session: &str, wt: &Path, rel: &str, from: &str, to: &str, env: &[(&str, &str)]) -> CallResult {
    let mut a = ClaudeAgent::new(sb, session, wt);
    for (k, v) in env {
        a = a.env(k, v);
    }
    a.edit(rel, from, to)
}

fn edit(sb: &Sandbox, session: &str, wt: &Path, rel: &str, from: &str, to: &str) -> CallResult {
    edit_env(sb, session, wt, rel, from, to, &[])
}

fn read(sb: &Sandbox, session: &str, wt: &Path, rel: &str) -> CallResult {
    ClaudeAgent::new(sb, session, wt).read(rel)
}

fn start(sb: &Sandbox, session: &str, wt: &Path) -> HookResult {
    ClaudeAgent::new(sb, session, wt).start()
}

/// These scenarios change foo's signature without updating every call on main, to test waits for dirty reads;
/// write_skew's outgoing direction (the second lander) would reject those landings first.
fn policy_gate(sb: &Sandbox, contention: Value, gate: Value) {
    let mut rest: Map<String, Value> = contention.as_object().cloned().unwrap_or_default();
    let dirty_reads = rest.remove("dirty_reads");
    let mut landing = gate.as_object().cloned().unwrap_or_default();
    landing.insert("contention".into(), Value::Object(rest));
    let mut rules = json!({ "write_skew": ["error", { "direction": "incoming" }] });
    if let Some(d) = dirty_reads.filter(|d| !d.is_null()) {
        rules["dirty_read"] = json!(["error", { "contention": d }]);
    }
    write_local_policy(sb, &json!({ "warn": { "enabled": true }, "landing": landing, "rules": rules }));
}

fn policy(sb: &Sandbox, contention: Value) {
    policy_gate(sb, contention, json!({ "reads": "read-committed" }));
}

/// `land --json <args>`: the exit code and the first result.
fn land(sb: &Sandbox, cwd: &Path, args: &[&str]) -> (i32, Value) {
    let out = sb.mascc(&argv![cmd::LAND, "--json", args], cwd);
    assert!(
        [land::exit::LANDED, land::exit::REJECTED, land::exit::DEFERRED].contains(&out.code),
        "exit {}: {}",
        out.code,
        out.stderr
    );
    let j: Value = serde_json::from_str(&out.stdout).unwrap_or_else(|_| panic!("no JSON: {}", out.stdout));
    (out.code, j["results"][0].clone())
}

fn land_r(sb: &Sandbox, cwd: &Path) -> Value {
    land(sb, cwd, &[]).1
}

fn result(r: &Value) -> &str {
    r["result"].as_str().unwrap_or_default()
}

fn reason(r: &Value) -> &str {
    r["reason"].as_str().unwrap_or_default()
}

fn len(v: &Value) -> usize {
    v.as_array().map(Vec::len).unwrap_or(0)
}

fn blocking(r: &Value) -> Vec<Value> {
    r["blocking"].as_array().cloned().unwrap_or_default()
}

fn kinds_and_messages(r: &Value) -> String {
    to_json(&Value::Array(blocking(r).iter().map(|f| json!([f["kind"], f["message"]])).collect()))
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

/// alice adapts to bob's uncommitted signature change to foo, which she was told about, and commits first.
fn dirty_read_setup(sb: &Sandbox) {
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    start(sb, "alice", &a);
    start(sb, "bob", &b);
    read(sb, "alice", &a, "src/app.py");
    edit(sb, "bob", &b, "src/app.py", "def foo(a):", "def foo(a, factor):");
    edit(sb, "alice", &a, "src/util.py", "return foo(x) * 3", "return foo(x) * 3\n\n\ndef twice(x):\n    return foo(foo(x, 2), 2)");
    commit_all(&a, "alice");
}

// ---------------------------------------------------------------- stall on dirty reads

// TS: 'deferred while the sender is open; lands without recovery once it has landed'
#[test]
fn stall_deferred_while_the_sender_is_open_lands_without_recovery_once_it_has_landed() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "dirty_reads": "stall" }));
    dirty_read_setup(&sb);
    let (code, first) = land(&sb, &sb.wt("a"), &[]);
    assert_eq!(code, land::exit::DEFERRED, "exit 3: deferred");
    assert_eq!(result(&first), land::DEFERRED);
    assert_eq!(len(&first["waitsFor"]), 1);
    assert!(
        re(r"^waiting for txn #\d+ to land: your change uses foo \(signature\) uncommitted change \(dirty read\)$").is_match(reason(&first)),
        "{}",
        reason(&first)
    );
    let text = sb.mascc(cmd::LAND, sb.wt("a"));
    assert_eq!(text.code, land::exit::DEFERRED);
    assert!(
        re(r"DEFERRED: waiting for txn #\d+ to land.*land again once txn #\d+ lands \(or use --wait\)").is_match(&text.stdout),
        "{}",
        text.stdout
    );
    let rows = sb.sql("SELECT cause, waits_for_json FROM commit_rec WHERE result = 'deferred'", &[]);
    assert_eq!(rows.len(), 2);
    let waits: Value = serde_json::from_str(rows[0]["waits_for_json"].as_str().unwrap()).unwrap();
    assert_eq!(stable(&waits), stable(&first["waitsFor"]));

    commit_all(sb.wt("b"), "bob");
    assert_eq!(result(&land_r(&sb, &sb.wt("b"))), land::LANDED);
    // alice didn't rebase or re-read: the notice told her bob's foo, which is what landed
    let second = land_r(&sb, &sb.wt("a"));
    assert_eq!(result(&second), land::LANDED, "{}", serde_json::to_string_pretty(&second).unwrap());
    assert!(git(&sb.main, &["show", "main:src/util.py"]).contains("foo(foo(x, 2), 2)"));
}

// TS: 'a notice that arrives after the dependent write did not inform it: still a write skew once the sender lands (found by the benchmark)'
#[test]
fn stall_a_notice_that_arrives_after_the_dependent_write_did_not_inform_it_still_a_write_skew_once_the_sender_lands() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "dirty_reads": "stall" }));
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    start(&sb, "alice", &a);
    start(&sb, "bob", &b);
    read(&sb, "alice", &a, "src/app.py");
    edit(&sb, "alice", &a, "src/util.py", "return foo(x) * 3", "return foo(x) * 3\n\n\ndef twice(x):\n    return foo(foo(x))"); // old arity
    edit(&sb, "bob", &b, "src/app.py", "def foo(a):", "def foo(a, factor):");
    read(&sb, "alice", &a, "src/more.py"); // the notice about bob's foo is delivered now, after her write
    edit(&sb, "alice", &a, "src/util.py", "return foo(x) * 3\n", "return foo(x) * 3  # triple\n"); // a later, unrelated edit
    commit_all(&a, "alice");
    commit_all(&b, "bob");
    assert_eq!(result(&land_r(&sb, &b)), land::LANDED);
    let res = land_r(&sb, &a);
    assert_eq!(result(&res), land::REJECTED, "{}", serde_json::to_string_pretty(&res).unwrap());
    assert!(blocking(&res).iter().any(|f| f["kind"] == finding::WRITE_SKEW || f["kind"] == finding::STALE_READ));
}

// TS: 'rules.dirty_read contention "reject" rejects as before'
#[test]
fn stall_rules_dirty_read_contention_reject_rejects_as_before() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "dirty_reads": "reject" }));
    dirty_read_setup(&sb);
    let (code, res) = land(&sb, &sb.wt("a"), &[]);
    assert_eq!(code, land::exit::REJECTED);
    assert_eq!(result(&res), land::REJECTED);
    let kinds: Vec<Value> = blocking(&res).iter().map(|f| f["kind"].clone()).collect();
    assert_eq!(kinds, [json!(finding::DIRTY_READ)]);
}

// TS: 'an abandoned sender ends the wait: the dirty read drops below the threshold'
#[test]
fn stall_an_abandoned_sender_ends_the_wait_the_dirty_read_drops_below_the_threshold() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "dirty_reads": "stall" }));
    dirty_read_setup(&sb);
    assert_eq!(result(&land_r(&sb, &sb.wt("a"))), land::DEFERRED);
    sb.mascc(&argv![cmd::DROP, "--reason", "bob gave up"], sb.wt("b"));
    let res = land_r(&sb, &sb.wt("a"));
    assert_ne!(result(&res), land::DEFERRED);
    assert!(
        !blocking(&res).iter().any(|f| f["kind"] == finding::DIRTY_READ && f["severity"] == "high"),
        "{}",
        serde_json::to_string_pretty(&res["blocking"]).unwrap()
    );
}

// TS: 'an aborted sender being redone in the same workspace (abort --redo) is waited for, not rejected; a plain abort ends that'
#[test]
fn stall_an_aborted_sender_being_redone_in_the_same_workspace_is_waited_for_not_rejected_a_plain_abort_ends_that() {
    // Found by the maximal-landing sweep: a long-lived agent's aborted attempt continued as a new transaction on the
    // same branch, and the reader's dirty read of the aborted one was rejected, costing it a recovery.
    for release in [false, true] {
        let sb = Sandbox::with(RepoOptions::new().files(FILES));
        // The read-set gate: once the redo lands, alice's line agrees with it. (read-committed can't credit a notice
        // from the aborted attempt, whatever the redo landed.)
        policy_gate(&sb, json!({ "dirty_reads": "stall" }), json!({ "reads": "read-set" }));
        dirty_read_setup(&sb);
        let (a, b) = (sb.wt("a"), sb.wt("b"));
        commit_all(&b, "bob: foo signature");
        let redo: &[&str] = if release { &[] } else { &["--redo"] };
        sb.mascc(&argv![cmd::DROP, "--reason", "redo", redo], &b);
        let first = land_r(&sb, &a);
        if release {
            assert_eq!(result(&first), land::REJECTED, "{}", reason(&first));
            continue;
        }
        assert_eq!(result(&first), land::DEFERRED, "{}", reason(&first));
        assert!(re(r"waiting for the redo of aborted txn #\d+ \(b\)").is_match(reason(&first)), "{}", reason(&first));
        git(&b, &["reset", "-q", "--hard", "main"]);
        edit(&sb, "bob", &b, "src/app.py", "def foo(a):", "def foo(a, factor):"); // the redo: a new transaction on b
        let second = land_r(&sb, &a);
        assert_eq!(result(&second), land::DEFERRED);
        assert!(re(r"waiting for txn #\d+ \(b, redoing aborted txn #\d+\)").is_match(reason(&second)), "{}", reason(&second));
        assert_eq!(len(&second["waitsFor"]), 1);
        commit_all(&b, "bob: foo signature, redone");
        let bob = land_r(&sb, &b);
        assert_eq!(result(&bob), land::LANDED, "{}", kinds_and_messages(&bob));
        let alice = land_r(&sb, &a);
        assert_eq!(result(&alice), land::LANDED, "{}", kinds_and_messages(&alice));
    }
}

// TS: 'a wait longer than max_wait falls back to rejection; --no-defer rejects at once'
#[test]
fn stall_a_wait_longer_than_max_wait_falls_back_to_rejection_no_defer_rejects_at_once() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "dirty_reads": "stall", "max_wait": "1s" }));
    dirty_read_setup(&sb);
    assert_eq!(result(&land_r(&sb, &sb.wt("a"))), land::DEFERRED, "the first deferral starts the streak");
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(result(&land_r(&sb, &sb.wt("a"))), land::REJECTED, "the streak is already older than max_wait");
    policy(&sb, json!({ "dirty_reads": "stall" }));
    assert_eq!(result(&land(&sb, &sb.wt("a"), &["--no-defer"]).1), land::REJECTED);
}

// TS: 'a deferral that would close a cycle in the wait-for graph is a rejection'
#[test]
fn stall_a_deferral_that_would_close_a_cycle_in_the_wait_for_graph_is_a_rejection() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "dirty_reads": "stall" }));
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    start(&sb, "alice", &a);
    start(&sb, "bob", &b);
    read(&sb, "alice", &a, "src/app.py");
    read(&sb, "bob", &b, "src/app.py");
    // each changes one signature, uncommitted, and adapts to the other's
    edit(&sb, "bob", &b, "src/app.py", "def foo(a):", "def foo(a, factor):");
    edit(&sb, "alice", &a, "src/app.py", "def bar():", "def bar(n):");
    edit(&sb, "alice", &a, "src/util.py", "return foo(x) * 3", "return foo(x, 3) * 3");
    edit(&sb, "bob", &b, "src/more.py", "return bar() * 4", "return bar(1) * 4");
    commit_all(&a, "alice");
    commit_all(&b, "bob");
    let ra = land_r(&sb, &a);
    assert_eq!(result(&ra), land::DEFERRED, "{}", serde_json::to_string_pretty(&ra).unwrap());
    let rb = land_r(&sb, &b);
    assert_eq!(result(&rb), land::REJECTED, "bob waiting for alice would deadlock: alice waits for bob");
    assert!(blocking(&rb).iter().any(|f| f["kind"] == finding::DIRTY_READ));
}

// TS: 'land --all retries deferred landings after a pass that landed'
#[test]
fn stall_land_all_retries_deferred_landings_after_a_pass_that_landed() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "dirty_reads": "stall" }));
    dirty_read_setup(&sb);
    commit_all(sb.wt("b"), "bob");
    // --all: alice's branch is older, so she goes first and is deferred; bob lands; the next pass lands alice.
    let all = sb.mascc(&argv![cmd::LAND, "--all"], &sb.main);
    assert_eq!(all.code, 0, "{}{}", all.stdout, all.stderr);
    assert!(all.stdout.contains("2/2 landed"), "{}", all.stdout);
}

// TS: 'land --wait returns once the sender lands'
#[test]
fn stall_land_wait_returns_once_the_sender_lands() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy(&sb, json!({ "dirty_reads": "stall" }));
    dirty_read_setup(&sb);
    let (program, pre) = sb.bin.split_first().expect("a mascc command");
    let waiting = Command::new(program)
        .args(pre)
        .args(argv![cmd::LAND, "--wait", "--poll", "50", "--json"])
        .current_dir(sb.wt("a"))
        .env_clear()
        .envs(sb.process_env(&[]))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mascc land --wait");
    std::thread::sleep(Duration::from_millis(1500)); // let it defer at least once
    commit_all(sb.wt("b"), "bob");
    assert_eq!(result(&land_r(&sb, &sb.wt("b"))), land::LANDED);
    let done = waiting.wait_with_output().expect("mascc land --wait");
    let out = String::from_utf8_lossy(&done.stdout).into_owned();
    assert_eq!(done.status.code().unwrap_or(-1), 0, "{out}");
    let j: Value = serde_json::from_str(&out).unwrap_or_else(|_| panic!("no JSON: {out}"));
    assert_eq!(j["results"][0]["result"], land::LANDED);
}

// ---------------------------------------------------------------- starvation reservations

/// alice and bob change the same line of app.py; bob lands first, so alice is rejected (ww).
fn reject_alice(sb: &Sandbox, env: &[(&str, &str)]) -> Value {
    let (a, b) = (sb.wt("a"), sb.wt("b"));
    edit_env(sb, "alice", &a, "src/app.py", "RATE = 3", "RATE = 5", env);
    commit_all(&a, "alice");
    edit(sb, "bob", &b, "src/app.py", "RATE = 3", "RATE = 4");
    commit_all(&b, "bob");
    assert_eq!(result(&land_r(sb, &b)), land::LANDED);
    let res = land_r(sb, &a);
    assert_eq!(result(&res), land::REJECTED);
    res
}

fn three() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b", "c"]))
}

// TS: 'after n rejections a task reserves its files; others touching them wait until it lands'
#[test]
fn starvation_after_n_rejections_a_task_reserves_its_files_others_touching_them_wait_until_it_lands() {
    let sb = three();
    policy_gate(&sb, json!({ "starvation_after": 1 }), json!({}));
    let rej = reject_alice(&sb, &[]);
    assert_eq!(rej["reserved"], json!(["src/app.py"]));
    let text = sb.mascc(cmd::LAND, sb.wt("a")).stdout;
    assert!(re(r"priority {4}after repeated rejections, src/app\.py is reserved").is_match(&text), "{text}");

    // carol's disjoint change to app.py would move the target under alice's retry: deferred
    let (a, c) = (sb.wt("a"), sb.wt("c"));
    edit(&sb, "carol", &c, "src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(7)");
    commit_all(&c, "carol");
    let c1 = land_r(&sb, &c);
    assert_eq!(result(&c1), land::DEFERRED);
    assert!(re(r"src/app\.py is reserved for txn #\d+, after 2 rejections").is_match(reason(&c1)), "{}", reason(&c1));

    // alice recovers (rebase, resolve) and lands, which ends the reservation
    if !git_ok(&a, &["rebase", "-q", "main"]) {
        std::fs::write(a.join("src/app.py"), APP.replacen("RATE = 3", "RATE = 9", 1)).unwrap();
        git(&a, &["add", "-A"]);
        git(&a, &["-c", "core.editor=true", "rebase", "--continue"]);
    }
    read(&sb, "alice", &a, "src/app.py");
    let a2 = land_r(&sb, &a);
    assert_eq!(result(&a2), land::LANDED, "{}", serde_json::to_string_pretty(&a2).unwrap());
    assert_ne!(result(&land_r(&sb, &c)), land::DEFERRED, "the reservation ended when alice landed");
}

// TS: 'a task (MASCC_TASK) keeps its reservation across abort --redo; a plain abort ends it'
#[test]
fn starvation_a_task_mascc_task_keeps_its_reservation_across_abort_redo_a_plain_abort_ends_it() {
    let sb = three();
    policy_gate(&sb, json!({ "starvation_after": 1, "reservation_grace": "10m" }), json!({}));
    let task: &[(&str, &str)] = &[(env::TASK, "task-7")];
    reject_alice(&sb, task);
    let (a, c) = (sb.wt("a"), sb.wt("c"));
    // the orchestrator abandons alice's attempt to redo it: the reservation outlives the transaction (grace)
    let out = sb.mascc(&argv![cmd::DROP, "--redo", "--reason", "redo"], &a).stdout;
    assert!(re(r"(?m)aborted; write locks released; reservation kept for the redo$").is_match(&out), "{out}");
    edit(&sb, "carol", &c, "src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(7)");
    commit_all(&c, "carol");
    let c1 = land_r(&sb, &c);
    assert_eq!(result(&c1), land::DEFERRED);
    assert!(re(r"reserved for a task being redone \(task task-7\)").is_match(reason(&c1)), "{}", reason(&c1));
    assert_eq!(c1["waitsFor"], json!([]));

    // …the redo opens a new transaction of the same task; then the orchestrator gives up on it
    edit_env(&sb, "alice", &a, "src/util.py", "return foo(x) * 3", "return foo(x) * 6", task);
    let out = sb.mascc(&argv![cmd::DROP, "--reason", "given up"], &a).stdout;
    assert!(out.contains("reservation released"), "{out}");
    assert_ne!(result(&land_r(&sb, &c)), land::DEFERRED);
}

// TS: 'a task whose work is already on the target ("nothing to land") gives up its reservation'
#[test]
fn starvation_a_task_whose_work_is_already_on_the_target_nothing_to_land_gives_up_its_reservation() {
    let sb = three();
    policy_gate(&sb, json!({ "starvation_after": 1 }), json!({}));
    reject_alice(&sb, &[]);
    let (a, c) = (sb.wt("a"), sb.wt("c"));
    git(&a, &["reset", "-q", "--hard", "main"]); // her redo turned out to be already on main
    let empty = land_r(&sb, &a);
    assert!(reason(&empty).starts_with("nothing to land"), "{}", reason(&empty));
    edit(&sb, "carol", &c, "src/app.py", "return foo(1) + foo(2)", "return foo(1) + foo(7)");
    commit_all(&c, "carol");
    assert_ne!(result(&land_r(&sb, &c)), land::DEFERRED);
}

// TS: 'off by default'
#[test]
fn starvation_off_by_default() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    policy_gate(&sb, json!({}), json!({}));
    assert_eq!(reject_alice(&sb, &[])["reserved"], json!([]));
}
