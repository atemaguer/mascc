//! `mascc diff --uncommitted` and what it means for safety: a warning shows the peer's
//! new code; the command shows their unlanded version. Looking is not depending: a look with the command is a `peeked`
//! event only, with no dependency and no effect on landing order. Reading the peer's file (a Read inside its
//! workspace) is a dirty read: code that then uses the symbol depends on the peer's work, and that dependency is
//! enforced at landing (wait, then land; a cycle is rejected) and warned about (a second change, an abort). A warning
//! that shows the peer's code counts as a read too (an implicit peek). Everything through hooks, the binary and the
//! store read-only.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mascc_conformance::scenario::{check, commit_all, land, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const GEOMETRY: &str =
    "def area(width, height):\n    return width * height\n\n\ndef perimeter(width, height):\n    return 2 * (width + height)\n";
const AREA: &str = "def area(width, height):\n    return width * height";
fn v2() -> String {
    GEOMETRY.replace(AREA, "def area(width, height, unit):\n    return (width * height, unit)")
}
fn v3() -> String {
    GEOMETRY.replace(AREA, "def area(width, height, units):\n    return {\"value\": width * height, \"units\": units}")
}
const REPORT: &str = "from geometry import area\n\n\ndef summary():\n    return area(2, 3, \"m\")[0]\n";
const REPORT3: &str = "from geometry import area\n\n\ndef summary():\n    return area(2, 3, units=\"m\")[\"value\"]\n";
/// What `mascc abort` tells an agent whose code uses the aborted work's version (the SDK's abort says it otherwise).
const ABORTED: &str = r"txn #\d+, alice \(workspace wt-a, branch a\), was aborted: its unlanded work will never land\. You read its uncommitted changes: (?:area \(src/geometry\.py\)|src/geometry\.py)\. Your code uses its version of area: change it to work with the integration branch's version, or it can't land\.";
const UNITS: &str = "def unit():\n    return \"m\"\n";
const UNITS2: &str = "def unit(system):\n    return \"m\" if system == \"si\" else \"ft\"\n";

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap_or_else(|e| panic!("regex {s}: {e}"))
}

fn assert_match(text: &str, pattern: &str) {
    assert!(re(pattern).is_match(text), "/{pattern}/ in: {text}");
}

/// The git blob id of `text`: the version ids mascc records.
fn blob_oid(text: &str) -> String {
    let r = process::spawn(&argv!["git", "hash-object", "--stdin"], &checkout(), Some(text), None);
    assert_eq!(r.code, 0, "{}", r.stderr);
    r.stdout.trim().to_string()
}

/// alice works in wt-a, bob in wt-b (named by MASCC_AGENT).
fn scene(policy: Option<Value>, files: &[(&str, &str)]) -> Sandbox {
    let mut all: Vec<(&str, &str)> = vec![("src/geometry.py", GEOMETRY), ("README.md", "# demo\n")];
    all.extend_from_slice(files);
    let mut o = RepoOptions::new().files(&all);
    if let Some(p) = policy {
        o = o.policy(p);
    }
    Sandbox::with(o)
}

fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    (
        ClaudeAgent::new(sb, "sess-alice", sb.wt("a")).env(env::AGENT, "alice"),
        ClaudeAgent::new(sb, "sess-bob", sb.wt("b")).env(env::AGENT, "bob"),
    )
}

#[derive(Debug, Clone)]
struct Warning {
    severity: String,
    text: String,
}

/// The warnings in a hook's additionalContext: each `- [severity] text` item, with its indented continuation lines.
fn warnings(context: &str) -> Vec<Warning> {
    let item = re(r"^- \[(high|medium|low|info)\] (.*)$");
    let mut out: Vec<Warning> = Vec::new();
    for line in context.split('\n') {
        if let Some(m) = item.captures(line) {
            out.push(Warning { severity: m[1].to_string(), text: m[2].to_string() });
        } else if !out.is_empty() && line.starts_with("  ") {
            let last = out.last_mut().unwrap();
            last.text.push('\n');
            last.text.push_str(line);
        } else if !out.is_empty() && !line.trim().is_empty() {
            out.push(Warning { severity: String::new(), text: line.to_string() }); // ends the last item
        }
    }
    out.into_iter().filter(|w| !w.severity.is_empty()).collect()
}

/// The warnings delivered to an agent at its next tool call: a read of `rel` (default the README). A peer's second
/// change to a symbol the agent depends on is only looked for in a call that parses code (a read of a .py file), so the
/// tests that wait for "changed again" read one.
fn next_warnings_of(agent: &ClaudeAgent, rel: &str) -> Vec<Warning> {
    warnings(&agent.read(rel).context)
}

fn next_warnings(agent: &ClaudeAgent) -> Vec<Warning> {
    next_warnings_of(agent, "README.md")
}

/// The agent runs `mascc diff --uncommitted <target>` in its shell (a Bash call, the command between its hooks).
fn peek(agent: &ClaudeAgent, target: &str) -> String {
    let mut out = String::new();
    agent.bash(&format!("mascc diff --uncommitted {target}"), || {
        out = agent.sb.mascc(&argv![cmd::PEEK, target], &agent.cwd).stdout;
        out.clone()
    });
    out
}

/// The agent reads the peer's copy of `rel` inside the peer's workspace (a Read of a file in another worktree).
fn read_theirs(agent: &ClaudeAgent, peer_wt: &str, rel: &str) {
    agent.read(agent.sb.wt(peer_wt).join(rel).s());
}

fn txn_of(sb: &Sandbox, wt: &str) -> i64 {
    sb.sql("SELECT id FROM txn_workspace WHERE locator = ? ORDER BY id DESC", &[json!(wt)])[0]["id"].as_i64().unwrap()
}

fn lines_of(text: &str) -> Vec<&str> {
    text.split('\n').collect()
}

fn parse(v: &Value) -> Value {
    serde_json::from_str(v.as_str().expect("JSON text")).expect("JSON")
}

// ---------------------------------------------------------------- the warning shows the change

// TS: 'diff --uncommitted: the warning shows the change' › 'symbol relevance: the new signature, the new return statement, a short diff, and the sentence'
#[test]
fn warning_shows_the_change_symbol_relevance_the_new_signature_the_new_return_statement_a_short_diff_and_the_sentence() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &v2());
    let ctx = bob.read("README.md").context;
    let ws = warnings(&ctx);
    let w = ws.first().unwrap_or_else(|| panic!("a warning: {ctx}"));
    let lines = lines_of(&w.text);
    assert_match(lines[0], r"^src/geometry\.py: alice \(workspace wt-a, branch a\) changed the signature of area");
    assert_eq!(lines[1], "  Now: `def area(width, height, unit)`");
    assert_eq!(lines[2], "  Returns: `return (width * height, unit)`");
    assert_eq!(
        lines[3..8],
        ["  Diff:", "    -def area(width, height):", "    -    return width * height", "    +def area(width, height, unit):", "    +    return (width * height, unit)"]
    );
    assert_eq!(*lines.last().unwrap(), "  See their current code: `mascc diff --uncommitted src/geometry.py:area`");
    let from = ctx.find(WARNING_HEADER).unwrap();
    assert!(ctx[from..].encode_utf16().count() <= 1800, "within the delivery size limit");
}

// TS: 'diff --uncommitted: the warning shows the change' › 'a long change: no diff, but the signature and the sentence'
#[test]
fn warning_shows_the_change_a_long_change_no_diff_but_the_signature_and_the_sentence() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    let body: Vec<String> = (0..10).map(|i| format!("    x{i} = {i}")).collect();
    alice.write("src/geometry.py", &GEOMETRY.replace(AREA, &format!("def area(width, height, unit):\n{}\n    return width * height", body.join("\n"))));
    let ws = next_warnings(&bob);
    let w = ws.first().expect("a warning");
    assert_match(&w.text, r"\n {2}Now: `def area\(width, height, unit\)`\n");
    assert!(!re(r"Diff:|Returns:").is_match(&w.text), "{}", w.text);
    assert_match(&w.text, r"See their current code: `mascc diff --uncommitted src/geometry.py:area`$");
}

// TS: 'diff --uncommitted: the warning shows the change' › 'lines relevance: the sentence names the file'
#[test]
fn warning_shows_the_change_lines_relevance_the_sentence_names_the_file() {
    let sb = scene(Some(json!({"version": 1, "warn": {"relevance": "lines"}})), &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &v2());
    let ws = next_warnings(&bob);
    let w = ws.first().expect("a warning");
    assert_match(&w.text, r"\n {2}See their current code: `mascc diff --uncommitted src/geometry\.py`$");
}

// TS: 'diff --uncommitted: the warning shows the change' › 'warn.uncommitted false: the code lines stay, without the sentence'
#[test]
fn warning_shows_the_change_warn_uncommitted_false_the_code_lines_stay_without_the_sentence() {
    let sb = scene(Some(json!({"version": 1, "warn": {"uncommitted": false}})), &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &v2());
    let ws = next_warnings(&bob);
    let w = ws.first().expect("a warning");
    assert_match(&w.text, r"Now: `def area\(width, height, unit\)`"); // the code lines stay
    assert!(!w.text.contains("mascc diff"), "{}", w.text);
}

// ---------------------------------------------------------------- the command

// TS: 'diff --uncommitted: the command' › 'by symbol and by path, with and without other work'
#[test]
fn the_command_by_symbol_and_by_path_with_and_without_other_work() {
    let sb = scene(None, &[]);
    let (alice, _bob) = agents(&sb);
    let none = sb.mascc(&argv![cmd::PEEK, "area"], sb.wt("b"));
    assert_eq!(none.stdout, "No other work is changing area.\n");
    alice.write("src/geometry.py", &v2());
    let out = sb.mascc(&argv![cmd::PEEK, "area"], sb.wt("b"));
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_match(&out.stdout, r"^area: 1 other work changes it");
    assert_match(&out.stdout, r"\nwt-a \(alice, branch a\): uncommitted; changed ");
    assert_match(&out.stdout, r"(?m)^\+def area\(width, height, unit\):$");
    assert!(!out.stdout.contains("perimeter"), "only the symbol");
    let by_path = sb.mascc(&argv![cmd::PEEK, "geometry.py"], sb.wt("b").join("src"));
    assert_match(&by_path.stdout, r"^src/geometry\.py: 1 other work changes it"); // a path relative to the current directory
    assert_match(&by_path.stdout, r"(?m)^ def perimeter"); // the file, with context
}

// ---------------------------------------------------------------- what the agent builds on

#[test]
fn looking_is_not_depending_a_look_is_a_peeked_event_only_no_read_no_dependency() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    alice.write("src/geometry.py", &v2());
    peek(&bob, "area");
    let peeks = sb.sql("SELECT * FROM peek", &[]);
    assert_eq!(peeks.len(), 1, "the look is recorded (the peeked event)");
    assert_eq!(peeks[0]["source"], "command");
    assert_eq!(peeks[0]["access_id"], Value::Null, "no access: not a read of their version");
    assert_eq!(peeks[0]["peer_txn"], json!(txn_of(&sb, sb.wt("a").s())));
    assert!(sb.sql("SELECT * FROM access WHERE mode = 'peek'", &[]).is_empty());
    bob.write("src/report.py", REPORT);
    assert!(sb.sql("SELECT * FROM peek_dep", &[]).is_empty(), "code that uses what it looked at: no dependency");
}

#[test]
fn looking_is_not_depending_a_look_does_not_order_landings() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    alice.write("src/geometry.py", &v2());
    peek(&bob, "area");
    bob.write("src/report.py", REPORT);
    commit_all(sb.wt("b"), "report");
    let r = land(&sb, sb.wt("b"), NO_ARGS);
    assert_ne!(r.result, land::DEFERRED, "no wait for the work it looked at: {}", r.raw);
    assert!(!r.raw.to_string().contains("dirty read"), "{}", r.raw);
}

#[test]
fn builds_on_reading_the_peers_file_in_its_workspace_is_a_dirty_read_and_a_later_write_that_uses_the_symbol_is_a_dependency() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    alice.write("src/geometry.py", &v2());
    read_theirs(&bob, "a", "src/geometry.py");
    let ks = sb.sql("SELECT * FROM access WHERE mode = 'peek'", &[]);
    let k = ks.first().expect("an access for the read of their version");
    assert_eq!(k["version_before"], json!(blob_oid(&v2())), "the peer's version id");
    let a_txn = txn_of(&sb, sb.wt("a").s());
    assert_eq!(parse(&k["detail_json"])["peer_txn"], json!(a_txn), "linked to the peer's work");
    let peeks = sb.sql("SELECT * FROM peek", &[]);
    assert_eq!(peeks.len(), 1);
    assert_eq!(peeks[0]["source"], "read");
    assert_eq!(sb.sql("SELECT * FROM peek_dep", &[]).len(), 0, "no dependency before bob uses it");
    bob.write("src/report.py", REPORT);
    let deps = sb.sql("SELECT * FROM peek_dep", &[]);
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0]["symbol"], "area");
    assert_eq!(deps[0]["peer_txn"], json!(a_txn));
    assert_eq!(parse(&deps[0]["contract_json"])["sig"], "def area(width, height, unit)");
}

// TS: 'diff --uncommitted: what the agent builds on' › 'landing waits for the peer to land, then lands'
#[test]
fn builds_on_landing_waits_for_the_peer_to_land_then_lands() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    alice.write("src/geometry.py", &v2());
    read_theirs(&bob, "a", "src/geometry.py");
    bob.write("src/report.py", REPORT);
    commit_all(sb.wt("b"), "report");
    let waiting = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(waiting.result, land::DEFERRED, "{}", waiting.raw);
    assert_eq!(waiting.code, land::exit::DEFERRED);
    assert_eq!(
        waiting.reason.as_deref(),
        Some("waiting for alice (workspace wt-a, branch a) to land area: your code uses their version, which you read (dirty read)")
    );
    commit_all(sb.wt("a"), "area: units");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::LANDED);
    let landed = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(landed.result, land::LANDED, "{}", landed.raw);
}

// TS: 'diff --uncommitted: what the agent builds on' › 'automation.landing on-done: the background runner waits for the peer, and lands once the peer has'
#[test]
fn builds_on_automation_landing_on_done_the_background_runner_waits_for_the_peer_and_lands_once_the_peer_has() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    alice.write("src/geometry.py", &v2());
    read_theirs(&bob, "a", "src/geometry.py");
    bob.write("src/report.py", REPORT);
    commit_all(sb.wt("b"), "report");
    let b_txn = txn_of(&sb, sb.wt("b").s());
    // The runner the hook starts when bob's session ends (`daemon --txn <id> --done`), run here in the foreground.
    let full = argv![&sb.bin, cmd::DAEMON, "--txn", b_txn.to_string(), "--done", "--json"];
    let mut child = Command::new(&full[0])
        .args(&full[1..])
        .current_dir(sb.wt("b"))
        .env_clear()
        .envs(sb.process_env(&[]))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the runner");
    let mut pipe = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = pipe.read_to_string(&mut s);
        s
    });
    // While it waits (its first attempt is deferred: a row in commit_rec), alice finishes and lands.
    let deadline = Instant::now() + Duration::from_secs(60);
    let deferred = || !sb.sql("SELECT 1 FROM commit_rec WHERE txn_id = ? AND result = 'deferred'", &[json!(b_txn)]).is_empty();
    let mut exited = child.try_wait().unwrap();
    while !deferred() && exited.is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        exited = child.try_wait().unwrap();
    }
    if exited.is_none() {
        exited = child.try_wait().unwrap();
    }
    if exited.is_some() {
        let out = reader.join().unwrap();
        panic!("the runner waits: {out}");
    }
    assert_eq!(git(&sb.main, &["ls-tree", "main", "src/report.py"]), "", "bob has not landed yet");
    commit_all(sb.wt("a"), "area: units");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::LANDED);
    let status = child.wait().unwrap();
    let stdout = reader.join().unwrap();
    assert_eq!(status.code(), Some(0), "{stdout}");
    let outcomes: Value = serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("{stdout}"));
    assert_eq!(outcomes[0]["action"], "landed", "{stdout}");
    assert_eq!(outcomes[0]["result"]["result"], land::LANDED, "{stdout}");
    assert_ne!(git(&sb.main, &["ls-tree", "main", "src/report.py"]), "", "bob's work is on main");
}

// TS: 'diff --uncommitted: what the agent builds on' › 'a second change by the peer warns the dependent agent, at once'
#[test]
fn builds_on_a_second_change_by_the_peer_warns_the_dependent_agent_at_once() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    alice.write("src/geometry.py", &v2());
    read_theirs(&bob, "a", "src/geometry.py");
    bob.write("src/report.py", REPORT);
    next_warnings(&bob);
    alice.write("src/geometry.py", &v3());
    let again = |w: &Warning| w.text.contains("again since mascc showed it to you");
    let ws = next_warnings_of(&bob, "src/report.py");
    let w = ws.iter().find(|x| again(x)).expect("warned");
    assert_eq!(w.severity, "high");
    let lines = lines_of(&w.text);
    assert_eq!(
        lines[0],
        "src/geometry.py: alice (workspace wt-a, branch a) changed area again since mascc showed it to you: they changed it. \
         Your code uses the version mascc showed you (`def area(width, height, unit)`; `return (width * height, unit)`); update it. [dirty_read]"
    );
    // The new code, as a live warning shows it: the change since the version bob saw.
    assert_eq!(lines[1], "  Now: `def area(width, height, units)`");
    assert_eq!(lines[2], "  Returns: `return {\"value\": width * height, \"units\": units}`");
    assert_eq!(
        lines[3..8],
        [
            "  Diff:",
            "    -def area(width, height, unit):",
            "    -    return (width * height, unit)",
            "    +def area(width, height, units):",
            "    +    return {\"value\": width * height, \"units\": units}"
        ]
    );
    assert_eq!(*lines.last().unwrap(), "  See their current code: `mascc diff --uncommitted src/geometry.py:area`");
    assert!(!next_warnings_of(&bob, "src/report.py").iter().any(again), "once per version");
    // It lands only once its code matches what landed.
    commit_all(sb.wt("a"), "area v3");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::LANDED);
    commit_all(sb.wt("b"), "report");
    let r = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(r.result, land::REJECTED, "{}", r.raw);
}

// TS: 'diff --uncommitted: what the agent builds on' › 'an abort warns the dependent agent, and its landing is rejected'
#[test]
fn builds_on_an_abort_warns_the_dependent_agent_and_its_landing_is_rejected() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    alice.write("src/geometry.py", &v2());
    read_theirs(&bob, "a", "src/geometry.py");
    bob.write("src/report.py", REPORT);
    next_warnings(&bob);
    let r0 = sb.mascc(&argv![cmd::DROP, "--reason", "changed my mind"], sb.wt("a"));
    assert_eq!(r0.code, 0, "{}", r0.stderr);
    let ws = next_warnings(&bob);
    let w = ws.iter().find(|x| x.text.contains("was aborted")).expect("warned");
    assert_eq!(w.severity, "high");
    assert_match(&w.text, ABORTED);
    commit_all(sb.wt("b"), "report");
    let r = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(r.result, land::REJECTED, "{}", r.raw);
    assert!(
        r.blocking.iter().any(|f| f["message"].as_str().unwrap_or_default().contains("dropped its change to area")),
        "{:?}",
        r.blocking
    );
}

// TS: 'diff --uncommitted: what the agent builds on' › 'a dependency cycle is rejected, not deadlocked'
#[test]
fn builds_on_a_dependency_cycle_is_rejected_not_deadlocked() {
    let sb = scene(None, &[("src/units.py", UNITS)]);
    let (alice, bob) = agents(&sb);
    alice.write("src/geometry.py", &v2());
    bob.write("src/units.py", UNITS2);
    read_theirs(&alice, "b", "src/units.py");
    read_theirs(&bob, "a", "src/geometry.py");
    alice.write("src/use_units.py", "from units import unit\n\n\ndef label():\n    return unit(\"si\")\n");
    bob.write("src/report.py", REPORT);
    commit_all(sb.wt("a"), "a");
    commit_all(sb.wt("b"), "b");
    let first = land(&sb, sb.wt("a"), NO_ARGS);
    assert_eq!(first.result, land::DEFERRED, "{}", first.raw);
    assert_match(first.reason.as_deref().unwrap_or(""), r"waiting for bob .* to land unit");
    let second = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(second.result, land::REJECTED, "{}", second.raw);
    assert_match(
        second.reason.as_deref().unwrap_or(""),
        r"^a dependency cycle: your code uses alice \(workspace wt-a, branch a\) to land area .*already waiting for yours to land\. Change your code to work with main's area, then land again$",
    );
}

#[test]
fn through_the_hooks_a_look_in_a_shell_call_is_recorded_once_and_the_next_write_makes_no_dependency() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    alice.write("src/geometry.py", &v2());
    let out = peek(&bob, "area");
    assert_match(&out, r"def area\(width, height, unit\)");
    let peeks = sb.sql("SELECT * FROM peek", &[]);
    assert_eq!(peeks.len(), 1, "recorded once (by the command; the hook saw it)");
    assert_eq!(peeks[0]["session_id"], "sess-bob");
    // Without the command's record (a sandbox that can't write the store), the hook records it.
    bob.bash("mascc diff --uncommitted src/geometry.py", String::new);
    let peeks = sb.sql("SELECT * FROM peek", &[]);
    assert_eq!(peeks.len(), 2);
    assert!(peeks.iter().all(|p| p["source"] == "command"));
    bob.write("src/report.py", REPORT);
    assert!(sb.sql("SELECT symbol FROM peek_dep", &[]).is_empty());
}

// ---------------------------------------------------------------- implicit look

// TS: "implicit look: a warning that shows the peer's code counts as one" › 'a warning with code lines is recorded as a look (source warning); a line-level warning is not'
#[test]
fn implicit_look_a_warning_with_code_lines_is_recorded_as_a_look_a_line_level_warning_is_not() {
    {
        let sb = scene(None, &[]);
        let (alice, bob) = agents(&sb);
        bob.read("src/geometry.py");
        alice.write("src/geometry.py", &v2());
        assert_eq!(sb.sql("SELECT * FROM peek", &[]).len(), 0, "not before the warning is delivered");
        let ws = next_warnings(&bob);
        assert_match(&ws[0].text, r"\n {2}Now: `def area\(width, height, unit\)`");
        let peeks = sb.sql("SELECT * FROM peek", &[]);
        assert_eq!(peeks.len(), 1);
        assert_eq!(peeks[0]["source"], "warning");
        assert_eq!(peeks[0]["symbol"], "area");
        assert_eq!(peeks[0]["version"], json!(blob_oid(&v2())), "the peer's version the warning showed");
        assert_eq!(peeks[0]["peer_txn"], json!(txn_of(&sb, sb.wt("a").s())), "linked to the peer's work");
        assert_eq!(peeks[0]["content"], json!(v2()), "the text shown");
        assert_eq!(
            parse(&peeks[0]["symbols_json"]),
            json!([{"qualname": "area", "name": "area", "sig": "def area(width, height, unit)", "returns": "return (width * height, unit)", "differs": true}])
        );
        let ks = sb.sql("SELECT * FROM access WHERE mode = 'peek'", &[]);
        assert_eq!(parse(&ks[0]["detail_json"])["via"], "warning");
        assert_eq!(ks[0]["workspace_root"], Value::Null);
        assert_eq!(sb.sql("SELECT * FROM peek_dep", &[]).len(), 0, "only a read: no dependency");
    }
    for warn in [json!({"relevance": "lines"}), json!({"uncommitted": false})] {
        let sb = scene(Some(json!({"version": 1, "warn": warn})), &[]);
        let (alice, bob) = agents(&sb);
        bob.read("src/geometry.py");
        alice.write("src/geometry.py", &v2());
        assert_eq!(next_warnings(&bob).len(), 1, "{warn}");
        assert_eq!(sb.sql("SELECT * FROM peek", &[]).len(), 0, "no look: {warn}");
    }
}

// TS: "implicit look: a warning that shows the peer's code counts as one" › "check --json: a dependency on code a warning showed is a dirty_read of the peer; none where the delivered-warnings rule already judges the peer (was test/peek.test.ts)"
#[test]
fn implicit_look_check_json_a_dependency_on_code_a_warning_showed_is_a_dirty_read_of_the_peer() {
    // A change to area's body: the warning showed the peer's code, bob's new code uses area, and either version fits it.
    for reads in ["read-set", "read-committed"] {
        let sb = scene(Some(json!({"version": 1, "landing": {"reads": reads}})), &[]);
        let (alice, bob) = agents(&sb);
        bob.read("src/geometry.py");
        alice.write("src/geometry.py", &GEOMETRY.replace("    return width * height", "    return (width * height, \"m2\")"));
        assert_match(&next_warnings(&bob)[0].text, r#"Returns: `return \(width \* height, "m2"\)`"#);
        bob.write("src/report.py", "from geometry import area\n\n\ndef summary():\n    return area(2, 3)[0]\n");
        let found: Vec<Value> = check(&sb, sb.wt("b"), NO_ARGS).into_iter().filter(|f| f["kind"] == finding::DIRTY_READ).collect();
        let got: Vec<Value> =
            found.iter().map(|f| json!([f["severity"], f["level"], f["symbols"], f["other"]["txnId"], f["path"]])).collect();
        assert_eq!(got, vec![json!(["low", "warn", ["area (warning)"], txn_of(&sb, sb.wt("a").s()), "src/geometry.py"])], "{reads}");
        assert_match(
            found[0]["message"].as_str().unwrap(),
            r#"^src/geometry\.py: your code may depend on area as alice \(workspace wt-a, branch a\) has it in work that hasn't landed \(mascc showed it to you in a warning\): `def area\(width, height\)`; `return \(width \* height, "m2"\)`; mascc can't tell which version it uses"#,
        );
    }
    // A signature change under read-committed: the rule for delivered warnings judges the peer (a dirty_read of the
    // signature); the warning's look adds no second finding.
    let sb = scene(Some(json!({"version": 1, "landing": {"reads": "read-committed"}})), &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &v2());
    next_warnings(&bob);
    bob.write("src/report.py", REPORT);
    let found: Vec<Value> = check(&sb, sb.wt("b"), NO_ARGS).into_iter().filter(|f| f["kind"] == finding::DIRTY_READ).collect();
    let got: Vec<Value> = found.iter().map(|f| json!([f["severity"], f["symbols"]])).collect();
    assert_eq!(got, vec![json!(["high", ["area (signature)"]])]);
    assert_match(
        found[0]["message"].as_str().unwrap(),
        r"^src/geometry\.py: you were told about txn #\d+'s change to the signature of area, which is still uncommitted and isn't on the target",
    );
}

// TS: "implicit look: a warning that shows the peer's code counts as one" › 'a later write that uses the symbol depends on the peer: a dirty_read finding, and the landing waits for it'
#[test]
fn implicit_look_a_later_write_that_uses_the_symbol_depends_on_the_peer_and_the_landing_waits_for_it() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &v2());
    next_warnings(&bob);
    bob.write("src/report.py", REPORT);
    let a_txn = txn_of(&sb, sb.wt("a").s());
    let deps = sb.sql("SELECT * FROM peek_dep", &[]);
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0]["symbol"], "area");
    assert_eq!(deps[0]["peer_txn"], json!(a_txn));
    // The dependency's own finding, as the landing judges it (landing.reads: read-set): the line written against
    // alice's unlanded version, which makes the landing wait for alice.
    let all = check(&sb, sb.wt("b"), NO_ARGS);
    let f = all
        .iter()
        .find(|x| x["kind"] == finding::READ_VERSION_MISMATCH && x["other"]["txnId"] == json!(a_txn))
        .unwrap_or_else(|| panic!("{all:?}"));
    assert_eq!(f["level"], "error");
    assert_match(f["message"].as_str().unwrap(), r"^src/report\.py: `.*area\(.*` \(written against txn #\d+'s uncommitted version\)");
    commit_all(sb.wt("b"), "report");
    let waiting = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(waiting.result, land::DEFERRED, "{}", waiting.raw);
    assert_match(waiting.reason.as_deref().unwrap_or(""), r"^waiting for .* to land");
    commit_all(sb.wt("a"), "area: units");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::LANDED);
    let landed = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(landed.result, land::LANDED, "{}", landed.raw);
}

/// Under 'read-set' the line rests on the version the warning showed, but the form it uses is the target's.
fn still_fits_the_target(reads: &str) {
    let sb = scene(Some(policy_json(&[(policy::READS, json!(reads))])), &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &v2());
    next_warnings(&bob);
    bob.write("src/report.py", &REPORT.replace("area(2, 3, \"m\")[0]", "area(2, 3)")); // main's area: two parameters, a number
    assert_eq!(sb.sql("SELECT * FROM peek_dep", &[]).len(), 1, "it uses the name: a dependency");
    commit_all(sb.wt("b"), "report");
    let landed = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(landed.result, land::LANDED, "{}", landed.raw);
}

// TS: "implicit look: …" › `code that still fits the target's version of the symbol is no dirty read: it lands without waiting (${reads})` (read-set)
#[test]
fn implicit_look_code_that_still_fits_the_targets_version_of_the_symbol_is_no_dirty_read_read_set() {
    still_fits_the_target("read-set");
}

// TS: "implicit look: …" › `code that still fits the target's version of the symbol is no dirty read: it lands without waiting (${reads})` (read-committed)
#[test]
fn implicit_look_code_that_still_fits_the_targets_version_of_the_symbol_is_no_dirty_read_read_committed() {
    still_fits_the_target("read-committed");
}

// TS: "implicit look: …" › "under read-set, a call that only the shown version's parameters accept still waits for the peer"
#[test]
fn implicit_look_under_read_set_a_call_that_only_the_shown_versions_parameters_accept_still_waits_for_the_peer() {
    let sb = scene(Some(policy_json(&[(policy::READS, json!(policy::READS_READ_SET))])), &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &v2());
    next_warnings(&bob);
    bob.write("src/report.py", &REPORT.replace("area(2, 3, \"m\")[0]", "area(2, 3, \"m\")")); // only alice's area takes a unit
    commit_all(sb.wt("b"), "report");
    let early = land(&sb, sb.wt("b"), NO_ARGS);
    assert_ne!(early.result, land::LANDED, "{}", early.raw);
}

// TS: "implicit look: …" › 'the peer revises the symbol: "changed again" with the new code; the fix depends on the new version and lands after the peer'
#[test]
fn implicit_look_the_peer_revises_the_symbol_changed_again_with_the_new_code_the_fix_lands_after_the_peer() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &v2());
    next_warnings(&bob);
    bob.write("src/report.py", REPORT);
    alice.write("src/geometry.py", &v3());
    let ws = next_warnings_of(&bob, "src/report.py");
    let w = ws
        .iter()
        .find(|x| x.text.contains("changed area again since mascc showed it to you"))
        .unwrap_or_else(|| panic!("{}", ws.iter().map(|x| x.text.as_str()).collect::<Vec<_>>().join("\n---\n")));
    assert_match(&w.text, r#"\n {2}Now: `def area\(width, height, units\)`\n {2}Returns: `return \{"value": width \* height, "units": units\}`"#);
    // That delivery is a look at the new version; bob's fix uses it.
    let v3_oid = blob_oid(&v3());
    assert!(sb.sql("SELECT version FROM peek WHERE source = 'warning'", &[]).iter().any(|x| x["version"] == json!(v3_oid)));
    // bob rewrites the whole file for the new version.
    bob.write("src/report.py", REPORT3);
    let deps = sb.sql("SELECT * FROM peek_dep", &[]);
    assert_eq!(
        parse(&deps[0]["contract_json"])["sig"],
        "def area(width, height, units)",
        "the dependency is on the version bob fixed its code for"
    );
    commit_all(sb.wt("b"), "report");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, land::DEFERRED, "waits for alice");
    commit_all(sb.wt("a"), "area v3");
    assert_eq!(land(&sb, sb.wt("a"), NO_ARGS).result, land::LANDED);
    let landed = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(landed.result, land::LANDED, "{}", landed.raw);
}

// TS: "implicit look: …" › 'the peer aborts its work: the dependent agent is told'
#[test]
fn implicit_look_the_peer_aborts_its_work_the_dependent_agent_is_told() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &v2());
    next_warnings(&bob);
    bob.write("src/report.py", REPORT);
    assert_eq!(sb.mascc(&argv![cmd::DROP, "--reason", "changed my mind"], sb.wt("a")).code, 0);
    let ws = next_warnings(&bob);
    let w = ws.iter().find(|x| x.text.contains("was aborted")).expect("warned");
    assert_match(&w.text, ABORTED);
}

// TS: "implicit look: …" › 'a warning about a symbol the agent never uses: a recorded read, no dependency, no wait'
#[test]
fn implicit_look_a_warning_about_a_symbol_the_agent_never_uses_a_recorded_read_no_dependency_no_wait() {
    let sb = scene(None, &[]);
    let (alice, bob) = agents(&sb);
    bob.read("src/geometry.py");
    alice.write("src/geometry.py", &v2());
    assert_eq!(next_warnings(&bob).len(), 1);
    assert_eq!(sb.sql("SELECT * FROM peek WHERE source = 'warning'", &[]).len(), 1, "the read is recorded");
    bob.write("src/other.py", "def unrelated():\n    return 1\n");
    assert_eq!(sb.sql("SELECT * FROM peek_dep", &[]).len(), 0);
    commit_all(sb.wt("b"), "other");
    let landed = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(landed.result, land::LANDED, "{}", landed.raw);
}
