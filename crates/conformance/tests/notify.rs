//! Conformance: `mascc check --warn` turns findings into warnings queued for the live agent sessions of the affected
//! work (real workspaces, real merges, payloads through the hook); the store's notification table, read-only, shows
//! what was queued, and the hook delivers it at the agent's next tool call.

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const APP: &str = "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n";
const UTIL: &str = "from app import foo\n\nRATE = 3\n\n\ndef triple_foo(x):\n    return foo(x) * RATE\n";
const FILES: &[(&str, &str)] = &[("src/app.py", APP), ("src/util.py", UTIL), ("README.md", "# demo\n")];

fn warn_args() -> Vec<String> {
    argv![cmd::CHECK, "--all", "--warn"]
}

/// Stale reads rated by the lines read (these tests are about delivery, not about symbol-aware severity).
fn lines_policy() -> Value {
    policy_json(&[(policy::STALE_READS, json!("lines"))])
}

/// A sandbox where mascc only advises bringing main in (these tests are about the advice, and about history after the
/// agents' own merges: mascc must not merge main into the workspaces itself).
fn sandbox(policy: Option<Value>) -> Sandbox {
    let mut o = RepoOptions::new().files(FILES).env(env::SYNC, "advise");
    if let Some(p) = policy {
        o = o.policy(p);
    }
    Sandbox::with(o)
}

fn matches(pattern: &str, text: &str) -> bool {
    Regex::new(pattern).unwrap_or_else(|e| panic!("regex {pattern}: {e}")).is_match(text)
}

/// A string's length as JavaScript counts it (UTF-16 code units).
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Warnings queued by `check --warn` (the hook queues live ones of its own).
fn queued(sb: &Sandbox) -> Vec<Value> {
    sb.sql("SELECT * FROM notification WHERE dedupe_key LIKE 'check:%' ORDER BY id", &[])
}

fn message(n: &Value) -> &str {
    n["message"].as_str().expect("a message")
}

fn commit_and_integrate(sb: &Sandbox, wt: &std::path::Path, branch: &str, msg: &str) -> String {
    git(wt, &["add", "-A"]);
    git(wt, &["commit", "-q", "-m", msg]);
    git(&sb.main, &["merge", "-q", "--no-edit", branch]);
    git(&sb.main, &["rev-parse", "HEAD"])
}

/// alice reads util.py and edits app.py in wt-a; bob changes util.py L3 in wt-b and integrates first.
fn stale_read(sb: &Sandbox, read_input: Value) -> (ClaudeAgent<'_>, String) {
    let alice = ClaudeAgent::new(sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(sb, "bob", sb.wt("b"));
    let file = format!("{}/src/util.py", sb.wt("a").s());
    let mut input = json!({"file_path": file});
    if let Value::Object(x) = read_input {
        input.as_object_mut().unwrap().extend(x);
    }
    alice.call("Read", input, || json!({"type": "text", "file": {"filePath": file, "content": sb.read_file(sb.wt("a"), "src/util.py")}}));
    alice.edit("src/app.py", "    return a * 2", "    return a * 2  # uses RATE elsewhere");
    bob.edit("src/util.py", "RATE = 3", "RATE = 4");
    let commit = commit_and_integrate(sb, &sb.wt("b"), "b", "bob: rate");
    (alice, commit)
}

fn run<A: AsRef<str>>(sb: &Sandbox, args: &[A]) -> Run {
    let r = sb.mascc(args, &sb.main);
    assert_ne!(r.code, 2, "{}", r.stderr); // 1 is a blocking finding
    r
}

fn hook_out(c: &CallResult) -> String {
    format!("{}{}", c.pre.stdout, c.post.as_ref().map(|p| p.stdout.as_str()).unwrap_or(""))
}

// ---------------------------------------------------------------- check --warn

fn landed_warning_after_live(relevance: &str) {
    let sb = sandbox(Some(policy_json(&[(policy::WARN, json!({"relevance": relevance})), (policy::READS, json!("read-committed"))])));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "t4");
    alice.read("src/app.py");
    alice.edit("src/util.py", "return foo(x) * RATE", "return foo(x) * (RATE + 1)");
    bob.start();
    bob.edit("src/app.py", "return a * 2", "value = a * 2\n    return (value, a)");
    bob.edit("src/app.py", "value = a * 2\n    return (value, a)", "return (a * 2, a)");
    let live = alice.read("README.md");
    assert!(matches("uncommitted", &hook_out(&live)), "{}", hook_out(&live));
    if relevance == "symbol" {
        let out = &live.pre.stdout;
        assert!(matches(r"foo now returns a pair \(tuple\) instead of a number", out), "{out}");
        assert!(matches(r"\[0\].*unpack it", out), "{out}");
        assert!(matches(r"return \(a \* 2, a\)", out), "{out}");
        assert!(!matches(r"return \(value, a\)", out), "the queued warning reflects the final writer copy");
    }
    run(&sb, &warn_args());
    assert_eq!(queued(&sb).len(), 0, "uncommitted is not landed");

    git(sb.wt("b"), &["add", "-A"]);
    git(sb.wt("b"), &["commit", "-q", "-m", "bob: pair return"]);
    run(&sb, &warn_args());
    assert_eq!(queued(&sb).len(), 0, "a commit on the writer branch is not a landing");
    let r = alice.read("README.md");
    assert!(!matches("main now has", &r.pre.stdout), "{}", r.pre.stdout);
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    run(&sb, &warn_args());
    let landed = alice.read("README.md");
    let out = hook_out(&landed);
    assert!(matches(r"main now has t4's change to foo \(what it returns\)", &out), "{out}");
    assert!(matches("git merge --autostash main", &out), "{out}");
    assert!(matches("update your calls", &out), "{out}");
    let rows = sb.sql("SELECT * FROM notification WHERE dedupe_key LIKE 'landed:%'", &[]);
    assert_eq!(rows.len(), 1);
    let delivered = &rows[0]["delivered_at"];
    assert!(!(delivered.is_null() || delivered == &json!(0)), "{delivered}");
    assert!(js_len(message(&rows[0])) < 300, "{}", message(&rows[0]));
    run(&sb, &warn_args());
    let again = alice.read("README.md");
    assert!(!matches("main now has", &again.pre.stdout), "{}", again.pre.stdout);
}

// TS: 'a delivered live return warning gets a separate landed warning (lines)'
#[test]
fn a_delivered_live_return_warning_gets_a_separate_landed_warning_lines() {
    landed_warning_after_live("lines");
}

// TS: 'a delivered live return warning gets a separate landed warning (symbol)'
#[test]
fn a_delivered_live_return_warning_gets_a_separate_landed_warning_symbol() {
    landed_warning_after_live("symbol");
}

// TS: 'queues a warning for the other work\'s live session; a second run only finds duplicates'
#[test]
fn queues_a_warning_for_the_other_works_live_session_a_second_run_only_finds_duplicates() {
    let sb = sandbox(Some(lines_policy()));
    let (_alice, bob_commit) = stale_read(&sb, json!({}));
    let first = run(&sb, &warn_args());
    assert!(matches("queued 1 warning for 1 session; 0 duplicates; 0 undeliverable", &first.stdout), "{}", first.stdout);
    assert!(matches("stale_read", &first.stdout), "the normal report is still printed");

    let rows = queued(&sb);
    assert_eq!(rows.len(), 1);
    let n = &rows[0];
    let a_txn = sb.sql("SELECT id FROM txn_workspace WHERE status = 'open' AND locator = ?", &[json!(sb.wt("a").s())])[0]["id"].as_i64().unwrap();
    assert_eq!(n["recipient_session"], "alice");
    assert_eq!(n["recipient_txn"], a_txn);
    assert_eq!(n["kind"], finding::STALE_READ);
    assert_eq!(n["severity"], "high");
    assert_eq!(n["path"], "src/util.py");
    assert_eq!(n["delivered_at"], Value::Null);
    assert!(message(n).starts_with("Re-read src/util.py before relying on it; main changed L3"), "{}", message(n));
    assert!(message(n).contains(&bob_commit[..7]), "{}", message(n));
    // It says what clears it (spec/findings.md, stale_read): a re-read alone leaves lines written before it flagged.
    assert!(message(n).contains("To clear this: bring main in if you haven't, read the file again, then rewrite the lines of your change that use what changed"), "{}", message(n));
    assert!(js_len(message(n)) < 600);
    assert_eq!(n["dedupe_key"], format!("check:stale_read:{a_txn}:src/util.py:{bob_commit}:alice"));
    let detail: Value = serde_json::from_str(n["detail_json"].as_str().unwrap()).unwrap();
    assert_eq!(detail["kind"], finding::STALE_READ);
    assert_eq!(detail["otherLines"], json!([3, 3]));

    let second = run(&sb, &warn_args());
    assert!(matches("queued 0 warnings for 0 sessions; 1 duplicate; 0 undeliverable", &second.stdout), "{}", second.stdout);
    assert_eq!(queued(&sb).len(), 1, "idempotent");

    let json_run = run(&sb, &argv![&warn_args(), "--json"]);
    let j: Value = serde_json::from_str(&json_run.stdout).unwrap();
    assert_eq!(stable(&j["warnings"]), stable(&json!({"queued": 0, "sessions": 0, "duplicates": 1, "undeliverable": 0})));
}

/// What a delivery printed is recorded with its warnings (`detail_json.delivered`, spec/store.md): each warning's
/// lines (its sentence, envelope and hunks), and, on the delivery's first warning, the whole text the hook printed.
#[test]
fn a_delivered_warning_records_the_size_of_what_the_hook_printed() {
    let sb = sandbox(Some(lines_policy()));
    let (alice, _) = stale_read(&sb, json!({}));
    run(&sb, &warn_args());
    let r = alice.read("README.md");
    let text = if r.pre.context.is_empty() { r.post.as_ref().map(|p| p.context.clone()).unwrap_or_default() } else { r.pre.context.clone() };
    assert!(text.starts_with("[mascc] 2 warnings about parallel work in this repository:\n"), "{text}");
    let rows = sb.sql("SELECT message, detail_json FROM notification WHERE delivered_at IS NOT NULL ORDER BY id", &[]);
    assert!(!rows.is_empty());
    let d: Value = serde_json::from_str(rows[0]["detail_json"].as_str().unwrap()).unwrap();
    let delivered = &d["delivered"];
    let chars = |v: &Value| v.as_i64().unwrap_or(-1) as usize;
    assert_eq!(chars(&delivered["deliveryChars"]), text.chars().count(), "{delivered} for {text}");
    assert_eq!(chars(&delivered["deliveryTokens"]), js_len(&text).div_ceil(4), "{delivered}");
    // A warning's own lines: more than its sentence (the envelope), less than the whole text (the header).
    let sentence = message(&rows[0]).chars().count();
    assert!(chars(&delivered["chars"]) > sentence && chars(&delivered["chars"]) < text.chars().count(), "{delivered}: sentence {sentence}");
    // Every warning of the delivery has its size; only the first has the whole text's.
    let all: Vec<Value> = rows.iter().map(|r| serde_json::from_str::<Value>(r["detail_json"].as_str().unwrap()).unwrap()["delivered"].clone()).collect();
    assert_eq!(all.len(), text.matches("\n- [").count(), "{all:?}");
    assert!(all.iter().all(|x| x["chars"].as_i64().is_some()) && all.iter().skip(1).all(|x| x.get("deliveryChars").is_none()), "{all:?}");
}

// TS: 'ww conflicts on committed changes tell the agent to rebase and re-check'
#[test]
fn ww_conflicts_on_committed_changes_tell_the_agent_to_rebase_and_re_check() {
    let sb = sandbox(None);
    ClaudeAgent::new(&sb, "alice", sb.wt("a")).edit("src/app.py", "def foo(a):", "def double(a):");
    ClaudeAgent::new(&sb, "bob", sb.wt("b")).edit("src/app.py", "def foo(a):", "def foo(a, factor=2):");
    commit_and_integrate(&sb, &sb.wt("b"), "b", "bob: foo factor");
    run(&sb, &warn_args());
    let ww: Vec<Value> = queued(&sb).into_iter().filter(|n| n["kind"] == finding::WW).collect();
    assert_eq!(ww.len(), 1);
    assert_eq!(ww[0]["recipient_session"], "alice");
    let m = message(&ww[0]);
    assert!(matches(r"^main changed L1 of src/app\.py \([0-9a-f]{7}\) after your snapshot", m), "{m}");
    assert!(matches("rebase onto main", m), "{m}");
    assert!(matches("mascc check", m), "{m}");
}

// TS: 'ended sessions are undeliverable'
#[test]
fn ended_sessions_are_undeliverable() {
    let sb = sandbox(Some(lines_policy()));
    let (alice, _) = stale_read(&sb, json!({}));
    alice.end();
    let out = run(&sb, &warn_args());
    assert!(matches("queued 0 warnings for 0 sessions; 0 duplicates; 1 undeliverable", &out.stdout), "{}", out.stdout);
    assert_eq!(queued(&sb).len(), 0);
}

// TS: '--min-severity filters (default medium)'
#[test]
fn min_severity_filters_default_medium() {
    let sb = sandbox(Some(lines_policy()));
    stale_read(&sb, json!({"offset": 6, "limit": 2})); // L6-7 only: bob's L3 change is a low stale read
    let out = run(&sb, &warn_args()).stdout;
    assert!(matches("queued 0 warnings", &out), "{out}");
    assert_eq!(queued(&sb).len(), 0);

    let low = run(&sb, &argv![&warn_args(), "--min-severity", "low"]).stdout;
    assert!(matches("queued 1 warning for 1 session", &low), "{low}");
    assert_eq!(queued(&sb)[0]["severity"], "low");

    let bad = sb.mascc(&argv![&warn_args(), "--min-severity", "urgent"], &sb.main);
    assert_eq!(bad.code, 2);
    assert!(matches("--min-severity must be one of", &bad.stderr), "{}", bad.stderr);
    assert_eq!(sb.mascc(&argv![cmd::CHECK, "--all", "--min-severity", "low"], &sb.main).code, 2, "--min-severity needs --warn");
}

// TS: '--quiet prints nothing but still queues'
#[test]
fn quiet_prints_nothing_but_still_queues() {
    let sb = sandbox(Some(lines_policy()));
    stale_read(&sb, json!({}));
    let out = run(&sb, &argv![&warn_args(), "--quiet"]);
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr, "");
    assert_eq!(queued(&sb).len(), 1);
}

// TS: 'without --warn nothing is queued'
#[test]
fn without_warn_nothing_is_queued() {
    let sb = sandbox(Some(lines_policy()));
    stale_read(&sb, json!({}));
    let out = run(&sb, &argv![cmd::CHECK, "--all"]);
    assert!(!matches("queued", &out.stdout), "{}", out.stdout);
    assert_eq!(queued(&sb).len(), 0);
}

// TS: 'a subagent\'s calls make its top-level parent the recipient; opaque is never queued'
#[test]
fn a_subagents_calls_make_its_top_level_parent_the_recipient_opaque_is_never_queued() {
    let sb = sandbox(Some(lines_policy()));
    let sub = ClaudeAgent::new(&sb, "carol", sb.wt("a")).agent_id("sub1");
    sub.read("src/util.py");
    sub.bash("cat $(git ls-files)", || "x".to_string()); // an opaque Bash call: an opaque finding (info)
    ClaudeAgent::new(&sb, "bob", sb.wt("b")).edit("src/util.py", "RATE = 3", "RATE = 4");
    let bob_commit = commit_and_integrate(&sb, &sb.wt("b"), "b", "bob: rate");
    let report = sb.json_codes(&argv![cmd::CHECK, "--all"], &sb.main, &[0, 1]);
    let kinds: Vec<String> = report["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|t| t["findings"].as_array().unwrap().iter().map(|f| f["kind"].as_str().unwrap().to_string()).collect::<Vec<_>>())
        .collect();
    assert!(kinds.iter().any(|k| k == finding::OPAQUE) && kinds.iter().any(|k| k == finding::STALE_READ), "{}", kinds.join(","));

    run(&sb, &argv![&warn_args(), "--min-severity", "info"]);
    let txn = sb.sql("SELECT id FROM txn_workspace WHERE status = 'open' AND locator = ?", &[json!(sb.wt("a").s())])[0]["id"].as_i64().unwrap();
    let rows: Vec<Value> = queued(&sb)
        .iter()
        .map(|n| json!({"recipient_session": n["recipient_session"], "kind": n["kind"], "dedupe_key": n["dedupe_key"]}))
        .collect();
    assert_eq!(
        stable(&Value::Array(rows)),
        stable(&json!([{"recipient_session": "carol", "kind": finding::STALE_READ,
                        "dedupe_key": format!("check:stale_read:{txn}:src/util.py:{bob_commit}:carol")}]))
    );
}

// ---------------------------------------------------------------- check --warn, the wording of each kind it queues

/// Every queued message addresses the agent and stays within 300 characters (a long path is shortened).
fn plain(ns: &[Value]) {
    for n in ns {
        let m = message(n);
        assert!(js_len(m) <= 300, "{m}");
        assert!(matches(r"(?i)\byou(r)?\b", m), "{m}");
    }
}

// TS: 'live ww and stale_read (also of a very long path), and a cross-workspace access'
#[test]
fn wording_live_ww_and_stale_read_also_of_a_very_long_path_and_a_cross_workspace_access() {
    let long = format!("src/{}u.py", "a/very/long/".repeat(30));
    let mut files: Vec<(&str, &str)> = FILES.to_vec();
    files.push((&long, "A = 1\nB = 2\nC = 3\n"));
    let sb = Sandbox::with(RepoOptions::new().files(&files).env(env::SYNC, "advise").workspaces(&["a", "b", "c"]));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    let carol = ClaudeAgent::new(&sb, "carol", sb.wt("c"));
    alice.read("src/util.py");
    alice.read(&long);
    alice.edit("src/app.py", "return a * 2", "return a * 3");
    bob.edit("src/util.py", "RATE = 3", "RATE = 4");
    bob.edit(&long, "B = 2", "B = 5");
    bob.edit("src/app.py", "return a * 2", "return a * 4");
    let other = sb.wt("b").join("src/util.py");
    carol.call("Read", json!({"file_path": other.s()}), || {
        json!({"type": "text", "file": {"filePath": other.s(), "content": sb.read_file(sb.wt("b"), "src/util.py"), "numLines": 7, "startLine": 1, "totalLines": 7}})
    });
    run(&sb, &argv![&warn_args(), "--live"]);
    let ns = queued(&sb);
    plain(&ns);
    let of = |who: &str, kind: &str| -> Vec<String> {
        ns.iter().filter(|n| n["recipient_session"] == who && n["kind"] == kind).map(|n| message(n).to_string()).collect()
    };
    let ww: Vec<bool> = of("alice", finding::WW)
        .iter()
        .map(|m| {
            matches(
                r"^workspace wt-b \(txn #\d+\) is also changing L2 of src/app\.py \(uncommitted\), overlapping your change to L2; coordinate before integrating",
                m,
            )
        })
        .collect();
    assert_eq!(ww, vec![true], "{:?}", of("alice", finding::WW));
    let stale = of("alice", finding::STALE_READ);
    assert_eq!(stale.len(), 2, "{}", to_json(&json!(stale)));
    assert!(
        stale.iter().any(|m| matches(r"^workspace wt-b \(txn #\d+\) is changing L3 of src/util\.py \(uncommitted\), which you read at L1-7", m)),
        "{}",
        to_json(&json!(stale))
    );
    assert!(
        stale.iter().any(|m| matches(r"^workspace wt-b \(txn #\d+\) is changing L2 of …[a-z/]*(very/long/)+u\.py \(uncommitted\)", m) && js_len(m) == 300),
        "{}",
        to_json(&json!(stale))
    );
    let cross: Vec<bool> = of("carol", finding::ISOLATION_VIOLATION)
        .iter()
        .map(|m| matches(r"^Isolation broken: you accessed src/util\.py in workspace wt-b, .*To get back: use the copy in your own workspace", m))
        .collect();
    assert_eq!(cross, vec![true], "{:?}", of("carol", finding::ISOLATION_VIOLATION));
}

// TS: 'a shared workspace: the other session is named (never the recipient itself), and how to get back'
#[test]
fn wording_a_shared_workspace_the_other_session_is_named_and_how_to_get_back() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).env(env::SYNC, "advise"));
    let alice = ClaudeAgent::new(&sb, "alice-session", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob-session", sb.wt("a"));
    alice.read("src/app.py");
    bob.read("src/app.py");
    alice.read("src/app.py");
    run(&sb, &warn_args());
    let ns: Vec<Value> = queued(&sb).into_iter().filter(|n| n["kind"] == finding::ISOLATION_VIOLATION).collect();
    plain(&ns);
    assert!(!ns.is_empty(), "{}", to_json(&Value::Array(queued(&sb))));
    // The other session by its id's first 8 characters; never the recipient's own (then: "another agent session").
    for n in &ns {
        let m = message(n);
        assert!(
            matches(
                r"^Isolation broken: (session \S{1,8} is|another agent session is) working in your workspace at the same time, .*To get back: move one of you to its own workspace",
                m
            ),
            "{m}"
        );
        let me: String = n["recipient_session"].as_str().unwrap().chars().take(8).collect();
        assert!(!m.contains(&format!("session {me} is")), "{m}");
    }
}

// Two sessions in one checkout share one work; a warning about one call's access goes only to the session that made
// it (else every warning comes in pairs, one to a session that did nothing).
#[test]
fn a_cross_workspace_access_is_told_only_to_the_session_that_made_it() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).env(env::SYNC, "advise").workspaces(&["a", "b"]));
    let alice = ClaudeAgent::new(&sb, "alice-session", sb.wt("a"));
    let carol = ClaudeAgent::new(&sb, "carol-session", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob-session", sb.wt("b"));
    bob.edit("src/util.py", "RATE = 3", "RATE = 4");
    carol.read("src/app.py");
    let other = sb.wt("b").join("src/util.py");
    alice.call("Read", json!({"file_path": other.s()}), || {
        json!({"type": "text", "file": {"filePath": other.s(), "content": sb.read_file(sb.wt("b"), "src/util.py"), "numLines": 7, "startLine": 1, "totalLines": 7}})
    });
    carol.read("src/app.py");
    run(&sb, &warn_args());
    let ns = queued(&sb);
    let told = |who: &str, pattern: &str| ns.iter().filter(|n| n["recipient_session"] == who && matches(pattern, message(n))).count();
    let access = r"^Isolation broken: you accessed src/util\.py in workspace wt-b, ";
    assert_eq!(told("alice-session", access), 1, "{}", to_json(&Value::Array(ns.clone())));
    assert_eq!(told("carol-session", access), 0, "{}", to_json(&Value::Array(ns.clone())));
    // What is about the work as a whole still goes to every session of it: they share one checkout.
    let shared = r"^Isolation broken: (session \S{1,8} is|another agent session is) working in your workspace at the same time";
    assert_eq!((told("alice-session", shared), told("carol-session", shared)), (1, 1), "{}", to_json(&Value::Array(ns.clone())));
}

// One review pass over another workspace is one warning, not one per file (not 19 rows
// for one pass). Undelivered, it grows (tiers.rs has that, with the default tiers). This
// sandbox delivers every warning at the next call (`MASCC_TEST_TIERS=off`): what a delivered one did not tell (other
// files, a write after a read) is a new row; a new work over there is a new one.
#[test]
fn reads_of_another_workspace_are_one_warning_per_session_and_workspace() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).env(env::SYNC, "advise").workspaces(&["a", "b"]));
    let alice = ClaudeAgent::new(&sb, "alice-session", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob-session", sb.wt("b"));
    bob.edit("src/util.py", "RATE = 3", "RATE = 4");
    let read_b = |f: &str| {
        let p = sb.wt("b").join(f);
        alice.call("Read", json!({"file_path": p.s()}), || {
            json!({"type": "text", "file": {"filePath": p.s(), "content": sb.read_file(sb.wt("b"), f), "numLines": 1, "startLine": 1, "totalLines": 1}})
        });
    };
    alice.read("src/app.py");
    let access = |sb: &Sandbox| -> Vec<Value> { queued(sb).into_iter().filter(|n| n["recipient_session"] == "alice-session" && n["kind"] == finding::ISOLATION_VIOLATION).collect() };
    let detail = |n: &Value| -> Value { serde_json::from_str(n["detail_json"].as_str().unwrap()).unwrap() };

    // Two files at once: one warning.
    read_b("src/util.py");
    read_b("README.md");
    run(&sb, &warn_args());
    let one = access(&sb);
    assert_eq!(one.len(), 1, "{}", to_json(&Value::Array(one.clone())));
    assert!(
        matches(r"^Isolation broken: you read 2 files in workspace wt-b \(another agent's uncommitted work\): (src/util\.py and README\.md|README\.md and src/util\.py), so your transaction", message(&one[0])),
        "{}",
        message(&one[0])
    );
    assert_eq!(one[0]["path"], Value::Null);
    let d = detail(&one[0]);
    assert_eq!((d["kind"].clone(), d["violation"].clone(), d["workspaceAccess"]["fileCount"].clone()), (json!("isolation_violation"), json!("cross_workspace"), json!(2)));
    let mut files: Vec<&str> = d["workspaceAccess"]["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    files.sort();
    assert_eq!(files, ["README.md", "src/util.py"]);
    assert_eq!(d["callIds"].as_array().unwrap().len(), 2, "every call that read there");
    assert!(d["workspaceAccess"]["lastAt"].as_i64().unwrap() >= one[0]["created_at"].as_i64().unwrap());
    // `mascc check` itself still judges each file.
    let r = sb.json(&argv![cmd::CHECK, "--json"], sb.wt("a"));
    let per_file = r["transactions"][0]["findings"].as_array().unwrap().iter().filter(|f| f["violation"] == "cross_workspace").count();
    assert_eq!(per_file, 2, "{}", to_json(&r));

    // The next call delivers it. Another file after that is a new row, about that file only; a re-read of a told one is
    // none, and the delivered row stays as it was told.
    read_b("src/app.py");
    read_b("README.md");
    run(&sb, &warn_args());
    run(&sb, &warn_args()); // a check again changes nothing
    let ns = access(&sb);
    assert_eq!(ns.len(), 2, "{}", to_json(&Value::Array(ns.clone())));
    assert!(!ns[0]["delivered_at"].is_null(), "{}", to_json(&ns[0]));
    assert_eq!((ns[0]["id"].clone(), ns[0]["message"].clone(), ns[0]["severity"].clone()), (one[0]["id"].clone(), one[0]["message"].clone(), json!("medium")));
    assert!(matches(r"^Isolation broken: you accessed src/app\.py in workspace wt-b, ", message(&ns[1])), "{}", message(&ns[1]));

    // A write to a file it was told she read: higher severity, told again.
    let util = sb.wt("b").join("src/util.py");
    let content = "RATE = 5\n";
    alice.call("Write", json!({"file_path": util.s(), "content": content}), || {
        std::fs::write(&util, content).unwrap();
        json!({"type": "update", "filePath": util.s(), "content": content, "structuredPatch": []})
    });
    run(&sb, &warn_args());
    let ns = access(&sb);
    assert_eq!(ns.len(), 3, "{}", to_json(&Value::Array(ns.clone())));
    assert_eq!((ns[2]["severity"].clone(), ns[2]["path"].clone()), (json!("high"), json!("src/util.py")));
    assert_eq!(detail(&ns[2])["workspaceAccess"]["files"][0]["verbs"], json!(["read", "wrote"]));

    // Bob's work there ends and a new one begins: that is other uncommitted work, so a new warning.
    assert_eq!(sb.mascc(cmd::DROP, sb.wt("b")).code, 0);
    bob.edit("README.md", "# demo", "# Demo");
    read_b("README.md");
    run(&sb, &warn_args());
    let ns = access(&sb);
    assert_eq!(ns.len(), 4, "{}", to_json(&Value::Array(ns.clone())));
    assert!(matches(r"^Isolation broken: you accessed README\.md in workspace wt-b, ", message(&ns[3])), "{}", message(&ns[3]));
}

// ---------------------------------------------------------------- one landing, one warning (bench gate-s3, seed 2)

/// The gate's scenario: a helper, and modules whose first function calls it.
fn helper_files() -> Vec<(String, String)> {
    let mut v = vec![("pkg/__init__.py".to_string(), String::new()), ("pkg/h0.py".into(), "# helper h0\n\n\ndef h0(x):\n    return x + 3\n".into())];
    for i in 0..3 {
        v.push((format!("pkg/m{i}.py"), format!("# module m{i}\nfrom pkg import h0\n\n\ndef f{i}_0(x):\n    return h0.h0(x) + {}\n\n\ndef f{i}_1(x):\n    return x + 7\n", i + 4)));
    }
    v.push(("README.md".into(), "# demo\n".into()));
    v
}

/// The warning lines an agent was shown at a call.
fn shown(c: &CallResult) -> Vec<String> {
    c.context.lines().filter(|l| l.starts_with("- [")).map(String::from).collect()
}

/// t0 (alice) reads the helper and three modules, then adds a new function to each that calls the helper; t4 (bob)
/// renames the helper and adapts its callers (f0_0 … f2_0), and lands. Returns what alice was shown, call by call
/// (the last: her first call after the landing).
fn rename_lands(relevance: &str) -> (Sandbox, Vec<Vec<String>>) {
    let files = helper_files();
    let sb = Sandbox::with(
        RepoOptions::new().files(&files).env(env::SYNC, "advise").policy(policy_json(&[(policy::WARN, json!({"relevance": relevance}))])),
    );
    let mut seen: Vec<Vec<String>> = vec![];
    {
        let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a")).env(env::AGENT, "t0");
        let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "t4");
        for f in ["pkg/h0.py", "pkg/m0.py", "pkg/m1.py", "pkg/m2.py"] {
            seen.push(shown(&alice.read(f)));
        }
        bob.start();
        bob.edit("pkg/h0.py", "def h0(x):", "def h0_v2(x):");
        for i in 0..3 {
            bob.edit(&format!("pkg/m{i}.py"), "h0.h0(x)", "h0.h0_v2(x)");
        }
        seen.push(shown(&alice.read("README.md")));
        for i in 0..3 {
            let tail = format!("def f{i}_1(x):\n    return x + 7\n");
            seen.push(shown(&alice.edit(&format!("pkg/m{i}.py"), &tail, &format!("{tail}\n\ndef feat0_{i}(x):\n    return 2 * h0.h0(x) + 2\n"))));
        }
        seen.push(shown(&alice.read("README.md")));
        git(sb.wt("b"), &["add", "-A"]);
        git(sb.wt("b"), &["commit", "-q", "-m", "t4: rename h0"]);
        git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
        run(&sb, &warn_args());
        seen.push(shown(&alice.read("README.md")));
    }
    (sb, seen)
}

fn landed_lines(seen: &[Vec<String>]) -> Vec<String> {
    seen.iter().flatten().filter(|l| l.contains("main now has")).cloned().collect()
}

// One landing gives an agent one "main now has" warning, which names the function its work calls (h0) and not the
// callers the lander adapted (f0_0 … f2_0), which it only read. Before: one warning per changed function (4 here; 6 in
// the gate's run, with five modules).
#[test]
fn one_landing_gives_one_warning_naming_only_what_the_work_uses() {
    let (sb, seen) = rename_lands("symbol");
    let landed = landed_lines(&seen);
    eprintln!("landed warnings: {}\n{}", landed.len(), landed.join("\n"));
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(matches(r"main now has t4's change to h0 \(its signature\)\. Bring main into your workspace", &landed[0]), "{}", landed[0]);
    for f in ["f0_0", "f1_0", "f2_0"] {
        assert!(!landed[0].contains(f), "{}", landed[0]);
    }
    // In the last delivery, with the findings of the landing check (they are kept: write_skew on each new call).
    let last = seen.last().unwrap();
    assert!(last.iter().any(|l| l.contains("[write_skew]") || l.contains("signature of h0")), "{last:?}");
    let rows = sb.sql("SELECT json_extract(detail_json, '$.changes') AS c FROM notification WHERE dedupe_key LIKE 'landed:%'", &[]);
    assert_eq!(rows.len(), 1, "{}", to_json(&Value::Array(rows.clone())));
}

// warn.relevance: lines also sums up, in the same line, the changes the work only read.
#[test]
fn one_landing_gives_one_warning_lines_sums_up_what_the_work_only_read() {
    let (_sb, seen) = rename_lands("lines");
    let landed = landed_lines(&seen);
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(
        matches(r"main now has t4's change to h0 \(its signature\) \(and to 3 other functions you only read: f\d_0 \(what it returns\), f\d_0 \(what it returns\) and f\d_0 \(what it returns\)\)\. Bring main", &landed[0]),
        "{}",
        landed[0]
    );
}

// A warning that repeats, word for word, one the agent was shown (a live warning about f1_0 when it read m1.py, queued
// again as a write-write one when it wrote m1.py) is not shown again: it is marked superseded ("repeat").
#[test]
fn the_same_warning_is_never_shown_twice_to_one_agent() {
    let (sb, seen) = rename_lands("symbol");
    let all: Vec<&String> = seen.iter().flatten().collect();
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for l in &all {
        // `- [<severity>] <text> [<kind>]`: the same text at another severity, or of another kind, is a repeat.
        let text = l.split_once("] ").map(|(_, t)| t).unwrap_or(l);
        let text = text.rsplit_once(" [").map(|(a, _)| a).unwrap_or(text);
        *counts.entry(text).or_default() += 1;
    }
    let twice: Vec<(&&str, &usize)> = counts.iter().filter(|(_, n)| **n > 1).collect();
    eprintln!("warnings shown: {}, repeated: {}", all.len(), twice.iter().map(|(_, n)| **n - 1).sum::<usize>());
    assert!(twice.is_empty(), "{twice:?}");
    let repeats = sb.sql("SELECT kind, message FROM notification WHERE json_extract(detail_json, '$.superseded') = 'repeat'", &[]);
    assert!(!repeats.is_empty(), "the scenario queues repeats: {}", to_json(&Value::Array(sb.sql("SELECT kind, message, delivered_at FROM notification", &[]))));
    // Each repeat's text was shown once, under its first kind.
    for r in &repeats {
        let m = message(r);
        assert_eq!(all.iter().filter(|l| l.contains(m.split('\n').next().unwrap())).count(), 1, "{m}");
    }
}
