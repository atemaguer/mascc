//! Conformance: `mascc metrics` (--json, --csv, the human report, --since, --db) over a history recorded through the
//! hook: sessions with a subagent, a failed and a denied call, a Glob and Bash calls, live warnings from real
//! conflicts, a landing rejected by a check and then landed, and work aborted after a rejected landing.
//! Each event and command runs at a chosen time (MASCC_NOW, spec/gaps.md U2, U10), so durations, notice latencies and
//! the --since window are checked to the millisecond; so are committedPerHour and the duration of open work.
//!
//! Each test builds the recorded history in its own sandbox (`History::new`); none of them changes it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

/// A check whose command (and so the rejection reason) has a comma and quotes: CSV must quote it.
const OK_FILE: &str = "ok,\"q\".txt";

fn check_cmd() -> String {
    format!("test -f '{OK_FILE}'")
}

fn reason_a() -> String {
    format!("check failed: {} (exit 1)", check_cmd())
}

const MIN: i64 = 60_000;
const H: i64 = 60 * MIN;
/// The clock (MASCC_NOW) of the recorded history's first event, and of the metrics commands: 2026-11-02T09:00:00Z.
const T0: i64 = 1_793_610_000_000;
const NOW: i64 = T0 + 2 * H;
/// Between the two phases of the history: after a's landing, before carol's last read (T0 + 50 min).
const SINCE: &str = "2026-11-02T09:50:00.000Z";
/// NOW as an ISO time.
const NOW_ISO: &str = "2026-11-02T11:00:00.000Z";

/// Every mascc process the sandbox runs from now on (hook events and commands) sees `t` as now.
fn at(sb: &Sandbox, t: i64) {
    sb.set_env(env::NOW, t.to_string());
}

fn matches(pattern: &str, text: &str) -> bool {
    Regex::new(pattern).unwrap_or_else(|e| panic!("regex {pattern}: {e}")).is_match(text)
}

/// A tool call through PreToolUse and then another closing event (PostToolUseFailure, PermissionDenied).
fn closed_by(sb: &Sandbox, a: &ClaudeAgent, tool: &str, input: Value, id: &str, event: Value) {
    let base = json!({"session_id": a.session, "transcript_path": a.transcript.s(), "cwd": a.cwd.s(), "tool_name": tool,
                      "tool_input": input, "tool_use_id": id});
    let mut pre = base.clone();
    pre["hook_event_name"] = json!("PreToolUse");
    sb.hook(&pre);
    let mut closing = base;
    for (k, v) in event.as_object().unwrap() {
        closing[k] = v.clone();
    }
    sb.hook(&closing);
}

/// A value as JavaScript's String() writes it.
fn js_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e21 => format!("{}", f as i128),
            _ => n.to_string(),
        },
        Value::Array(a) => a.iter().map(js_string).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

fn csv_field(v: &Value) -> String {
    let s = match v {
        Value::Null => String::new(),
        Value::Array(a) => a.iter().map(js_string).collect::<Vec<_>>().join(" | "),
        other => js_string(other),
    };
    if s.contains(['"', ',', '\r', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// The recorded history of the first describe, and the ids of its two pieces of work.
struct History {
    sb: Sandbox,
    a: i64,
    b: i64,
}

impl History {
    /// T0: work b (wt-b) begins: bob reads src/app.py. +10 s: work a (wt-a) begins: alice reads, edits app.py twice (a
    /// live warning to bob), a Glob, a Bash, her subagent reads, a failed read, a denied edit. +20 s to +45 s: bob is
    /// told; carol works in wt-b too (shared-workspace warnings). +30 min: a's landing is rejected by the check; +40 min:
    /// landed. After SINCE (+50 min), at +1 h: carol reads again, b's landing is rejected (nothing to land), b is aborted.
    /// The metrics commands run at NOW (+2 h).
    fn new() -> History {
        let sb = Sandbox::with(RepoOptions::new().policy(policy_json(&[(policy::CHECKS, json!([check_cmd()]))])));
        let wa = sb.wt("a");
        let wb = sb.wt("b");
        {
            let bob = ClaudeAgent::new(&sb, "bob", &wb);
            let carol = ClaudeAgent::new(&sb, "carol", &wb);
            at(&sb, T0);
            bob.start();
            bob.read("src/app.py");
            at(&sb, T0 + 10_000);
            let alice = ClaudeAgent::new(&sb, "alice", &wa);
            alice.start();
            alice.read("src/app.py");
            alice.edit("src/app.py", "    return a\n", "    return a + 1\n");
            alice.edit("src/app.py", "def bar():", "def bar():  # x");
            alice.call("Glob", json!({"pattern": "**/*.py"}), || json!({"filenames": [wa.join("src/app.py").s()], "numFiles": 1}));
            alice.bash("echo hi", || "hi\n".to_string());
            let sub = ClaudeAgent::new(&sb, "alice", &wa).agent_id("agent1");
            sub.event("SubagentStart", json!({"agent_type": "Explore"}));
            sub.read("README.md");
            closed_by(
                &sb,
                &alice,
                "Read",
                json!({"file_path": wa.join("missing.txt").s()}),
                "toolu_metrics_failed",
                json!({"hook_event_name": "PostToolUseFailure", "error": "File does not exist."}),
            );
            closed_by(
                &sb,
                &alice,
                "Edit",
                json!({"file_path": wa.join("README.md").s(), "old_string": "#", "new_string": "##"}),
                "toolu_metrics_denied",
                json!({"hook_event_name": "PermissionDenied", "reason": "denied by the user"}),
            );
            at(&sb, T0 + 20_000);
            bob.read("README.md"); // delivers alice's change to bob
            at(&sb, T0 + 30_000);
            carol.read("README.md");
            at(&sb, T0 + 45_000);
            bob.read("README.md"); // bob and carol share wt-b: a shared-workspace warning, queued for carol
            at(&sb, T0 + 30 * MIN);
            alice.commit("alice");
            assert_eq!(sb.mascc(&argv![cmd::LAND, "--json"], &wa).code, land::exit::REJECTED);
            at(&sb, T0 + 40 * MIN);
            sb.write_file(&wa, OK_FILE, "");
            alice.commit("ok");
            assert_eq!(sb.mascc(&argv![cmd::LAND, "--json"], &wa).code, land::exit::LANDED);

            at(&sb, T0 + H);
            carol.read("README.md");
            assert_eq!(sb.mascc(&argv![cmd::LAND, "--json"], &wb).code, land::exit::REJECTED);
            let abort = sb.mascc(cmd::DROP, &wb);
            assert_eq!(abort.code, 0, "{}", abort.stderr);
        }
        let a = sb.sql("SELECT id FROM txn_workspace WHERE locator = ?", &[json!(wa.s())])[0]["id"].as_i64().unwrap();
        let b = sb.sql("SELECT id FROM txn_workspace WHERE locator = ?", &[json!(wb.s())])[0]["id"].as_i64().unwrap();
        at(&sb, NOW);
        History { sb, a, b }
    }

    fn metrics(&self, args: &[&str]) -> Value {
        self.sb.json(&argv![cmd::METRICS, args], &self.sb.main)
    }
}

fn txn_ids(m: &Value) -> Vec<i64> {
    m["transactions"].as_array().unwrap().iter().map(|t| t["txnId"].as_i64().unwrap()).collect()
}

// TS: 'per-transaction fields'
#[test]
fn per_transaction_fields() {
    let h = History::new();
    let m = h.metrics(&[]);
    let rows = m["transactions"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let a = rows.iter().find(|r| r["txnId"] == h.a).unwrap();
    let b = rows.iter().find(|r| r["txnId"] == h.b).unwrap();
    let want_a = json!({
        "txnId": h.a, "workspace": "wt-a", "branch": "a", "status": "committed", "policy": "branch",
        "beganAt": T0 + 10_000, "endedAt": T0 + 40 * MIN, "durationMs": 40 * MIN - 10_000, // from alice's first event to the landing
        "sessions": 1, // the subagent folds into alice
        "calls": 10, // read, 2 edits, Glob, Bash, the subagent's read, the failed read, the denied edit, 2 commits (Bash)
        "failedCalls": 1, "deniedCalls": 1, "reads": 2, "writes": 2, "predicates": 1,
        "execCalls": 3, "filesWritten": 1, "noticesReceived": 0, "noticesDelivered": 0, "noticeLatencyMsP50": null,
        "refreshes": 0, "landAttempts": 2, "landResult": "landed", "rejectReasons": [reason_a()],
    });
    assert_eq!(stable(a), stable(&want_a), "{}", serde_json::to_string_pretty(a).unwrap());
    let want_b = json!({
        "txnId": h.b, "workspace": "wt-b", "branch": "b", "status": "aborted", "policy": "branch",
        "beganAt": T0, "endedAt": T0 + H, "durationMs": H, // from bob's first event to the abort
        "sessions": 2, "calls": 5, "failedCalls": 0, "deniedCalls": 0, "reads": 5, "writes": 0, "predicates": 0,
        "execCalls": 0, "filesWritten": 0, "noticesReceived": 4, "noticesDelivered": 3,
        // Delivered: bob's stale read 10 s after alice's edit; carol's shared-workspace warning (queued at +45 s) and the one
        // a's landing queued (+40 min), both at her read at +1 h: the lower median of 10 s, 20 min and 59 min 15 s.
        "noticeLatencyMsP50": 20 * MIN,
        "refreshes": 0, "landAttempts": 1, "landResult": "rejected", "rejectReasons": [b["rejectReasons"][0]],
    });
    assert_eq!(stable(b), stable(&want_b), "{}", serde_json::to_string_pretty(b).unwrap());
}

// TS: 'summary'
#[test]
fn summary() {
    let h = History::new();
    let want = json!({
        "from": null,
        "to": NOW,
        "transactions": 2,
        "committed": 1,
        "aborted": 1,
        "open": 0,
        "landed": 1,
        "rejectedLandings": 2,
        "rejectRate": 2.0 / 3.0,
        "noticesQueued": 4,
        "noticesDelivered": 3,
        "noticesByKind": { (finding::STALE_READ): 1, (finding::ISOLATION_VIOLATION): 3 },
        "medianNoticeLatencyMs": 20 * MIN, // lower median of 10 s, 20 min, 59 min 15 s
        "deniedWrites": 1,
        "refreshes": 0,
        "committedPerHour": null, // only one committed transaction
        "medianTxnDurationMs": 40 * MIN - 10_000, // lower median of 39 min 50 s and 1 h
    });
    let got = &h.metrics(&[])["summary"];
    assert_eq!(stable(got), stable(&want), "{}", serde_json::to_string_pretty(got).unwrap());
}

// TS: '--since keeps transactions that began, or had calls, after t'
#[test]
fn since_keeps_transactions_that_began_or_had_calls_after_t() {
    let h = History::new();
    let later = h.metrics(&["--since", SINCE]);
    assert_eq!(txn_ids(&later), vec![h.b], "a has no call after t; b began before t, but has");
    assert_eq!(later["summary"]["from"], T0 + 50 * MIN);
    assert_eq!(later["summary"]["transactions"], 1);
    assert_eq!(later["summary"]["landed"], 0);
    assert_eq!(later["summary"]["rejectedLandings"], 1);
    assert_eq!(later["summary"]["deniedWrites"], 0);
    assert_eq!(stable(&h.metrics(&["--since", "70m"])), stable(&later), "a relative --since counts back from MASCC_NOW");
    let mut ids = txn_ids(&h.metrics(&["--since", "90m"]));
    ids.sort();
    let mut want = vec![h.a, h.b];
    want.sort();
    assert_eq!(ids, want, "a's commits and landing at +30 and +40 min");
    assert_eq!(h.metrics(&["--since", NOW_ISO])["transactions"], json!([]));
}

// TS: 'CSV: header in the JSON field order, CRLF, RFC 4180 quoting'
#[test]
fn csv_header_in_the_json_field_order_crlf_rfc_4180_quoting() {
    let h = History::new();
    let res = h.sb.mascc(&argv![cmd::METRICS, "--csv"], &h.sb.main);
    assert_eq!(res.code, 0, "{}", res.stderr);
    let lines: Vec<&str> = res.stdout.split("\r\n").collect();
    assert_eq!(*lines.last().unwrap(), "", "ends with CRLF");
    let m = h.metrics(&[]);
    let json = m["transactions"].as_array().unwrap();
    assert_eq!(lines[0], json[0].as_object().unwrap().keys().cloned().collect::<Vec<_>>().join(","));
    assert_eq!(lines.len(), 4);
    for (i, t) in json.iter().enumerate() {
        let row = t.as_object().unwrap().values().map(csv_field).collect::<Vec<_>>().join(",");
        assert_eq!(lines[i + 1], row, "row {}", i + 1);
    }
    let a = lines.iter().find(|l| l.starts_with(&format!("{},", h.a))).unwrap();
    assert!(a.ends_with(",2,landed,\"check failed: test -f 'ok,\"\"q\"\".txt' (exit 1)\""), "{a}");
    assert!(lines.iter().any(|l| l.starts_with(&format!("{},wt-b,b,aborted,branch,", h.b))));
}

// TS: '--json shape'
#[test]
fn json_shape() {
    let h = History::new();
    let out = h.metrics(&[]);
    assert_eq!(out.as_object().unwrap().keys().collect::<Vec<_>>(), ["summary", "transactions"]);
    assert_eq!(
        out["transactions"][0].as_object().unwrap().keys().collect::<Vec<_>>(),
        [
            "txnId", "workspace", "branch", "status", "policy", "beganAt", "endedAt", "durationMs", "sessions", "calls", "failedCalls",
            "deniedCalls", "reads", "writes", "predicates", "execCalls", "filesWritten", "noticesReceived", "noticesDelivered",
            "noticeLatencyMsP50", "refreshes", "landAttempts", "landResult", "rejectReasons",
        ]
    );
    assert_eq!(out["summary"]["from"], Value::Null);
    assert!(out["summary"]["to"].is_number());
}

// TS: 'human output: summary block then a transaction table'
#[test]
fn human_output_summary_block_then_a_transaction_table() {
    let h = History::new();
    let res = h.sb.mascc(cmd::METRICS, &h.sb.main);
    assert_eq!(res.code, 0, "{}", res.stderr);
    let out = &res.stdout;
    for p in [
        r"(?m)^window:\s+all \.\. ",
        r"(?m)^transactions:\s+2 \(committed 1, aborted 1, open 0\)$",
        r"(?m)^landings:\s+1 landed, 2 rejected \(reject rate 66\.7%\)$",
        r"(?m)^notices:\s+4 queued, 3 delivered \(isolation_violation 3, stale_read 1\)$",
        r"TXN\s+WORKSPACE\s+STATUS\s+DURATION\s+CALLS\s+R/W\s+NOTICES D/R\s+REFRESH\s+LAND",
    ] {
        assert!(matches(p, out), "{p}\n{out}");
    }
    let a = format!(r"(?m)^\s*{}\s+wt-a\(a\)\s+committed\s+\S+\s+10\s+2/2\s+0/0\s+\d+\s+landed \(2 attempts\)$", h.a);
    assert!(matches(&a, out), "{a}\n{out}");
    let b = format!(r"(?m)^\s*{}\s+wt-b\(b\)\s+aborted\s+\S+\s+5\s+5/0\s+3/4\s+\d+\s+rejected$", h.b);
    assert!(matches(&b, out), "{b}\n{out}");
}

/// A new temporary directory (outside any repository), removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> TempDir {
        static N: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir()
            .join(format!("{prefix}{}-{nanos}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir).unwrap();
        TempDir(dir.canonicalize().unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// TS: '--db reads a copy of the store without a repository'
#[test]
fn db_reads_a_copy_of_the_store_without_a_repository() {
    let h = History::new();
    let sb = &h.sb;
    let tmp = TempDir::new("mascc-conf-metrics-");
    let copy = tmp.path().join("archived.db");
    let store = sb.store_path();
    fs::copy(&store, &copy).unwrap();
    for ext in ["-wal", "-shm"] {
        let from = PathBuf::from(format!("{}{ext}", store.s()));
        if from.exists() {
            fs::copy(&from, format!("{}{ext}", copy.s())).unwrap();
        }
    }
    let res = sb.mascc(&argv![cmd::METRICS, "--json", "--db", &copy], tmp.path());
    assert_eq!(res.code, 0, "{}", res.stderr);
    let out: Value = serde_json::from_str(&res.stdout).unwrap();
    assert_eq!(stable(&out["transactions"]), stable(&h.metrics(&[])["transactions"]));
    assert_eq!(out["summary"]["noticesQueued"], 4);

    let nope = tmp.path().join("nope.db");
    let missing = sb.mascc(&argv![cmd::METRICS, "--db", &nope], tmp.path());
    assert_eq!(missing.code, 1);
    assert!(matches("no such database", &missing.stderr), "{}", missing.stderr);
    assert!(!nope.exists(), "does not create the file");
    assert_eq!(sb.mascc(cmd::METRICS, tmp.path()).code, 1, "without --db a repository is required");
}

// TS: 'usage errors'
#[test]
fn usage_errors() {
    let h = History::new();
    let both = h.sb.mascc(&argv![cmd::METRICS, "--json", "--csv"], &h.sb.main);
    assert_eq!(both.code, 1);
    assert!(matches("mutually exclusive", &both.stderr), "{}", both.stderr);
    let bad = h.sb.mascc(&argv![cmd::METRICS, "--since", "yesterday-ish"], &h.sb.main);
    assert_eq!(bad.code, 1);
    assert!(matches("--since", &bad.stderr), "{}", bad.stderr);
}

// ---------------------------------------------------------------- metrics over chosen times

// TS: 'committedPerHour counts committed work over its span; open work lasts until now'
#[test]
fn over_chosen_times_committed_per_hour_and_open_work_lasts_until_now() {
    let sb = Sandbox::with(
        RepoOptions::new().workspaces(&["c", "d", "e", "f"]).files(&[("c.txt", "c\n"), ("d.txt", "d\n"), ("e.txt", "e\n"), ("f.txt", "f\n")]),
    );
    let agent = |name: &str| ClaudeAgent::new(&sb, name, sb.wt(name));
    let write = |name: &str| {
        agent(name).edit(&format!("{name}.txt"), &format!("{name}\n"), &format!("{name}!\n"));
    };
    let landed = |name: &str| {
        agent(name).commit(name);
        let r = sb.mascc(&argv![cmd::LAND, "--json"], sb.wt(name));
        assert_eq!(r.code, land::exit::LANDED, "{}{}", r.stdout, r.stderr);
    };
    at(&sb, T0 - H);
    write("f"); // aborted work that began before the committed ones and ends after them: it doesn't stretch their span
    at(&sb, T0);
    write("c");
    at(&sb, T0 + H / 2);
    write("d");
    at(&sb, T0 + H);
    landed("c");
    at(&sb, T0 + 2 * H);
    landed("d");
    at(&sb, T0 + 3 * H);
    write("e");
    at(&sb, T0 + 3 * H + H / 2);
    assert_eq!(sb.mascc(cmd::DROP, sb.wt("f")).code, 0);
    at(&sb, T0 + 4 * H);
    let out = sb.json(cmd::METRICS, &sb.main);
    let by = |wt: &str| out["transactions"].as_array().unwrap().iter().find(|t| t["workspace"] == wt).unwrap().clone();
    assert_eq!(stable(&json!([by("wt-c")["beganAt"], by("wt-c")["endedAt"]])), stable(&json!([T0, T0 + H])));
    assert_eq!(stable(&json!([by("wt-d")["beganAt"], by("wt-d")["endedAt"]])), stable(&json!([T0 + H / 2, T0 + 2 * H])));
    assert_eq!(stable(&json!([by("wt-f")["status"], by("wt-f")["durationMs"]])), stable(&json!(["aborted", 4 * H + H / 2])));
    let e = by("wt-e");
    assert_eq!(
        stable(&json!({"status": e["status"], "endedAt": e["endedAt"], "durationMs": e["durationMs"]})),
        stable(&json!({"status": "open", "endedAt": null, "durationMs": H}))
    );
    assert_eq!(stable(&out["summary"]["committedPerHour"]), stable(&json!(1)), "2 committed over 2 h");
    assert_eq!(out["summary"]["open"], 1);
    assert_eq!(stable(&out["summary"]["to"]), stable(&json!(T0 + 4 * H)));
    // Lower median of 1 h (c), 1.5 h (d), 1 h (e, open until now) and 4.5 h (f).
    assert_eq!(stable(&out["summary"]["medianTxnDurationMs"]), stable(&json!(H)));
    // The same history, an hour later: the open work is an hour longer.
    at(&sb, T0 + 5 * H);
    let later = sb.json(cmd::METRICS, &sb.main);
    let e = later["transactions"].as_array().unwrap().iter().find(|t| t["workspace"] == "wt-e").unwrap().clone();
    assert_eq!(stable(&e["durationMs"]), stable(&json!(2 * H)));
}
