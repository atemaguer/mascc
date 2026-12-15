//! Conformance: the harness-neutral hook input (spec/hooks.md §12, `mascc hook --agent generic`,
//! spec/schemas/hook-generic-input.json and hook-generic-answer.json). A host that normalises its harnesses' events
//! sends one small JSON object per event; mascc records it as the equivalent Claude Code event and answers with the
//! warnings as data, the agent's text and, for `pre`, a decision. The same sequence sent as Claude Code payloads and
//! as generic events records the same calls and accesses and delivers the same warnings.

use std::fs;
use std::path::PathBuf;

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::*;
use serde_json::{json, Map, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n"),
    ("src/util.py", "def helper():\n    return 1\n"),
    ("README.md", "# demo\n"),
];

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b"]))
}

/// A host's agent: sends generic events (`mascc hook --agent generic`) for one session in one workspace.
struct Generic<'a> {
    sb: &'a Sandbox,
    session: String,
    cwd: PathBuf,
    env: Vec<(String, String)>,
    seq: std::cell::Cell<u32>,
}

impl<'a> Generic<'a> {
    fn new(sb: &'a Sandbox, session: &str, cwd: PathBuf) -> Self {
        Generic { sb, session: session.into(), cwd, env: vec![], seq: Default::default() }
    }

    fn env(mut self, k: &str, v: &str) -> Self {
        self.env.push((k.into(), v.into()));
        self
    }

    /// One event as given (the hook's process: code, stdout, stderr).
    fn raw(&self, text: &str) -> process::Run {
        let mut env: Vec<(&str, &str)> = vec![(env::HOOK_MARKER, "1")];
        env.extend(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        self.sb.mascc_with(&["hook", "--agent", "generic"], &self.cwd, Some(text), &env)
    }

    /// One event with this session and cwd: its answer, which must be the documented object.
    fn send(&self, mut ev: Map<String, Value>) -> Value {
        ev.insert("session".into(), json!(self.session));
        ev.insert("cwd".into(), json!(self.cwd.s()));
        let r = self.raw(&Value::Object(ev.clone()).to_string());
        assert_eq!((r.code, r.stderr.as_str()), (0, ""), "{ev:?}");
        let a: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}", r.stdout));
        assert!(a["warnings"].is_array() && a["context"].is_string(), "{a}");
        assert_eq!(a.get("decision").is_some(), ev["event"] == "pre", "{a}");
        a
    }

    fn event(&self, name: &str, extra: Value) -> Value {
        let mut ev = extra.as_object().cloned().unwrap_or_default();
        ev.insert("event".into(), json!(name));
        self.send(ev)
    }

    /// A tool call: pre, then `run` (what the tool does: more fields of the post), then post. Its call id and answers.
    fn call(&self, fields: Value, run: impl FnOnce() -> Value) -> (String, Value, Value) {
        self.seq.set(self.seq.get() + 1);
        let id = format!("{}-call-{}", self.session, self.seq.get());
        let mut ev = fields.as_object().cloned().unwrap();
        ev.insert("event".into(), json!("pre"));
        ev.insert("call".into(), json!(id));
        let pre = self.send(ev.clone());
        if let Value::Object(more) = run() {
            ev.extend(more);
        }
        ev.insert("event".into(), json!("post"));
        let post = self.send(ev);
        (id, pre, post)
    }
}

/// What a sandbox's store recorded, in order, without ids, times or paths of the sandbox: each call (session, tool,
/// status) and each access (session, mode, path, lines), and each warning queued (for whom, kind, path, message).
fn recorded(sb: &Sandbox) -> Value {
    let calls = sb.sql("SELECT session_id, tool_name, status FROM call ORDER BY id", &[]);
    let accesses = sb.sql(
        "SELECT c.session_id, c.tool_name, a.mode, r.kind, r.path, r.predicate, a.line_start, a.line_end, a.old_start, a.old_end, a.version_before, a.version_after
         FROM access a JOIN call c ON c.id = a.call_id LEFT JOIN resource r ON r.id = a.resource_id ORDER BY a.id",
        &[],
    );
    let notes = sb.sql("SELECT recipient_session, kind, severity, path, message, delivered_at IS NOT NULL AS delivered FROM notification ORDER BY id", &[]);
    let base = sb.base.s().to_string();
    let text = json!({"calls": calls, "accesses": accesses, "warnings": notes}).to_string();
    serde_json::from_str(&text.replace(&base, "<base>")).unwrap()
}

fn warnings_of(answers: &[&Value]) -> Vec<Value> {
    answers.iter().flat_map(|a| a["warnings"].as_array().cloned().unwrap_or_default()).collect()
}

/// The warnings of a Claude Code answer under MASCC_ANSWER=full.
fn cc_warnings(r: &HookResult) -> Vec<Value> {
    serde_json::from_str::<Value>(&r.stdout).ok().and_then(|a| a["mascc"]["warnings"].as_array().cloned()).unwrap_or_default()
}

fn joined(contexts: &[&str]) -> String {
    contexts.iter().filter(|c| !c.is_empty()).copied().collect::<Vec<_>>().join("\n\n")
}

/// One host's view of a run: the text and warnings each step delivered to each agent.
#[derive(Default, Debug, PartialEq)]
struct Seen {
    steps: Vec<(String, String, Vec<Value>)>,
}

impl Seen {
    fn add(&mut self, step: &str, context: String, warnings: Vec<Value>) {
        self.steps.push((step.into(), context, warnings));
    }
}

#[test]
fn a_generic_sequence_records_and_warns_as_the_same_claude_code_sequence() {
    let id_env = |who: &str| vec![(env::AGENT.to_string(), who.to_string()), (env::TASK.to_string(), format!("t-{who}"))];

    // As Claude Code sends it.
    let cc_sb = sandbox();
    let cc = |who: &str, wt: &str| {
        let mut a = ClaudeAgent::new(&cc_sb, who, cc_sb.wt(wt)).env("MASCC_ANSWER", "full");
        a.env.extend(id_env(who));
        a
    };
    let (alice, bob) = (cc("alice", "a"), cc("bob", "b"));
    let mut cc_seen = Seen::default();
    let step = |seen: &mut Seen, name: &str, c: &CallResult| {
        let mut w = cc_warnings(&c.pre);
        w.extend(c.post.as_ref().map(cc_warnings).unwrap_or_default());
        seen.add(name, joined(&[&c.pre.context, c.post.as_ref().map_or("", |p| p.context.as_str())]), w);
    };
    alice.start();
    bob.start();
    // alice reads lines 1-2 of app.py; bob reads all of it and README.
    let app_a = cc_sb.wt("a").join("src/app.py");
    let c = alice.call("Read", json!({"file_path": app_a.s(), "offset": 1, "limit": 2}), || {
        json!({"type": "text", "file": {"filePath": app_a.s(), "content": "def foo(a):\n    return a * 2\n", "numLines": 2, "startLine": 1, "totalLines": 6}})
    });
    step(&mut cc_seen, "alice read app.py 1-2", &c);
    let c = bob.read("src/app.py");
    step(&mut cc_seen, "bob read app.py", &c);
    let c = bob.read("README.md");
    step(&mut cc_seen, "bob read README", &c);
    // bob writes app.py (line 2).
    let app_b = cc_sb.wt("b").join("src/app.py");
    let new_app = FILES[0].1.replace("a * 2", "a * 3");
    let c = bob.call("Write", json!({"file_path": app_b.s(), "content": new_app}), || {
        fs::write(&app_b, &new_app).unwrap();
        json!({"type": "update", "filePath": app_b.s(), "content": new_app, "structuredPatch": []})
    });
    step(&mut cc_seen, "bob write app.py", &c);
    // alice: a shell read, a search, and a shell write of README.
    let c = alice.call("Bash", json!({"command": "sed -n 5,6p src/app.py"}), || json!({"stdout": "def bar():\n", "stderr": "", "interrupted": false}));
    step(&mut cc_seen, "alice exec sed", &c);
    let found = vec![cc_sb.wt("a").join("src/app.py").s().to_string()];
    let c = alice.call("Grep", json!({"pattern": "foo", "output_mode": "files_with_matches"}), || {
        json!({"mode": "files_with_matches", "filenames": found, "numFiles": 1})
    });
    step(&mut cc_seen, "alice search foo", &c);
    let readme_a = cc_sb.wt("a").join("README.md");
    let c = alice.call("Bash", json!({"command": "echo more >> README.md"}), || {
        fs::write(&readme_a, "# demo\nmore\n").unwrap();
        json!({"stdout": "", "stderr": "", "interrupted": false})
    });
    step(&mut cc_seen, "alice exec append", &c);
    // A batch that lists a call with no Post (abandoned).
    let (_, open) = alice.pre("Read", json!({"file_path": cc_sb.wt("a").join("src/util.py").s(), "limit": 1_000_000_000}));
    let b = alice.batch(&[&open]);
    cc_seen.add("alice batch", b.context.clone(), cc_warnings(&b));
    // Both are told at their next call.
    let c = alice.read("src/util.py");
    step(&mut cc_seen, "alice read util", &c);
    let c = bob.read("src/util.py");
    step(&mut cc_seen, "bob read util", &c);
    alice.stop();
    bob.stop();
    let cc_rec = recorded(&cc_sb);

    // As generic events.
    let g_sb = sandbox();
    let gen = |who: &str, wt: &str| {
        let mut g = Generic::new(&g_sb, who, g_sb.wt(wt));
        for (k, v) in id_env(who) {
            g = g.env(&k, &v);
        }
        g
    };
    let (alice, bob) = (gen("alice", "a"), gen("bob", "b"));
    let mut g_seen = Seen::default();
    let gstep = |seen: &mut Seen, name: &str, pre: &Value, post: &Value| {
        seen.add(name, joined(&[pre["context"].as_str().unwrap(), post["context"].as_str().unwrap()]), warnings_of(&[pre, post]));
    };
    alice.event("start", json!({}));
    bob.event("start", json!({}));
    let (_, pre, post) = alice.call(json!({"tool": "read", "name": "view", "paths": ["src/app.py"], "lines": [[1, 2]]}), || json!({}));
    gstep(&mut g_seen, "alice read app.py 1-2", &pre, &post);
    let (_, pre, post) = bob.call(json!({"tool": "read", "paths": [g_sb.wt("b").join("src/app.py").s()]}), || json!({}));
    gstep(&mut g_seen, "bob read app.py", &pre, &post);
    let (_, pre, post) = bob.call(json!({"tool": "read", "paths": ["README.md"]}), || json!({}));
    gstep(&mut g_seen, "bob read README", &pre, &post);
    let app_b = g_sb.wt("b").join("src/app.py");
    let (_, pre, post) = bob.call(json!({"tool": "write", "name": "edit_file", "paths": ["src/app.py"]}), || {
        fs::write(&app_b, &new_app).unwrap();
        json!({"ok": true})
    });
    gstep(&mut g_seen, "bob write app.py", &pre, &post);
    let (_, pre, post) = alice.call(json!({"tool": "exec", "command": "sed -n 5,6p src/app.py"}), || json!({"output": "def bar():\n"}));
    gstep(&mut g_seen, "alice exec sed", &pre, &post);
    let found = g_sb.wt("a").join("src/app.py").s().to_string();
    let (_, pre, post) = alice.call(json!({"tool": "search", "pattern": "foo"}), || json!({"found": [found]}));
    gstep(&mut g_seen, "alice search foo", &pre, &post);
    let readme_a = g_sb.wt("a").join("README.md");
    let (_, pre, post) = alice.call(json!({"tool": "exec", "command": "echo more >> README.md"}), || {
        fs::write(&readme_a, "# demo\nmore\n").unwrap();
        json!({})
    });
    gstep(&mut g_seen, "alice exec append", &pre, &post);
    let mut ev = Map::new();
    ev.insert("event".into(), json!("pre"));
    ev.insert("call".into(), json!("alice-open"));
    ev.insert("tool".into(), json!("read"));
    ev.insert("paths".into(), json!(["src/util.py"]));
    alice.send(ev);
    let b = alice.event("batch", json!({"calls": ["alice-open"]}));
    g_seen.add("alice batch", b["context"].as_str().unwrap().into(), warnings_of(&[&b]));
    let (_, pre, post) = alice.call(json!({"tool": "read", "paths": ["src/util.py"]}), || json!({}));
    gstep(&mut g_seen, "alice read util", &pre, &post);
    let (_, pre, post) = bob.call(json!({"tool": "read", "paths": ["src/util.py"]}), || json!({}));
    gstep(&mut g_seen, "bob read util", &pre, &post);
    alice.event("stop", json!({}));
    bob.event("stop", json!({}));
    let g_rec = recorded(&g_sb);

    // The same calls, accesses and warnings recorded; the same text and warnings delivered at each step.
    assert_eq!(g_rec["calls"], cc_rec["calls"]);
    assert_eq!(g_rec["accesses"], cc_rec["accesses"]);
    assert_eq!(g_rec["warnings"], cc_rec["warnings"]);
    let base = |s: &Sandbox, v: String| v.replace(s.base.s(), "<base>");
    let norm = |s: &Sandbox, seen: Seen| -> Vec<(String, String, String)> {
        seen.steps.into_iter().map(|(n, c, w)| (n, base(s, c), base(s, Value::Array(w).to_string()))).collect()
    };
    let (cc_steps, g_steps) = (norm(&cc_sb, cc_seen), norm(&g_sb, g_seen));
    assert_eq!(g_steps, cc_steps);
    // The sequence did make warnings (the parity is not of two empty runs): alice read lines bob changed.
    let delivered: Vec<&(String, String, String)> = g_steps.iter().filter(|s| s.2 != "[]").collect();
    assert!(!delivered.is_empty(), "no warning delivered: {g_steps:#?}");
    assert!(g_rec["accesses"].as_array().unwrap().iter().any(|a| a["mode"] == "write" && a["path"] == "README.md"), "the shell write is recorded");
    // The session is the generic harness's; the host's own tool names are kept in the call's input.
    let kinds = g_sb.sql("SELECT DISTINCT agent_kind FROM session", &[]);
    assert_eq!(kinds, vec![json!({"agent_kind": "generic"})]);
    let input = &g_sb.sql("SELECT input_json FROM call WHERE tool_name = 'Write'", &[])[0]["input_json"];
    assert!(input.as_str().unwrap().contains("\"name\":\"edit_file\""), "{input}");
    let abandoned = g_sb.sql("SELECT status FROM call WHERE call_key = 'alice-open'", &[]);
    assert_eq!(abandoned, vec![json!({"status": "abandoned"})]);
}

#[test]
fn several_paths_are_one_call_each_and_a_batch_closes_them_all() {
    let sb = sandbox();
    let alice = Generic::new(&sb, "alice", sb.wt("a"));
    alice.event("start", json!({}));
    let mut ev = Map::new();
    for (k, v) in [("event", json!("pre")), ("call", json!("c1")), ("tool", json!("read")), ("paths", json!(["src/app.py", "src/util.py"])), ("lines", json!([[1, 2], null]))] {
        ev.insert(k.into(), v);
    }
    alice.send(ev);
    let calls = sb.sql("SELECT call_key, tool_name, status FROM call ORDER BY id", &[]);
    assert_eq!(calls, vec![json!({"call_key": "c1#1", "tool_name": "Read", "status": "pending"}), json!({"call_key": "c1#2", "tool_name": "Read", "status": "pending"})]);
    alice.event("batch", json!({"calls": ["c1"]}));
    let st = sb.sql("SELECT status FROM call ORDER BY id", &[]);
    assert_eq!(st, vec![json!({"status": "abandoned"}), json!({"status": "abandoned"})]);
    // A post with both paths records a read of each, with its lines.
    let (_, _, _) = alice.call(json!({"tool": "read", "paths": ["src/app.py", "src/util.py"], "lines": [[1, 2], null]}), || json!({}));
    let reads = sb.sql(
        "SELECT r.path, a.line_start, a.line_end FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id WHERE c.status = 'ok' ORDER BY a.id",
        &[],
    );
    assert_eq!(reads, vec![json!({"path": "src/app.py", "line_start": 1, "line_end": 2}), json!({"path": "src/util.py", "line_start": 1, "line_end": 2})]);
}

/// spec/hooks.md §2 "A call's id": a call id names one open call of its session. Two sessions that number their calls
/// the same way (`c-1`, `c-2`, …), one of them starting its count again (a resumed session), make one call per pre: a
/// post ends its own session's open call of that id, never another session's nor an ended one, and a batch closes its
/// own session's calls only.
#[test]
fn a_call_id_names_one_open_call_of_its_session() {
    let sb = sandbox();
    let alice = Generic::new(&sb, "alice", sb.wt("a"));
    let bob = Generic::new(&sb, "bob", sb.wt("b"));
    alice.event("start", json!({}));
    bob.event("start", json!({}));
    let ev = |g: &Generic, e: &str, call: &str, path: &str| {
        g.event(e, json!({"call": call, "tool": "read", "paths": [path], "lines": [[1, 1]]}));
    };
    ev(&alice, "pre", "c-1", "src/app.py");
    ev(&alice, "post", "c-1", "src/app.py");
    // Bob's c-1 and c-2, Alice's c-2 open at the same time as Bob's.
    ev(&bob, "pre", "c-1", "src/util.py");
    ev(&bob, "post", "c-1", "src/util.py");
    ev(&alice, "pre", "c-2", "README.md");
    ev(&bob, "pre", "c-2", "src/app.py");
    ev(&bob, "post", "c-2", "src/app.py");
    ev(&alice, "post", "c-2", "README.md");
    // Alice's session starts its count again.
    alice.event("start", json!({}));
    ev(&alice, "pre", "c-1", "src/util.py");
    ev(&alice, "post", "c-1", "src/util.py");
    // Alice's c-3 is open; Bob's batch of his c-3 is not hers.
    ev(&alice, "pre", "c-3", "src/app.py");
    bob.event("batch", json!({"calls": ["c-3"]}));
    let calls = sb.sql(
        "SELECT c.session_id, c.tool_use_id, c.status, r.path FROM call c LEFT JOIN access a ON a.call_id = c.id LEFT JOIN resource r ON r.id = a.resource_id ORDER BY c.id",
        &[],
    );
    let row = |s: &str, id: &str, status: &str, path: Option<&str>| json!({"session_id": s, "tool_use_id": id, "status": status, "path": path});
    assert_eq!(
        calls,
        vec![
            row("alice", "c-1", "ok", Some("src/app.py")),
            row("bob", "c-1", "ok", Some("src/util.py")),
            row("alice", "c-2", "ok", Some("README.md")),
            row("bob", "c-2", "ok", Some("src/app.py")),
            row("alice", "c-1", "ok", Some("src/util.py")),
            row("alice", "c-3", "pending", None),
        ],
        "one call per pre, each with its own read"
    );
    let keys: Vec<Value> = sb.sql("SELECT call_key FROM call ORDER BY id", &[]).into_iter().map(|r| r["call_key"].clone()).collect();
    assert_eq!(keys, vec![json!("c-1"), json!("bob::c-1"), json!("c-2"), json!("bob::c-2"), json!("alice::c-1"), json!("c-3")], "the store's keys");
}

#[test]
fn unknown_fields_are_ignored() {
    let sb = sandbox();
    let alice = Generic::new(&sb, "alice", sb.wt("a"));
    // Fields mascc does not know, also ones named like a Claude Code payload's, change nothing.
    let a = alice.event("pre", json!({"call": "c1", "tool": "read", "paths": ["README.md"], "hook_event_name": "Stop", "tool_name": "Edit", "future": {"x": [1]}}));
    assert_eq!(a, json!({"warnings": [], "context": "", "decision": "allow"}));
    let calls = sb.sql("SELECT call_key, tool_name, status FROM call", &[]);
    assert_eq!(calls, vec![json!({"call_key": "c1", "tool_name": "Read", "status": "pending"})]);
    let a = alice.event("post", json!({"call": "c1", "tool": "read", "paths": ["README.md"], "extra": true}));
    assert_eq!(a, json!({"warnings": [], "context": ""}));
    assert_eq!(sb.sql("SELECT status FROM call", &[]), vec![json!({"status": "ok"})]);
}

#[test]
fn bad_input_exits_2_with_one_line_and_records_nothing() {
    let sb = sandbox();
    let alice = Generic::new(&sb, "alice", sb.wt("a"));
    for (input, want) in [
        ("", "no event on stdin"),
        ("{", "not JSON"),
        ("[]", "not a JSON object"),
        (r#"{"session": "s"}"#, "`event` is missing"),
        (r#"{"event": "PreToolUse", "session": "s"}"#, "`event` is \"PreToolUse\""),
        (r#"{"event": "pre", "session": "s", "tool": "read"}"#, "a read needs `paths`"),
        (r#"{"event": "pre", "session": "s", "tool": "write", "paths": "a.py"}"#, "`paths` is not an array"),
        (r#"{"event": "post", "session": "s", "tool": "exec"}"#, "an exec needs `command`"),
        (r#"{"event": "pre", "session": "s", "tool": "read", "paths": ["a"], "lines": [[0, 3]]}"#, "1 <= start <= end"),
    ] {
        let r = alice.raw(input);
        assert_eq!(r.code, 2, "{input}: {r:?}");
        assert_eq!(r.stdout, "", "{input}");
        assert!(r.stderr.starts_with("mascc hook: bad generic event: ") && r.stderr.ends_with('\n') && r.stderr.lines().count() == 1, "{input}: {:?}", r.stderr);
        assert!(r.stderr.contains(want), "{input}: {:?}", r.stderr);
    }
    // MASCC_HARNESS names the harness as --agent does.
    let r = sb.mascc_with(&["hook"], sb.wt("a"), Some("{}"), &[(env::HOOK_MARKER, "1"), (env::HARNESS, "generic")]);
    assert_eq!(r.code, 2, "{r:?}");
    assert_eq!(sb.sql("SELECT count(*) AS n FROM call", &[]), vec![json!({"n": 0})]);
    assert_eq!(sb.sql("SELECT count(*) AS n FROM session", &[]), vec![json!({"n": 0})]);
}

#[test]
fn pre_answers_a_lease_decision_with_its_reason() {
    let sb = sandbox();
    local_policy(&sb, &json!({"path_rules": [{"paths": ["src/**"], "on_conflict": "deny"}]}));
    let bob = Generic::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    let alice = Generic::new(&sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let app_b = sb.wt("b").join("src/app.py");
    let (_, pre, _) = bob.call(json!({"tool": "write", "paths": ["src/app.py"]}), || {
        fs::write(&app_b, FILES[0].1.replace("a * 2", "a * 3")).unwrap();
        json!({})
    });
    assert_eq!(pre["decision"], "allow", "the first writer takes the lease");
    // A write of two paths, one leased: the call is denied, with the lease's reason.
    let mut ev = Map::new();
    for (k, v) in [("event", json!("pre")), ("call", json!("w1")), ("tool", json!("write")), ("paths", json!(["README.md", "src/app.py"]))] {
        ev.insert(k.into(), v);
    }
    let a = alice.send(ev);
    assert_eq!(a["decision"], "deny", "{a}");
    assert!(a["reason"].as_str().unwrap().contains("src/app.py is leased by bob"), "{a}");
    // A shell command that writes there is denied the same way.
    let mut ev = Map::new();
    for (k, v) in [("event", json!("pre")), ("call", json!("x1")), ("tool", json!("exec")), ("command", json!("echo hi > src/app.py"))] {
        ev.insert(k.into(), v);
    }
    assert_eq!(alice.send(ev)["decision"], "deny");
}
