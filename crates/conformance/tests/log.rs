//! Conformance: the read-side commands over a history recorded through hook events: `log` (filters, git-log-like
//! options, --accesses, --follow), `sessions`, `contention`, `status`, `debug capture`, and every command's --help.
//! What depends on the clock (a call two days old, an idle session, log's day separators, a relative
//! --since) sets it with MASCC_NOW.
//!
//! A recorded history several tests share is a [`Shared`] fixture: built by the first of its tests, used by one
//! test at a time, removed after the last.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Map, Value};

const S1: &str = "aaaaaaaa-1111-4000-8000-000000000001";
const S2: &str = "bbbbbbbb-2222-4000-8000-000000000002";
const SUB: &str = "agent99xyz";
const S4: &str = "cccccccc-3333-4000-8000-000000000003";

fn s3() -> String {
    format!("{S1}/{SUB}")
}

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "l1\nl2\nl3\nl4\nl5\nl6\n"),
    ("README.md", "r1\nr2\nr3\nr4\nr5\nr6\nr7\n"),
    ("lib.py", "one\n"),
    ("other.py", "o1\no2\no3\n"),
    ("old.txt", "a\nb\n"),
];

static SEQ: AtomicU64 = AtomicU64::new(0);

fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

fn rx(re: &str) -> Regex {
    Regex::new(re).expect("a regex")
}

/// A field of an object, with a missing one told apart from null (TS: deepStrictEqual of `undefined` and `null`).
fn field(v: &Value, k: &str) -> Value {
    v.get(k).cloned().unwrap_or_else(|| json!("<undefined>"))
}

fn arr(v: &Value) -> &Vec<Value> {
    v.as_array().unwrap_or_else(|| panic!("not an array: {v}"))
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or_else(|| panic!("not a number: {v}"))
}

// ---------------------------------------------------------------- times

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_millis() as i64
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let sod = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", sod / 3600, sod % 3600 / 60, sod % 60, ms.rem_euclid(1000))
}

/// The local time zone's offset from UTC at a time, in seconds (`date +%z`: BSD `-r`, GNU `-d @`).
fn utc_offset(epoch_s: i64) -> i64 {
    for args in [vec!["-r".to_string(), epoch_s.to_string(), "+%z".into()], vec!["-d".into(), format!("@{epoch_s}"), "+%z".into()]] {
        let Ok(o) = Command::new("date").args(&args).output() else { continue };
        let t = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !o.status.success() || t.len() != 5 {
            continue;
        }
        let sign = if t.starts_with('-') { -1 } else { 1 };
        let h: i64 = t[1..3].parse().expect("hours");
        let m: i64 = t[3..5].parse().expect("minutes");
        return sign * (h * 3600 + m * 60);
    }
    panic!("date +%z failed");
}

/// `new Date(y, m - 1, d, h).getTime()`: a local time.
fn local_ms(y: i64, m: i64, d: i64, h: i64) -> i64 {
    let utc = days_from_civil(y, m, d) * 86_400 + h * 3600;
    let guess = utc - utc_offset(utc);
    (utc - utc_offset(guess)) * 1000
}

/// The local date of a time, `YYYY-MM-DD`.
fn local_date(ms: i64) -> String {
    let s = ms.div_euclid(1000);
    let (y, m, d) = civil_from_days((s + utc_offset(s)).div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// A time between two hook calls, as an ISO date (the store's times are milliseconds; leave a margin on each side).
fn mark() -> String {
    std::thread::sleep(Duration::from_millis(15));
    let t = iso(now_ms());
    std::thread::sleep(Duration::from_millis(15));
    t
}

fn is_call_line(l: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| rx(r"^\d\d:\d\d:\d\d\.\d{3} ")).is_match(l)
}

// ---------------------------------------------------------------- a session

/// A Claude Code session (or one of its subagents) whose tool calls may last a given time, fail, or never finish.
struct Session<'a> {
    sb: &'a Sandbox,
    id: String,
    cwd: PathBuf,
    agent: Option<(String, String)>,
    env: Vec<(String, String)>,
}

impl<'a> Session<'a> {
    fn new(sb: &'a Sandbox, id: &str, cwd: impl AsRef<Path>) -> Self {
        Session { sb, id: id.to_string(), cwd: cwd.as_ref().to_path_buf(), agent: None, env: Vec::new() }
    }

    fn agent(mut self, id: &str, kind: &str) -> Self {
        self.agent = Some((id.to_string(), kind.to_string()));
        self
    }

    fn env(mut self, k: &str, v: &str) -> Self {
        self.env.push((k.to_string(), v.to_string()));
        self
    }

    fn payload(&self, event: &str, extra: Value) -> Value {
        let mut p = Map::new();
        p.insert("session_id".into(), json!(self.id));
        let transcript = self.sb.home.join(".claude").join("projects").join("log").join(format!("{}.jsonl", self.id));
        p.insert("transcript_path".into(), json!(transcript.s()));
        p.insert("cwd".into(), json!(self.cwd.s()));
        p.insert("hook_event_name".into(), json!(event));
        if let Value::Object(x) = extra {
            p.extend(x);
        }
        if let Some((id, kind)) = &self.agent {
            p.insert("agent_id".into(), json!(id));
            p.insert("agent_type".into(), json!(kind));
        }
        Value::Object(p)
    }

    fn event(&self, name: &str, extra: Value) -> HookResult {
        let env: Vec<(&str, &str)> = self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.sb.hook_as(&self.payload(name, extra), AgentKind::ClaudeCode, &env)
    }

    /// Pre, `run`, then Post (or PostToolUseFailure with `fail`); `pending` sends the Pre only. Returns the tool_use_id.
    fn call_with(&self, tool: &str, input: Value, run: Option<&dyn Fn() -> Value>, ms: u64, fail: Option<&str>, pending: bool) -> String {
        let id = format!("toolu_log_{}_{}", std::process::id(), next_seq());
        let base = json!({"permission_mode": "default", "tool_name": tool, "tool_input": input, "tool_use_id": id});
        assert_eq!(self.event("PreToolUse", base.clone()).code, 0);
        if pending {
            return id;
        }
        let response = run.map(|r| r()).unwrap_or_else(|| json!({}));
        let mut extra = base;
        let post = match fail {
            Some(error) => {
                extra["error"] = json!(error);
                extra["duration_ms"] = json!(ms);
                self.event("PostToolUseFailure", extra)
            }
            None => {
                extra["tool_response"] = response;
                extra["duration_ms"] = json!(ms);
                self.event("PostToolUse", extra)
            }
        };
        assert_eq!(post.code, 0);
        id
    }

    fn call(&self, tool: &str, input: Value, run: impl Fn() -> Value) -> String {
        self.call_with(tool, input, Some(&run), 5, None, false)
    }

    fn call_ms(&self, tool: &str, input: Value, ms: u64, run: impl Fn() -> Value) -> String {
        self.call_with(tool, input, Some(&run), ms, None, false)
    }

    fn read(&self, rel: &str) -> String {
        let file = self.cwd.join(rel);
        self.call("Read", json!({"file_path": file.s()}), || {
            let content = fs::read_to_string(&file).expect("read");
            let n = content.matches('\n').count();
            json!({"type": "text", "file": {"filePath": file.s(), "content": content, "numLines": n, "startLine": 1, "totalLines": n}})
        })
    }

    fn edit_ms(&self, rel: &str, from: &str, to: &str, ms: u64) -> String {
        let file = self.cwd.join(rel);
        let input = json!({"file_path": file.s(), "old_string": from, "new_string": to, "replace_all": false});
        self.call_ms("Edit", input, ms, || {
            let before = fs::read_to_string(&file).expect("read");
            assert!(before.contains(from), "{rel} has no {}", to_json(&json!(from)));
            fs::write(&file, before.replacen(from, to, 1)).expect("write");
            json!({"filePath": file.s(), "oldString": from, "newString": to, "originalFile": before, "structuredPatch": [],
                   "userModified": false, "replaceAll": false})
        })
    }

    fn edit(&self, rel: &str, from: &str, to: &str) -> String {
        self.edit_ms(rel, from, to, 5)
    }

    fn write(&self, rel: &str, content: &str) -> String {
        let file = self.cwd.join(rel);
        self.call("Write", json!({"file_path": file.s(), "content": content}), || {
            let existed = file.exists();
            fs::write(&file, content).expect("write");
            json!({"type": if existed { "update" } else { "create" }, "filePath": file.s(), "content": content, "structuredPatch": []})
        })
    }
}

// ---------------------------------------------------------------- a shared fixture

/// A fixture shared by the tests of one `describe` (its `before`): built by the first test that runs, used by one test
/// at a time, dropped (the sandbox removed) after the last of its `tests`.
struct Shared<T> {
    slot: Mutex<Option<T>>,
    done: AtomicUsize,
    tests: usize,
}

impl<T> Shared<T> {
    const fn new(tests: usize) -> Self {
        Shared { slot: Mutex::new(None), done: AtomicUsize::new(0), tests }
    }

    fn run(&self, build: fn() -> T, f: impl FnOnce(&T)) {
        let mut g = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            *g = Some(build());
        }
        let r = catch_unwind(AssertUnwindSafe(|| f(g.as_ref().expect("the fixture"))));
        if self.done.fetch_add(1, Ordering::SeqCst) + 1 == self.tests {
            *g = None;
        }
        drop(g);
        if let Err(e) = r {
            resume_unwind(e);
        }
    }
}

// ---------------------------------------------------------------- log, sessions, contention, status

struct Recorded {
    sb: Sandbox,
    a: PathBuf,
    b: PathBuf,
    /// Times between calls: after the first call; after the README edits; after everything.
    after_old: String,
    after_readme: String,
    end: String,
    ids: HashMap<&'static str, String>,
}

impl Recorded {
    fn id(&self, k: &str) -> &str {
        &self.ids[k]
    }

    /// `log --json` with options (and a `--` pathspec after them).
    fn log(&self, args: &[&str]) -> Vec<Value> {
        let (opts, paths) = match args.iter().position(|a| *a == "--") {
            Some(i) => (&args[..i], &args[i..]),
            None => (args, &[][..]),
        };
        let r = self.sb.mascc(&argv!["log", opts, "--json", paths], &self.sb.main);
        assert_eq!(r.code, 0, "{}", r.stderr);
        serde_json::from_str::<Value>(&r.stdout).expect("JSON").as_array().expect("an array").clone()
    }
}

static RECORDED: Shared<Recorded> = Shared::new(14);

fn recorded(f: impl FnOnce(&Recorded)) {
    RECORDED.run(build_recorded, f);
}

fn build_recorded() -> Recorded {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let a = sb.wt("a");
    let b = sb.wt("b");
    let mut ids: HashMap<&'static str, String> = HashMap::new();
    let (after_old, after_readme, end);
    {
        let alice = Session::new(&sb, S1, &a).env(env::AGENT, "alice");
        let sub = Session::new(&sb, S1, &a).agent(SUB, "Explore");
        let bob = Session::new(&sb, S2, &b);
        let idle = Session::new(&sb, S4, &sb.main);
        idle.event("SessionStart", json!({"source": "startup"}));
        alice.event("SessionStart", json!({"source": "startup"}));
        bob.event("SessionStart", json!({"source": "startup"}));
        // lib.py differs in wt-b (committed without a hook): bob's write starts from another version than alice's read.
        sb.write_file(&b, "lib.py", "two\n");
        git(&b, &["commit", "-qam", "lib in b"]);

        ids.insert("old", bob.read("old.txt"));
        after_old = mark();
        // src/app.py: two writers on overlapping lines of one version (old L3-4 and old L4-5).
        ids.insert("appA", alice.edit_ms("src/app.py", "l3\nl4\n", "L3\nL4\nn1\nn2\n", 12));
        ids.insert("appB", bob.edit_ms("src/app.py", "l4\nl5\n", "X4\n", 1500));
        // README.md: two writers on disjoint lines.
        ids.insert("readmeA", alice.edit("README.md", "r1\n", "R1\n"));
        ids.insert("readmeB", bob.edit("README.md", "r5\nr6\n", "R5\nR6\nR6b\n"));
        after_readme = mark();
        // lib.py: alice reads, then bob writes (from another version): read-before-write, file-level.
        ids.insert("libRead", alice.read("lib.py"));
        ids.insert("libWrite", bob.write("lib.py", "three\n"));
        // other.py: alice, then her subagent (after her change): file-level, subagent.
        ids.insert("otherA", alice.edit("other.py", "o1\no2\n", "O1\nO2\n"));
        ids.insert("otherSub", sub.edit("other.py", "O1\nO2\n", "P1\nP2\nP3\n"));
        // solo.py: one writer only.
        ids.insert("solo", alice.write("solo.py", "solo = 1\n"));
        // A Grep (a predicate), a long Bash, a failed Read, and a call that never finishes.
        let a2 = a.clone();
        ids.insert(
            "grep",
            sub.call("Grep", json!({"pattern": "def foo", "path": "src", "output_mode": "files_with_matches"}), move || {
                let names: Vec<String> = ["src/app.py", "src/b.py", "x"].iter().map(|f| a2.join(f).s().to_string()).collect();
                json!({"mode": "files_with_matches", "filenames": names, "numFiles": 3})
            }),
        );
        sub.event("SubagentStop", json!({"stop_hook_active": false}));
        ids.insert(
            "bash",
            bob.call_ms(
                "Bash",
                json!({"command": format!("npm test -- --reporter=spec {}", "x".repeat(100)), "description": "tests"}),
                65_000,
                || json!({"stdout": "ok", "stderr": "", "interrupted": false, "isImage": false}),
            ),
        );
        ids.insert(
            "failed",
            bob.call_with("Read", json!({"file_path": b.join("nope.txt").s()}), None, 5, Some("File does not exist."), false),
        );
        ids.insert("pending", alice.call_with("Bash", json!({"command": "sleep 100", "description": "wait"}), None, 5, None, true));
        end = mark();
    }
    assert_eq!(sb.errors_log(), None);
    Recorded { sb, a, b, after_old, after_readme, end, ids }
}

// ---- log ----

// TS: 'log --reverse lists calls oldest first with summaries and marks'
#[test]
fn log_reverse_lists_calls_oldest_first_with_summaries_and_marks() {
    recorded(|fx| {
        let sb = &fx.sb;
        let r = sb.mascc(cmd::LOG, &sb.main);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let all: Vec<&str> = r.stdout.trim_end().split('\n').filter(|l| is_call_line(l)).collect();
        // Boundaries are listed among the calls: the subagent's end, and a test command that passed.
        let boundary = rx(r" boundary ");
        let first_word = rx(r"^\S+ ");
        let spaces = rx(r"\s+");
        let bounds: Vec<String> = all
            .iter()
            .filter(|l| boundary.is_match(l))
            .map(|l| spaces.replace_all(&first_word.replace(l, ""), " ").into_owned())
            .collect();
        assert_eq!(
            bounds,
            vec![
                "wt-a(a) aaaaaaaa/agent9 boundary subagent `Explore` finished".to_string(),
                format!("wt-b(b) bbbbbbbb boundary `npm test -- --reporter=spec {}…` passed", "x".repeat(51)),
            ]
        );
        let lines: Vec<&str> = all.iter().filter(|l| !boundary.is_match(l)).copied().collect();
        assert_eq!(lines.len(), 14, "{}", r.stdout);
        assert!(rx(r"wt-b\(b\)\s+bbbbbbbb\s+Read\s+✓ R old\.txt:L1-2").is_match(lines[0]), "{}", lines[0]);
        assert!(rx(r"wt-a\(a\)\s+aaaaaaaa\s+Edit\s+✓ W src/app\.py:L3-4→L3-6 12ms").is_match(&r.stdout), "{}", r.stdout);
        assert!(rx(r"Edit\s+✓ W src/app\.py:L4-5→L4 1\.5s").is_match(&r.stdout), "{}", r.stdout);
        assert!(rx(r"aaaaaaaa/agent9\s+Grep\s+✓ P def foo in src \(3 matches\)").is_match(&r.stdout), "{}", r.stdout);
        assert!(rx(r"Bash\s+✓ X npm test -- --reporter=spec x+… 1m05s").is_match(&r.stdout), "{}", r.stdout);
        let bash = r.stdout.split('\n').find(|l| l.contains("X npm test")).expect("the Bash line");
        assert!(bash.encode_utf16().count() < 140, "{bash}");
        assert!(rx(r"bbbbbbbb\s+Read\s+✗ nope\.txt 5ms").is_match(&r.stdout), "{}", r.stdout);
        assert!(rx(r"error: File does not exist\.").is_match(&r.stdout), "{}", r.stdout);
        let last = lines.last().expect("a line");
        assert!(rx(r"Bash\s+… sleep 100$").is_match(last), "{last}");
    });
}

// TS: 'log --json returns calls with accesses, resources and parsed detail'
#[test]
fn log_json_returns_calls_with_accesses_resources_and_detail() {
    recorded(|fx| {
        let calls = fx.log(&["--reverse"]);
        assert_eq!(calls.len(), 14);
        let ts: Vec<f64> = calls.iter().map(|c| num(&c["ts"])).collect();
        let mut sorted = ts.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(ts, sorted);
        let grep = calls.iter().find(|c| c["tool_use_id"] == fx.id("grep")).expect("the Grep");
        assert_eq!(grep["session_id"], s3());
        assert_eq!(grep["accesses"][0]["mode"], "predicate");
        assert_eq!(grep["accesses"][0]["resource"]["kind"], "predicate");
        assert_eq!(grep["accesses"][0]["detail"]["matches"], json!(["src/app.py", "src/b.py", "x"]));
        let edit = calls.iter().find(|c| c["tool_use_id"] == fx.id("appA")).expect("the Edit");
        assert_eq!(Some(edit), calls.iter().find(|c| c["tool_name"] == "Edit"), "the first Edit");
        assert_eq!(edit["accesses"][0]["resource"]["path"], "src/app.py");
        assert_eq!(edit["accesses"][0]["old_start"], 3);
        assert_eq!(edit["input"]["file_path"], format!("{}/src/app.py", fx.a.s()));
        assert_eq!(edit["duration_ms"], 12);
        assert!(edit.get("pre_state_json").is_none());
        let pending = calls.last().expect("a call");
        assert_eq!(pending["tool_use_id"], fx.id("pending"));
        assert_eq!(pending["status"], "pending");
        assert_eq!(field(pending, "duration_ms"), Value::Null);
    });
}

// TS: 'log filters: --since, --workspace, --session, --tool, --path, --limit'
#[test]
fn log_filters_since_workspace_session_tool_path_limit() {
    recorded(|fx| {
        let ids_ = |args: &[&str]| fx.log(&argv!["--reverse", args].iter().map(String::as_str).collect::<Vec<_>>());
        let b = fx.b.s();
        assert_eq!(ids_(&["--since", "1h"]).len(), 14);
        assert_eq!(ids_(&["--since", &fx.after_old]).len(), 13);
        assert!(ids_(&["--workspace", "wt-b"]).iter().all(|c| c["workspace_root"] == b));
        let idv = |v: Vec<Value>| v.iter().map(|c| c["id"].clone()).collect::<Vec<_>>();
        assert_eq!(idv(ids_(&["--workspace", "b"])), idv(ids_(&["--workspace", "wt-b"])));
        assert_eq!(ids_(&["--workspace", "nope"]).len(), 0);
        let s1 = ids_(&["--session", "aaaaaaaa"]);
        assert!(s1.iter().any(|c| c["session_id"] == s3()) && s1.iter().any(|c| c["session_id"] == S1));
        assert!(ids_(&["--session", "aaaaaaaa/agent"]).iter().all(|c| c["session_id"] == s3()));
        assert!(ids_(&["--session", "bbbb"]).iter().all(|c| c["session_id"] == S2));
        let tools = |v: &[Value]| v.iter().map(|c| c["tool_name"].clone()).collect::<Vec<_>>();
        assert_eq!(tools(&ids_(&["--tool", "Grep"])), vec![json!("Grep")]);
        let app = ids_(&["--path", "app.py"]);
        assert_eq!(app.len(), 2, "the Grep mentions app.py only in its matches, so it does not match");
        assert!(app.iter().all(|c| c["tool_name"] == "Edit"));
        assert_eq!(ids_(&["--path", "nope.txt"]).len(), 1, "a call without accesses matches by its input");
        let last3 = ids_(&["--limit", "3"]);
        assert_eq!(tools(&last3), vec![json!("Bash"), json!("Read"), json!("Bash")]);
        assert_eq!(last3[2]["status"], "pending");
    });
}

// TS: 'log is git-log-like: newest first, -n, --until, --oneline, --agent, -- <path>'
#[test]
fn log_is_git_log_like() {
    recorded(|fx| {
        let sb = &fx.sb;
        let all = fx.log(&[]);
        let ts: Vec<f64> = all.iter().map(|c| num(&c["ts"])).collect();
        let mut sorted = ts.clone();
        sorted.sort_by(|a, b| b.partial_cmp(a).unwrap());
        assert_eq!(ts, sorted);
        assert_eq!(all[0]["status"], "pending", "the newest call first");
        let out = sb.mascc(&["log"], &sb.main).stdout;
        let text: Vec<&str> = out.trim_end().split('\n').filter(|l| is_call_line(l)).collect();
        assert!(rx(r"Bash\s+… sleep 100$").is_match(text[0]), "{}", text[0]);
        let last = text.last().expect("a line");
        assert!(rx(r"wt-b\(b\)\s+bbbbbbbb\s+Read\s+✓ R old\.txt:L1-2").is_match(last), "{last}");
        // -n / --max-count: the newest n.
        let idv = |v: &[Value]| v.iter().map(|c| c["id"].clone()).collect::<Vec<_>>();
        assert_eq!(idv(&fx.log(&["-n", "2"])), idv(&all[..2]));
        assert_eq!(idv(&fx.log(&["--max-count", "2"])), idv(&all[..2]));
        assert_eq!(sb.mascc(&["log", "-n", "2", "--limit", "2"], &sb.main).code, 1);
        // --until (and --since).
        let tuids = |v: &[Value]| v.iter().map(|c| c["tool_use_id"].clone()).collect::<Vec<_>>();
        assert_eq!(tuids(&fx.log(&["--until", &fx.after_old])), vec![json!(fx.id("old"))], "only the first call");
        assert_eq!(
            tuids(&fx.log(&["--reverse", "--since", &fx.after_old, "--until", &fx.after_readme])),
            ["appA", "appB", "readmeA", "readmeB"].iter().map(|k| json!(fx.id(k))).collect::<Vec<_>>()
        );
        // --agent: by label (and its subagents), by subagent type.
        let alice = fx.log(&["--agent", "alice"]);
        assert!(!alice.is_empty() && alice.iter().all(|c| c["session_id"] == S1 || c["session_id"] == s3()));
        assert!(alice.iter().any(|c| c["session_id"] == s3()), "alice's subagent counts");
        let explore = fx.log(&["--agent", "Explore"]);
        assert!(!explore.is_empty() && explore.iter().all(|c| c["session_id"] == s3()));
        assert_eq!(fx.log(&["--agent", "nobody"]).len(), 0);
        // -- <path>: a file, or a directory, relative to the current directory.
        let tools = |v: &[Value]| v.iter().map(|c| c["tool_name"].clone()).collect::<Vec<_>>();
        assert_eq!(tools(&fx.log(&["--", "src/app.py"])), vec![json!("Edit"), json!("Edit")]);
        assert_eq!(fx.log(&["--", "src"]).len(), 2, "everything under src/ (the Grep only searched it)");
        assert_eq!(fx.log(&["--", "src/app"]).len(), 0, "a pathspec is a file or a directory, not a substring");
        assert_eq!(fx.log(&["--", "nope.txt"]).len(), 1, "input fallback for a call without accesses");
        assert_eq!(fx.log(&["--", "lib.py", "solo.py"]).len(), 3);
        // --oneline: one short line per call, no times, no marks.
        let out = sb.mascc(&["log", "--oneline", "-n", "3"], &sb.main).stdout;
        let one: Vec<&str> = out.trim_end().split('\n').collect();
        assert_eq!(one.len(), 3);
        assert!(rx(r"^\d+ wt-a\(a\) Bash … sleep 100$").is_match(one[0]), "{}", one[0]);
        assert!(!rx(r"\d\d:\d\d:\d\d").is_match(&one.join("\n")));
    });
}

// TS: 'log --accesses prints one indented line per access with versions'
#[test]
fn log_accesses_prints_one_indented_line_per_access_with_versions() {
    recorded(|fx| {
        let sb = &fx.sb;
        let r = sb.mascc(&["log", "--accesses", "--tool", "Edit", "--workspace", "a"], &sb.main);
        assert_eq!(r.code, 0, "{}", r.stderr);
        // The short id of a blob (the versions are the files' git blob ids).
        let blob = |content: &str| {
            let f = sb.base.join(format!("blob-{}", next_seq()));
            fs::write(&f, content).expect("write");
            git(&sb.main, &["hash-object", f.s()])[..7].to_string()
        };
        let app0 = blob(FILES[0].1);
        let app1 = blob("l1\nl2\nL3\nL4\nn1\nn2\nl5\nl6\n");
        assert!(r.stdout.contains(&format!("\n    W src/app.py:L3-4→L3-6  {app0}→{app1}\n")), "{}", r.stdout);
        let o1 = blob("O1\nO2\no3\n");
        let o2 = blob("P1\nP2\nP3\no3\n");
        assert!(r.stdout.contains(&format!("\n    W other.py:L1-2→L1-3  {o1}→{o2}\n")), "{}", r.stdout);
    });
}

// TS: 'log rejects bad options'
#[test]
fn log_rejects_bad_options() {
    recorded(|fx| {
        let sb = &fx.sb;
        assert_eq!(sb.mascc(&["log", "--since", "yesterday-ish"], &sb.main).code, 1);
        assert_eq!(sb.mascc(&["log", "--limit", "0"], &sb.main).code, 1);
        assert_eq!(sb.mascc(&["log", "--bogus"], &sb.main).code, 1);
        let h = sb.mascc(&["log", "--help"], &sb.main);
        assert_eq!(h.code, 0);
        assert!(rx(r"usage: mascc log").is_match(&h.stdout), "{}", h.stdout);
    });
}

// ---- sessions ----

// TS: 'sessions lists rows with counts and state'
#[test]
fn sessions_lists_rows_with_counts_and_state() {
    recorded(|fx| {
        let sb = &fx.sb;
        let r = sb.mascc(cmd::SESSIONS, &sb.main);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let lines: Vec<&str> = r.stdout.trim_end().split('\n').collect();
        assert!(
            rx(r"^SESSION\s+AGENT\s+WORKSPACE\s+BRANCH\s+STARTED\s+LAST SEEN\s+CALLS\s+READS\s+WRITES\s+FILES W\s+STATE$").is_match(lines[0]),
            "{}",
            lines[0]
        );
        assert!(rx(r"aaaaaaaa\s+alice\s+wt-a\s+a\s").is_match(&r.stdout), "{}", r.stdout);
        assert!(rx(r"(?m)aaaaaaaa/agent9\s+Explore\s+wt-a\s+a\s.*\sended$").is_match(&r.stdout), "{}", r.stdout);
    });
}

// TS: 'sessions --json has stable fields and correct aggregates'
#[test]
fn sessions_json_has_stable_fields_and_correct_aggregates() {
    recorded(|fx| {
        let sb = &fx.sb;
        let list = sb.json(cmd::SESSIONS, &sb.main);
        let list = arr(&list);
        assert_eq!(list.iter().map(|s| s["id"].clone()).collect::<Vec<_>>(), vec![json!(S4), json!(S1), json!(S2), json!(s3())]);
        let by: HashMap<String, &Value> = list.iter().map(|s| (s["id"].as_str().unwrap().to_string(), s)).collect();
        let s1 = by[S1];
        assert_eq!(
            json!({"calls": s1["calls"], "reads": s1["reads"], "writes": s1["writes"], "files_written": s1["files_written"], "label": s1["label"]}),
            json!({"calls": 6, "reads": 1, "writes": 4, "files_written": 4, "label": "alice"})
        );
        assert_eq!(s1["state"], "active");
        let s2 = by[S2];
        assert_eq!(json!([s2["calls"], s2["reads"], s2["writes"], s2["files_written"], s2["state"]]), json!([6, 1, 3, 3, "active"]));
        let s3v = by[&s3()];
        assert_eq!(s3v["state"], "ended");
        assert_eq!(s3v["parent_id"], S1);
        assert_eq!(s3v["agent_type"], "Explore");
        assert_eq!(by[S4]["calls"], 0);
    });
}

// TS: 'sessions --since narrows counts and hides sessions not seen since'
#[test]
fn sessions_since_narrows_counts_and_hides_sessions_not_seen_since() {
    recorded(|fx| {
        let sb = &fx.sb;
        let recent = sb.json(&argv![cmd::SESSIONS, "--since", &fx.after_old], &sb.main);
        let recent = arr(&recent);
        assert!(!recent.iter().any(|s| s["id"] == S4), "only started before t, no call since");
        let s2 = recent.iter().find(|s| s["id"] == S2).expect("S2");
        assert_eq!(s2["calls"], 5, "the first Read is excluded");
        assert_eq!(s2["reads"], 0);
    });
}

// ---- contention ----

// TS: 'contention --json classifies ww/rw precision and sorts hottest first'
#[test]
fn contention_json_classifies_ww_rw_precision_and_sorts_hottest_first() {
    recorded(|fx| {
        let sb = &fx.sb;
        let files = sb.json(cmd::CONTENTION, &sb.main);
        let files = arr(&files);
        // Two writers (heat 4) before a writer and a reader (heat 3); then by severity.
        assert_eq!(
            files.iter().map(|f| json!([f["kind"], f["path"], f["heat"]])).collect::<Vec<_>>(),
            vec![json!(["file", "src/app.py", 4]), json!(["file", "other.py", 4]), json!(["file", "README.md", 4]), json!(["file", "lib.py", 3])]
        );
        let by: HashMap<String, &Value> = files.iter().map(|f| (f["path"].as_str().unwrap().to_string(), f)).collect();
        let app = &by["src/app.py"]["findings"][0];
        assert_eq!(app["kind"], "ww");
        assert_eq!(app["precision"], "overlapping");
        assert_eq!(app["lines"], json!({"start": 4, "end": 4}));
        assert_eq!(app["sessions"], json!([S1, S2]));
        assert_eq!(app["first"], S1);
        assert_eq!(field(app, "relation"), Value::Null);
        assert_eq!(arr(&by["src/app.py"]["sessions"]).len(), 2);
        assert_eq!(by["src/app.py"]["sessions"][1]["workspaces"], json!([{"workspace_root": fx.b.s(), "branch": "b"}]));

        let other = &by["other.py"]["findings"][0];
        assert_eq!(other["kind"], "ww");
        assert_eq!(other["precision"], "file-level");
        assert_eq!(other["relation"], "subagent");

        let call_ts: HashMap<String, Value> =
            fx.log(&[]).iter().map(|c| (c["tool_use_id"].as_str().unwrap().to_string(), c["ts"].clone())).collect();
        let writers = arr(&by["src/app.py"]["writers"]);
        assert_eq!(
            writers.iter().map(|w| json!([field(w, "session_id"), field(w, "label")])).collect::<Vec<_>>(),
            vec![json!([S1, "alice"]), json!([S2, null])]
        );
        assert_eq!(by["src/app.py"]["since"], call_ts[fx.id("appB")], "contended from the second writer on");
        assert_eq!(writers[0]["since"], call_ts[fx.id("appA")]);
        assert!(num(&writers[0]["txn_id"]) > 0.0);
        let sids = |v: &Value| arr(v).iter().map(|w| w["session_id"].clone()).collect::<Vec<_>>();
        assert_eq!((sids(&by["lib.py"]["writers"]), sids(&by["lib.py"]["readers"])), (vec![json!(S2)], vec![json!(S1)]));
        let lib = arr(&by["lib.py"]["findings"]);
        assert_eq!(lib.len(), 1);
        assert_eq!(lib[0]["kind"], "rw");
        assert_eq!(lib[0]["reader"], S1);
        assert_eq!(lib[0]["writer"], S2);
        assert_eq!(lib[0]["order"], "read-before-write");
        assert_eq!(lib[0]["precision"], "file-level");

        let readme = &by["README.md"]["findings"][0];
        assert_eq!(readme["kind"], "ww");
        assert_eq!(readme["precision"], "disjoint");
        assert!(!by.contains_key("solo.py"));
        assert!(!by.contains_key("old.txt"));
    });
}

// TS: 'contention text output and --exit-code'
#[test]
fn contention_text_output_and_exit_code() {
    recorded(|fx| {
        let sb = &fx.sb;
        let r = sb.mascc(cmd::CONTENTION, &sb.main);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let head = concat!(
            r"^src/app\.py {2}2 writers, since \d\d:\d\d:\d\d \((?:[^)]*ago|just now)\)\n",
            r" {2}writer {2}aaaaaaaa {2}wt-a\(a\) {2}alice {2}txn #\d+ {2}since [^\n]* {2}W L3-4→L3-6\n",
            r" {2}writer {2}bbbbbbbb {2}wt-b\(b\) {2}txn #\d+ {2}since [^\n]* {2}W L4-5→L4\n",
            r" {2}write-write conflict {2}aaaaaaaa and bbbbbbbb both wrote \(aaaaaaaa first\): overlapping lines L4",
        );
        assert!(rx(head).is_match(&r.stdout), "{}", r.stdout);
        assert!(rx(r"(?m)^lib\.py {2}1 writer, 1 reader, since ").is_match(&r.stdout), "{}", r.stdout);
        assert!(rx(r"\n {2}reader {2}aaaaaaaa ").is_match(&r.stdout), "{}", r.stdout);
        assert!(
            rx(r"write-write conflict {2}aaaaaaaa and aaaaaaaa/agent9 both wrote \(aaaaaaaa first\): file-level \(different versions\) \[subagent\]")
                .is_match(&r.stdout),
            "{}",
            r.stdout
        );
        assert!(
            rx(r"read-write anti-dependency {2}aaaaaaaa read, then bbbbbbbb wrote: file-level \(different versions\)").is_match(&r.stdout),
            "{}",
            r.stdout
        );
        assert!(rx(r"README\.md[\s\S]*disjoint lines").is_match(&r.stdout), "{}", r.stdout);
        assert_eq!(sb.mascc(&argv![cmd::CONTENTION, "--exit-code"], &sb.main).code, 1);
        let narrow = sb.json(&argv![cmd::CONTENTION, "--since", &fx.after_readme], &sb.main);
        assert_eq!(
            arr(&narrow).iter().map(|f| f["path"].clone()).collect::<Vec<_>>(),
            vec![json!("other.py"), json!("lib.py")],
            "the README writes are before t"
        );
    });
}

// TS: 'contention --since excludes earlier accesses'
#[test]
fn contention_since_excludes_earlier_accesses() {
    recorded(|fx| {
        let sb = &fx.sb;
        assert_eq!(sb.json(&argv![cmd::CONTENTION, "--since", &fx.end], &sb.main), json!([]));
        let r = sb.mascc(&argv![cmd::CONTENTION, "--since", &fx.end, "--exit-code"], &sb.main);
        assert_eq!(r.code, 0);
        assert!(rx(r"no contention among active work").is_match(&r.stdout), "{}", r.stdout);
    });
}

// ---- status ----

/// Removes the files the status test writes (its `finally`).
struct StatusFiles<'a>(&'a Recorded);

impl Drop for StatusFiles<'_> {
    fn drop(&mut self) {
        let fx = self.0;
        let _ = fs::remove_file(fx.sb.home.join(".claude").join("settings.json"));
        let _ = fs::remove_dir_all(fx.a.join(".claude"));
        let _ = fs::remove_dir_all(fx.b.join(".claude"));
    }
}

// TS: 'status reports store, workspaces, totals, hooks and errors'
#[test]
fn status_reports_store_workspaces_totals_hooks_and_errors() {
    recorded(|fx| {
        let sb = &fx.sb;
        let (a, b) = (&fx.a, &fx.b);
        let settings = sb.home.join(".claude").join("settings.json");
        let hook = json!({"type": "command", "command": format!("{}=1 node cli.js hook", env::HOOK_MARKER)});
        let _cleanup = StatusFiles(fx);
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            &settings,
            to_json(&json!({"hooks": {"PreToolUse": [{"matcher": "*", "hooks": [hook]}], "Stop": [{"hooks": [{"type": "command", "command": "echo hi"}]}]}})),
        )
        .unwrap();
        fs::create_dir_all(a.join(".claude")).unwrap();
        fs::write(
            a.join(".claude").join("settings.local.json"),
            to_json(&json!({"hooks": {"PostToolUse": [{"matcher": "*", "hooks": [hook]}], "SessionStart": [{"hooks": [hook]}]}})),
        )
        .unwrap();
        fs::create_dir_all(b.join(".claude")).unwrap();
        fs::write(b.join(".claude").join("settings.json"), "{ not json").unwrap();
        // Two payloads that are not JSON: the hook logs each, and does not fail.
        for input in ["first", "second boom"] {
            assert_eq!(sb.mascc_with(cmd::HOOK, a, Some(input), &[(env::HOOK_MARKER, "1")]).code, 0);
        }

        let s = sb.json(cmd::STATUS, a);
        assert_eq!(s["enabled"], true);
        assert_eq!(s["common_dir"], sb.main.join(".git").canonicalize().unwrap().s());
        let user_version = sb.sql("PRAGMA user_version", &[])[0]["user_version"].clone();
        assert_eq!(s["db"]["schema_version"], user_version);
        assert!(num(&s["db"]["size"]) > 0.0);
        assert_eq!(
            arr(&s["workspaces"]).iter().map(|w| json!([w["root"], w["branch"]])).collect::<Vec<_>>(),
            vec![json!([sb.main.s(), "main"]), json!([a.s(), "a"]), json!([b.s(), "b"])]
        );
        let wa = arr(&s["workspaces"]).iter().find(|w| w["root"] == a.s()).expect("wt-a");
        assert_eq!(wa["current"], true);
        assert_eq!(wa["sessions"], 2);
        assert_eq!(wa["calls"], 8);
        assert!(num(&wa["last_activity"]) > 0.0);
        assert_eq!(s["totals"]["calls"], 14);
        assert_eq!(s["raw_capture"]["enabled"], false);
        let hooks: HashMap<String, &Value> = arr(&s["hooks"]).iter().map(|h| (h["path"].as_str().unwrap().to_string(), h)).collect();
        assert_eq!(hooks[settings.s()]["events"], json!(["PreToolUse"]));
        assert_eq!(hooks[a.join(".claude").join("settings.local.json").s()]["events"], json!(["PostToolUse", "SessionStart"]));
        assert_eq!(hooks[a.join(".claude").join("settings.json").s()]["exists"], false);
        let err = hooks[b.join(".claude").join("settings.json").s()]["error"].as_str().unwrap_or("");
        assert!(rx(r"invalid JSON").is_match(err), "{err}");
        let logged = sb.errors_log().expect("errors.log");
        assert_eq!(rx(r"(?m)^\d{4}-\d\d-\d\dT\S+ ").find_iter(&logged).count(), 2, "{logged}");
        assert_eq!(s["errors"]["lines"], logged.trim_end().split('\n').count());
        let last = s["errors"]["last"].as_str().expect("errors.last");
        assert!(logged.trim_end().ends_with(last), "{last}");

        let t = sb.mascc(&argv![cmd::STATUS, "--verbose"], a);
        assert_eq!(t.code, 0, "{}", t.stderr);
        assert!(rx(r"enabled\s+yes").is_match(&t.stdout), "{}", t.stdout);
        assert!(rx(&format!(r"schema\s+v{user_version}")).is_match(&t.stdout), "{}", t.stdout);
        assert!(rx(r"totals\s+\d+ sessions, 14 calls, \d+ accesses").is_match(&t.stdout), "{}", t.stdout);
        assert!(rx(r"\* .*wt-a\s+a\s+2 sessions\s+8 calls").is_match(&t.stdout), "{}", t.stdout);
        assert!(rx(r"local\s+.*settings\.local\.json\s+installed \(2 events\)").is_match(&t.stdout), "{}", t.stdout);
        assert!(rx(&format!(r"errors\.log\s+{} lines", s["errors"]["lines"])).is_match(&t.stdout), "{}", t.stdout);
        assert!(rx(r"last: ").is_match(&t.stdout), "{}", t.stdout);
        let captured = sb.mascc_with(&argv![cmd::STATUS, "--json"], a, None, &[(env::CAPTURE, "1")]).stdout;
        assert!(rx(r#""env": true"#).is_match(&captured), "{captured}");
    });
}

// TS: 'every command supports --help'
#[test]
fn every_command_supports_help() {
    recorded(|fx| {
        let sb = &fx.sb;
        for c in ["log", "sessions", "contention", "status", "debug", "diff", "check", "prepare", "abort", "test-status", "daemon"] {
            let r = sb.mascc(&[c, "--help"], &sb.main);
            assert_eq!(r.code, 0, "{c}");
            assert!(rx(&format!("usage: mascc {c}")).is_match(&r.stdout), "{}", r.stdout);
        }
    });
}

// ---------------------------------------------------------------- old times (MASCC_NOW)

// Times hook events produce only with the clock set (MASCC_NOW per event and per command, spec/gaps.md U2, U10): a call
// two days old, a session last seen five days ago, one 31 minutes ago and one 29 minutes ago.

const OLD: &str = "cccccccc-0ld0-4000-8000-000000000005";
const LATE: &str = "dddddddd-1a7e-4000-8000-000000000006";
const FRESH: &str = "eeeeeeee-f2e5-4000-8000-000000000007";
const DAY: i64 = 86_400_000;

struct OldTimes {
    sb: Sandbox,
    /// "Now" for every command: local noon, so that the last 10 minutes are on today's date in any time zone.
    now: i64,
    t0: i64,
}

impl OldTimes {
    fn json<A: AsRef<str>>(&self, args: &[A]) -> Value {
        self.sb.json(args, &self.sb.main)
    }
}

static OLD_TIMES: Shared<OldTimes> = Shared::new(3);

fn old_times(f: impl FnOnce(&OldTimes)) {
    OLD_TIMES.run(build_old_times, f);
}

fn build_old_times() -> OldTimes {
    let now = local_ms(2026, 11, 20, 12);
    let t0 = now - 10 * 60_000;
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    {
        let at = |t: i64| sb.set_env(env::NOW, t.to_string());
        let a = sb.wt("a");
        let b = sb.wt("b");
        at(now - 5 * DAY);
        Session::new(&sb, OLD, &sb.main).event("SessionStart", json!({"source": "startup"}));
        let alice = Session::new(&sb, S1, &a);
        let bob = Session::new(&sb, S2, &b);
        // A call two days old, and recent ones.
        at(now - 2 * DAY);
        bob.read("old.txt");
        at(now - 31 * 60_000);
        Session::new(&sb, LATE, &sb.main).event("SessionStart", json!({"source": "startup"}));
        at(now - 29 * 60_000);
        Session::new(&sb, FRESH, &sb.main).event("SessionStart", json!({"source": "startup"}));
        at(t0);
        alice.event("SessionStart", json!({"source": "startup"}));
        at(t0 + 10_000);
        alice.edit("src/app.py", "l3\nl4\n", "L3\nL4\nn1\nn2\n");
        at(t0 + 40_000);
        bob.read("lib.py");
        at(t0 + 100_000);
        alice.call_with("Bash", json!({"command": "sleep 100", "description": "wait"}), None, 5, None, true);
        at(now);
    }
    assert_eq!(sb.errors_log(), None);
    OldTimes { sb, now, t0 }
}

/// `indexOf`: -1 when absent.
fn index_of(s: &str, sub: &str) -> i64 {
    s.find(sub).map_or(-1, |i| i as i64)
}

// TS: 'log: a day separator before an older day\'s calls; relative --since and --until'
#[test]
fn old_times_log_day_separators_relative_since_and_until() {
    old_times(|fx| {
        let (sb, now) = (&fx.sb, fx.now);
        let sep = |t: i64| format!("── {} ──", local_date(t));
        let days = |text: &str| text.split('\n').filter(|l| l.contains("── ")).map(|l| l.trim().to_string()).collect::<Vec<_>>();
        // Oldest first: a day line before the older day's calls, and another when today's begin.
        let r = sb.mascc(cmd::LOG, &sb.main);
        assert_eq!(r.code, 0, "{}", r.stderr);
        assert_eq!(days(&r.stdout), vec![sep(now - 2 * DAY), sep(now)], "{}", r.stdout);
        // Newest first: today's calls need none; the day line comes before the older day's calls.
        let newest = sb.mascc(&["log"], &sb.main).stdout;
        assert_eq!(days(&newest), vec![sep(now - 2 * DAY)], "{newest}");
        assert!(index_of(&newest, "── ") > index_of(&newest, "sleep 100"), "{newest}");
        assert!(index_of(&newest, "── ") < index_of(&newest, "old.txt"), "{newest}");
        let calls = |args: &[&str]| -> Vec<String> {
            arr(&fx.json(&argv!["log", args])).iter().map(|c| c["tool_name"].as_str().unwrap_or("").to_string()).collect()
        };
        assert_eq!(calls(&[]), ["Bash", "Read", "Edit", "Read"]);
        assert_eq!(calls(&["--since", "1h"]), ["Bash", "Read", "Edit"], "the 2-day-old call is left out");
        assert_eq!(calls(&["--since", "9m"]), ["Bash"], "relative to MASCC_NOW: only the call 8m20s ago");
        assert_eq!(calls(&["--since", &iso(now - 3 * DAY)]), ["Bash", "Read", "Edit", "Read"]);
        assert_eq!(calls(&["--until", "1d"]), ["Read"], "only the 2-day-old call");
        assert_eq!(calls(&["--until", &iso(now - DAY)]), ["Read"]);
    });
}

// TS: 'sessions: idle after 30 minutes unseen; --since 1h hides it and narrows the counts'
#[test]
fn old_times_sessions_idle_after_30_minutes_unseen() {
    old_times(|fx| {
        let sb = &fx.sb;
        let all = fx.json(cmd::SESSIONS);
        let all = arr(&all);
        let find = |id: &str| all.iter().find(|s| s["id"] == id).cloned().unwrap_or(Value::Null);
        let state = |id: &str| find(id).get("state").cloned();
        assert_eq!(state(OLD), Some(json!("idle")));
        assert_eq!(find(OLD)["calls"], 0);
        assert_eq!(state(LATE), Some(json!("idle")), "last seen 31 minutes ago");
        assert_eq!(state(FRESH), Some(json!("active")), "last seen 29 minutes ago");
        assert_eq!(state(S1), Some(json!("active")), "a pending call 100 s after t0 is recent");
        assert_eq!(state(S2), Some(json!("active")));
        assert_eq!(find(S2)["calls"], 2);
        let recent = fx.json(&argv![cmd::SESSIONS, "--since", "1h"]);
        let recent = arr(&recent);
        assert!(!recent.iter().any(|s| s["id"] == OLD));
        let s2 = recent.iter().find(|s| s["id"] == S2).expect("S2");
        assert_eq!(s2["calls"], 1, "the 2-day-old Read is excluded");
        assert_eq!(s2["reads"], 1);
        // A day later, everyone is idle.
        let later_now = (fx.now + DAY).to_string();
        let later = sb.mascc_with(&argv![cmd::SESSIONS, "--json"], &sb.main, None, &[(env::NOW, &later_now)]);
        let later: Value = serde_json::from_str(&later.stdout).expect("JSON");
        let mut states: Vec<Value> = Vec::new();
        for s in arr(&later) {
            if !states.contains(&s["state"]) {
                states.push(s["state"].clone());
            }
        }
        assert_eq!(states, vec![json!("idle")]);
    });
}

// TS: 'status: a workspace\'s last activity'
#[test]
fn old_times_status_a_workspaces_last_activity() {
    old_times(|fx| {
        let sb = &fx.sb;
        let s = fx.json(cmd::STATUS);
        let wt = |root: PathBuf| arr(&s["workspaces"]).iter().find(|w| w["root"] == root.s()).expect("a workspace")["last_activity"].clone();
        assert_eq!(wt(sb.wt("a")), json!(fx.t0 + 100_000));
        assert_eq!(wt(sb.wt("b")), json!(fx.t0 + 40_000));
    });
}

// ---------------------------------------------------------------- debug capture

// TS: 'capture on/off sets the store flag; status shows it; bad arguments exit 1'
#[test]
fn debug_capture_on_off_sets_the_store_flag() {
    let sb = Sandbox::new();
    let flag = || sb.sql("SELECT value FROM meta WHERE key = 'raw_capture'", &[]).first().and_then(|r| r["value"].as_str().map(str::to_string));
    assert!(rx(r"raw capture on").is_match(&sb.mascc(&argv![cmd::CAPTURE, "on"], &sb.main).stdout));
    assert_eq!(flag().as_deref(), Some("1"));
    assert_eq!(sb.json(cmd::STATUS, &sb.main)["raw_capture"]["meta"], true);
    assert!(rx(r"raw capture off").is_match(&sb.mascc(&argv![cmd::CAPTURE, "off"], &sb.main).stdout));
    assert_eq!(flag(), None);
    assert_eq!(sb.json(cmd::STATUS, &sb.main)["raw_capture"]["meta"], false);
    assert_eq!(sb.mascc(cmd::CAPTURE, &sb.main).code, 1);
    assert_eq!(sb.mascc(&argv![cmd::CAPTURE, "sideways"], &sb.main).code, 1);
}

// TS: 'show and shapes over the payloads captured from hook events'
#[test]
fn debug_capture_show_and_shapes_over_captured_payloads() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("x.py", "a\n"), ("y.py", "b\n")]));
    assert_eq!(sb.mascc(&argv![cmd::CAPTURE, "on"], &sb.main).code, 0);
    let wt_a = sb.wt("a");
    let alice = Session::new(&sb, S1, &wt_a);
    let bob = Session::new(&sb, S2, sb.wt("b"));
    let edit_with = |rel: &str, to: &str, response: Value| {
        let file = wt_a.join(rel);
        let old = fs::read_to_string(&file).unwrap().trim_end().to_string();
        alice.call("Edit", json!({"file_path": file.s(), "old_string": old, "new_string": to}), || {
            fs::write(&file, format!("{to}\n")).unwrap();
            let mut r = Map::new();
            r.insert("filePath".into(), json!(file.s()));
            if let Value::Object(o) = &response {
                r.extend(o.clone());
            }
            Value::Object(r)
        })
    };
    let e1 = edit_with("x.py", "A", json!({"structuredPatch": [{"oldStart": 1, "lines": ["-a", "+A"]}], "userModified": false}));
    let e2 = edit_with("y.py", "B", json!({"structuredPatch": [], "userModified": null, "odd key": 1}));
    let b1 = bob.call("Bash", json!({"command": "true", "description": "nothing"}), || json!({"stdout": "ok", "interrupted": false}));
    let log = sb.json(&["log"], &sb.main);
    let call_id: HashMap<String, Value> = arr(&log).iter().map(|c| (c["tool_use_id"].as_str().unwrap().to_string(), c["id"].clone())).collect();

    let shapes = sb.json(&argv![cmd::CAPTURE, "shapes"], &sb.main);
    let shapes = arr(&shapes);
    let edit_post = shapes.iter().find(|s| s["tool_name"] == "Edit" && s["event"] == "PostToolUse").expect("Edit PostToolUse");
    assert_eq!(edit_post["payloads"], 2);
    let paths: BTreeMap<String, Value> = arr(&edit_post["paths"]).iter().map(|p| (p["path"].as_str().unwrap().to_string(), p["types"].clone())).collect();
    let p = |k: &str| paths.get(k).cloned().unwrap_or(Value::Null);
    assert_eq!(p("tool_response"), json!({"object": 2}));
    assert_eq!(p("tool_response.filePath"), json!({"string": 2}));
    assert_eq!(p("tool_response.structuredPatch"), json!({"array": 2}));
    assert_eq!(p("tool_response.structuredPatch[]"), json!({"object": 1}));
    assert_eq!(p("tool_response.structuredPatch[].lines[]"), json!({"string": 1}));
    assert_eq!(p("tool_response.userModified"), json!({"boolean": 1, "null": 1}));
    assert_eq!(p("tool_response[\"odd key\"]"), json!({"number": 1}));
    let edit_pre = shapes.iter().find(|s| s["tool_name"] == "Edit" && s["event"] == "PreToolUse").expect("Edit PreToolUse");
    assert_eq!(edit_pre["missing"], 2, "a PreToolUse payload has no tool_response");
    assert_eq!(edit_pre["paths"], json!([]));
    let pre = sb.json(&argv![cmd::CAPTURE, "shapes", "--field", "tool_input", "--event", "PreToolUse", "--tool", "Edit"], &sb.main);
    let pre = arr(&pre);
    assert_eq!(pre.len(), 1);
    assert_eq!(
        arr(&pre[0]["paths"]).iter().map(|p| p["path"].clone()).collect::<Vec<_>>(),
        vec![json!("tool_input"), json!("tool_input.file_path"), json!("tool_input.new_string"), json!("tool_input.old_string")]
    );

    let text = sb.mascc(&argv![cmd::CAPTURE, "shapes", "--tool", "Edit"], &sb.main);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(rx(r"Edit PostToolUse \(2 payloads\)").is_match(&text.stdout), "{}", text.stdout);
    assert!(rx(r"tool_response\.userModified\s+boolean 1, null 1").is_match(&text.stdout), "{}", text.stdout);
    assert!(!rx(r"Bash").is_match(&text.stdout), "{}", text.stdout);

    let shown = sb.json(&argv![cmd::CAPTURE, "show", "--limit", "2"], &sb.main);
    let shown = arr(&shown);
    assert_eq!(
        shown.iter().map(|r| json!([r["call_id"], r["event"]])).collect::<Vec<_>>(),
        vec![json!([call_id[&b1], "PreToolUse"]), json!([call_id[&b1], "PostToolUse"])]
    );
    assert_eq!(shown[1]["payload"]["tool_response"], json!({"stdout": "ok", "interrupted": false}));
    let ids = |v: Value| arr(&v).iter().map(|r| r["call_id"].clone()).collect::<Vec<_>>();
    assert_eq!(ids(sb.json(&argv![cmd::CAPTURE, "show", "--tool", "Bash", "--event", "PostToolUse"], &sb.main)), vec![call_id[&b1].clone()]);
    assert_eq!(
        ids(sb.json(&argv![cmd::CAPTURE, "show", "--session", "aaaa", "--event", "PostToolUse"], &sb.main)),
        vec![call_id[&e1].clone(), call_id[&e2].clone()]
    );
    let t = sb.mascc(&argv![cmd::CAPTURE, "show", "--tool", "Bash", "--event", "PostToolUse"], &sb.main);
    let re = format!(
        r#"#\d+ \S+ \S+ PostToolUse Bash bbbbbbbb call {}\n\{{\n[\s\S]* {{2}}"tool_response": \{{\n {{4}}"stdout": "ok""#,
        call_id[&b1]
    );
    assert!(rx(&re).is_match(&t.stdout), "{}", t.stdout);
}

// ---------------------------------------------------------------- log --follow

// TS: 'streams calls as they complete, holds back a pending one, and stops on SIGINT'
#[test]
fn log_follow_streams_calls_holds_back_a_pending_one_and_stops_on_sigint() {
    let sb = Sandbox::with(RepoOptions::new().workspaces(&["a"]));
    let alice = Session::new(&sb, S1, sb.wt("a"));
    let bob = Session::new(&sb, S2, sb.wt("a"));
    alice.read("README.md");
    let (program, pre) = sb.bin.split_first().expect("a mascc command");
    let mut child = Command::new(program)
        .args(pre)
        .args(["log", "--follow", "--json"])
        .current_dir(&sb.main)
        .env_clear()
        .envs(sb.process_env(&[]))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mascc log --follow");
    let out: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let mut stdout = child.stdout.take().expect("stdout");
    let sink = Arc::clone(&out);
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let text = || String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
    // Complete lines only (a line still being written is not output yet).
    let lines = || -> Vec<Value> {
        let t = text();
        let done = &t[..t.rfind('\n').map_or(0, |i| i + 1)];
        done.split('\n').filter(|l| !l.is_empty()).map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}"))).collect()
    };
    let wait_for = |pred: &dyn Fn() -> bool| {
        let until = Instant::now() + Duration::from_millis(15_000);
        while !pred() {
            assert!(Instant::now() <= until, "timed out; output so far:\n{}", text());
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let body = catch_unwind(AssertUnwindSafe(|| {
        wait_for(&|| lines().len() == 1);
        assert_eq!(lines()[0]["tool_name"], "Read");
        // A pending call is held back until it completes.
        let id = format!("toolu_follow_{}", std::process::id());
        let base = json!({"tool_name": "Bash", "tool_input": {"command": "make", "description": "build"}, "tool_use_id": id});
        bob.event("PreToolUse", base.clone());
        bob.edit("README.md", "# demo", "# demo!");
        wait_for(&|| lines().len() == 2);
        assert_eq!(lines()[1]["tool_name"], "Edit");
        let mut post = base;
        post["tool_response"] = json!({"stdout": "", "stderr": "", "interrupted": false});
        post["duration_ms"] = json!(40);
        bob.event("PostToolUse", post);
        wait_for(&|| lines().len() == 3);
        let l = lines();
        assert_eq!(json!([l[2]["tool_name"], l[2]["status"]]), json!(["Bash", "ok"]));
    }));
    let _ = Command::new("kill").args(["-INT", &child.id().to_string()]).status();
    let status = child.wait().expect("wait");
    let _ = reader.join();
    if let Err(e) = body {
        resume_unwind(e);
    }
    assert_eq!(status.code(), Some(0), "{status:?}");
}

// ---------------------------------------------------------------- commands when mascc is not enabled

fn repos_entries(sb: &Sandbox) -> Vec<String> {
    let repos = sb.mascc_home.join("repos");
    if !repos.exists() {
        return Vec::new();
    }
    fs::read_dir(repos).expect("read_dir").flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()
}

// TS: 'query commands exit 1 with a hint; status still reports'
#[test]
fn not_enabled_query_commands_exit_1_with_a_hint_status_still_reports() {
    let sb = Sandbox::with(RepoOptions::new().no_setup().workspaces(&["x"]));
    for args in [argv!["log"], argv![cmd::SESSIONS], argv![cmd::CONTENTION], argv![cmd::CAPTURE, "show"], argv![cmd::CAPTURE, "on"]] {
        let r = sb.mascc(&args, &sb.main);
        assert_eq!(r.code, 1, "{}", args.join(" "));
        assert!(rx(r"not enabled").is_match(&r.stderr), "{}", r.stderr);
    }
    let st = sb.mascc(cmd::STATUS, &sb.main).stdout;
    assert!(rx(r"not enabled for this repository: run `mascc setup`").is_match(&st), "{st}");
    let s = sb.mascc(&argv![cmd::STATUS, "--verbose"], &sb.main);
    assert_eq!(s.code, 0, "{}", s.stderr);
    assert!(rx(r"enabled\s+no — not enabled").is_match(&s.stdout), "{}", s.stdout);
    assert!(rx(r"wt-x\s+x").is_match(&s.stdout), "{}", s.stdout);
    let j = sb.json(cmd::STATUS, sb.wt("x"));
    assert_eq!(j["enabled"], false);
    assert_eq!(field(&j, "db"), Value::Null);
    assert_eq!(repos_entries(&sb), Vec::<String>::new(), "no state directory was made");
}

// TS: 'the commands with a yes/no answer exit 2 (land, prepare, abort, check); daemon exits 1'
#[test]
fn not_enabled_yes_no_commands_exit_2_daemon_exits_1() {
    let sb = Sandbox::with(RepoOptions::new().no_setup().workspaces(&["x"]));
    for args in [cmd::LAND, cmd::DONE, cmd::DROP, cmd::CHECK] {
        let r = sb.mascc(args, sb.wt("x"));
        assert_eq!(r.code, 2, "{}", args.join(" "));
        assert!(rx(r"not enabled").is_match(&r.stderr), "{}", args.join(" "));
    }
    let d = sb.mascc(&argv![cmd::DAEMON, "--txn", "1"], sb.wt("x"));
    assert_eq!(d.code, 1);
    assert!(rx(r"not enabled").is_match(&d.stderr), "{}", d.stderr);
    assert_eq!(repos_entries(&sb), Vec::<String>::new(), "no state directory was made");
}

/// A temporary directory outside any repository, removed when dropped.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// TS: 'outside a git repository: status and log exit 1'
#[test]
fn outside_a_git_repository_status_and_log_exit_1() {
    let sb = Sandbox::with(RepoOptions::new().no_setup());
    let dir = TempDir(std::env::temp_dir().join(format!("mascc-nogit-{}-{}", std::process::id(), now_ms())));
    fs::create_dir_all(&dir.0).expect("mkdir");
    assert_eq!(sb.mascc(cmd::STATUS, &dir.0).code, 1);
    assert_eq!(sb.mascc(&["log"], &dir.0).code, 1);
}
