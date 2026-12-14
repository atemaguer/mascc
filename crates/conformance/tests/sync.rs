//! Conformance: after a landing that concerns an agent's work, mascc merges the integration branch
//! into the agent's workspace at its next tool call (sync, automation.sync auto, the default), keeps its uncommitted
//! changes, and says so; with the sync off, or when the merge would conflict, it changes nothing and tells the agent to
//! merge. In detail: what is relevant, conflicts, an operation in progress, local state that survives, the warning's
//! text, shared checkouts, the time budget, and Claude Code's call patterns (parallel calls, denied and failed calls,
//! PostToolBatch) and Codex's.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use mascc_conformance::scenario::{commit_all, is_ancestor, land, LandResult, AREA_SIG, FILES, NO_ARGS};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Map, Value};

// ---------------------------------------------------------------- small helpers

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| panic!("regex {p}: {e}"))
}

#[track_caller]
fn assert_match(text: &str, pattern: &str) {
    assert!(re(pattern).is_match(text), "expected /{pattern}/ in:\n{text}");
}

#[track_caller]
fn assert_no_match(text: &str, pattern: &str) {
    assert!(!re(pattern).is_match(text), "unexpected /{pattern}/ in:\n{text}");
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_millis() as u64
}

/// Alice reads area and calls it in uncommitted work; bob changes area, updates the caller on main, and lands.
fn scenario<'a>(sb: &'a Sandbox, alice_env: &[(&str, &str)]) -> ClaudeAgent<'a> {
    let mut alice = ClaudeAgent::new(sb, "cc-alice", sb.wt("a"));
    for (k, v) in alice_env {
        alice = alice.env(k, v);
    }
    let bob = ClaudeAgent::new(sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");
    assert_eq!(land(sb, sb.wt("b"), NO_ARGS).result, "landed");
    alice
}

// ---------------------------------------------------------------- conformance: sync after a landing

// TS: 'main is merged into the workspace at the next tool call; uncommitted work is kept; the warning says what to update'
#[test]
fn main_is_merged_at_the_next_tool_call_uncommitted_work_is_kept_the_warning_says_what_to_update() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = scenario(&sb, &[]);
    let head = git(sb.wt("a"), &["rev-parse", "HEAD"]);
    let next = alice.read("README.md");
    assert!(is_ancestor(sb.wt("a"), "main", "HEAD"), "main is in alice's workspace (HEAD was {head}): {}", next.context);
    assert_match(&sb.read_file(sb.wt("a"), "pkg/geo.py"), r"def area\(w, h, unit\)");
    assert_match(&sb.read_file(sb.wt("a"), "pkg/report.py"), r"def double\(w, h\):\n {4}return geo\.area\(w, h\) \* 2");
    assert_match(&git(sb.wt("a"), &["status", "--porcelain"]), r"pkg/report\.py");
    let items = warning_items(&next.context);
    assert!(items.iter().any(|i| i.contains("merged main")), "{}", next.context);
    assert_match(&next.context, r"pkg/report\.py:\d+");
    let ev = sb.sql("SELECT COUNT(*) AS n FROM txn_event WHERE kind = 'refresh'", &[]);
    assert!(ev[0]["n"].as_i64().unwrap_or(0) >= 1, "recorded as a refresh event");
}

// TS: 'with the sync off for the agent (advise), nothing is merged, and the warning tells it to merge'
#[test]
fn with_the_sync_off_for_the_agent_advise_nothing_is_merged_and_the_warning_tells_it_to_merge() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = scenario(&sb, &[(env::SYNC, "advise")]);
    let head = git(sb.wt("a"), &["rev-parse", "HEAD"]);
    let first = alice.read("README.md");
    let second = alice.read("README.md");
    let text = format!("{}\n{}", first.context, second.context);
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head, "HEAD did not move");
    assert_match(&sb.read_file(sb.wt("a"), "pkg/geo.py"), r"def area\(w, h\):");
    assert!(!warning_items(&text).is_empty(), "{text}");
    assert_match(&text, r"(?i)merge|rebase");
}

// TS: 'a merge that would conflict changes nothing, and the warning names the file'
#[test]
fn a_merge_that_would_conflict_changes_nothing_and_the_warning_names_the_file() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, "landed");
    // Alice changes the same lines, uncommitted, after bob landed: main can't be merged into her workspace cleanly.
    let head = git(sb.wt("a"), &["rev-parse", "HEAD"]);
    let edit = alice.edit("pkg/geo.py", "def area(w, h):\n    return w * h", "def area(w, h):\n    return float(w) * h");
    let before = sb.read_file(sb.wt("a"), "pkg/geo.py");
    let next = alice.read("README.md");
    let after = alice.read("README.md");
    assert_eq!(git(sb.wt("a"), &["rev-parse", "HEAD"]), head);
    assert_eq!(sb.read_file(sb.wt("a"), "pkg/geo.py"), before, "her file is untouched");
    let text = format!("{}\n{}\n{}", edit.context, next.context, after.context);
    assert_match(&text, r"pkg/geo\.py");
    assert_match(&text, r"(?i)merge");
}

// ---- automation.sync in detail (was test/refresh.test.ts) ----
// A package with a helper h0 and two modules that call it; bob changes h0's signature, updates the calls on main and
// lands; alice, who uses h0 in uncommitted work, gets main merged into her workspace at her next tool call.

const H0: &str = "# helper h0\n\n\ndef h0(x):\n    return x + 7\n";
const H0_SCALE: &str = "# helper h0\n\n\ndef h0(x, scale):\n    return (x + 7) * scale\n";
const M10: &str =
    "# module m10\nfrom pkg import h0\n\n\ndef f10_0(x):\n    return h0.h0(x) + 3\n\n\ndef f10_1(x):\n    return x + 4\n";
const OTHER: &str = "# other\n\n\ndef other(x):\n    return x - 1\n";

fn h_files() -> Vec<(String, String)> {
    vec![
        ("pkg/__init__.py".into(), String::new()),
        ("pkg/h0.py".into(), H0.into()),
        ("pkg/m10.py".into(), M10.into()),
        ("pkg/m11.py".into(), M10.replace("10", "11")),
        ("pkg/other.py".into(), OTHER.into()),
        ("README.md".into(), "# demo\n".into()),
    ]
}

fn h_sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(&h_files()))
}

/// What a Codex agent is told when a merge is left to it: its sandbox may stop git.
const CODEX_GIT_DENIED: &str = "If git cannot write here (a sandbox error such as \"Operation not permitted\" or \"unable to lock\"), tell the user, and do not continue against the old code.";

/// The local policy (policy.json in the state directory), with automation.sync `sync` (None: the default); `extra`
/// replaces top-level keys.
fn sync_policy(sb: &Sandbox, sync: Option<&str>, extra: Value) {
    let mut automation = json!({"boundaries": "manual", "landing": "manual"});
    if let Some(s) = sync {
        automation["sync"] = json!(s);
    }
    let mut p = json!({
        "version": 1, "warn": {"enabled": true, "max_per_delivery": 10, "uncommitted": true}, "default_action": "warn",
        "landing": {"reads": "read-committed", "scope": "whole"},
        "automation": automation,
    });
    if let Value::Object(x) = extra {
        p.as_object_mut().unwrap().extend(x);
    }
    fs::write(sb.store_path().parent().unwrap().join("policy.json"), serde_json::to_string(&p).unwrap()).unwrap();
}

enum Impl<'a> {
    Claude(ClaudeAgent<'a>),
    Codex(CodexAgent<'a>),
}

/// One agent's tools (Claude Code, or Codex), through the hook: what each call delivered is kept in `notes`.
struct Agent<'a> {
    imp: Impl<'a>,
    wt: PathBuf,
    notes: RefCell<Vec<String>>,
    times: RefCell<Vec<u128>>,
}

fn agent<'a>(sb: &'a Sandbox, session: &str, wt: impl Into<PathBuf>) -> Agent<'a> {
    let wt = wt.into();
    Agent { imp: Impl::Claude(ClaudeAgent::new(sb, session, wt.clone())), wt, notes: RefCell::default(), times: RefCell::default() }
}

fn codex_agent<'a>(sb: &'a Sandbox, session: &str, wt: impl Into<PathBuf>) -> Agent<'a> {
    let wt = wt.into();
    Agent { imp: Impl::Codex(CodexAgent::new(sb, session, wt.clone())), wt, notes: RefCell::default(), times: RefCell::default() }
}

impl Agent<'_> {
    fn abs(&self, rel: &str) -> PathBuf {
        self.wt.join(rel)
    }

    fn call(&self, tool: &str, input: Value, run: impl FnOnce() -> Value) -> CallResult {
        let t = Instant::now();
        let x = match &self.imp {
            Impl::Claude(a) => a.call(tool, input, run),
            Impl::Codex(a) => a.call(tool, input, run),
        };
        self.times.borrow_mut().push(t.elapsed().as_millis());
        for h in std::iter::once(&x.pre).chain(x.post.as_ref()) {
            if !h.context.is_empty() {
                self.notes.borrow_mut().push(h.context.clone());
            }
        }
        x
    }

    fn notes(&self) -> Vec<String> {
        self.notes.borrow().clone()
    }

    fn len(&self) -> usize {
        self.notes.borrow().len()
    }

    fn last(&self) -> String {
        self.notes.borrow().last().cloned().unwrap_or_default()
    }

    fn read(&self, rel: &str) -> CallResult {
        let file = self.abs(rel);
        self.call("Read", json!({"file_path": file.s()}), || {
            let content = fs::read_to_string(&file).unwrap();
            let n = content.split('\n').count() - 1;
            json!({"type": "text", "file": {"filePath": file.s(), "content": content, "startLine": 1, "numLines": n, "totalLines": n}})
        })
    }

    fn edit(&self, rel: &str, from: &str, to: &str) -> CallResult {
        let file = self.abs(rel);
        let before = fs::read_to_string(&file).unwrap();
        assert!(before.contains(from), "{rel} has {}", to_json(&json!(from)));
        self.call("Edit", json!({"file_path": file.s(), "old_string": from, "new_string": to}), || {
            fs::write(&file, before.replacen(from, to, 1)).unwrap();
            json!({"filePath": file.s(), "oldString": from, "newString": to})
        })
    }

    fn commit(&self, msg: &str) -> String {
        commit_all(&self.wt, msg)
    }
}

fn head(wt: impl AsRef<Path>) -> String {
    git(wt, &["rev-parse", "HEAD"])
}

fn status(wt: impl AsRef<Path>) -> String {
    git(wt, &["status", "--porcelain=v1", "--untracked-files=all"])
}

fn events(sb: &Sandbox, kind: &str) -> Vec<Value> {
    sb.sql("SELECT detail_json AS d FROM txn_event WHERE kind = ? ORDER BY id", &[json!(kind)])
        .iter()
        .map(|e| serde_json::from_str(e["d"].as_str().unwrap()).unwrap())
        .collect()
}

/// A field of each event.
fn field(evs: &[Value], k: &str) -> Vec<Value> {
    evs.iter().map(|e| e[k].clone()).collect()
}

/// Every file under the workspace but .git, with its content: to check that a workspace was left exactly as it was.
fn snapshot(wt: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            if e.file_name() == ".git" {
                continue;
            }
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                walk(root, &p, out);
            } else {
                out.insert(p.strip_prefix(root).unwrap().s().to_string(), fs::read_to_string(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(wt, wt, &mut out);
    out
}

/// `land --json`: the first result, which must be `want` when given.
fn land_as(sb: &Sandbox, cwd: impl AsRef<Path>, want: Option<&str>) -> LandResult {
    let res = land(sb, cwd, NO_ARGS);
    assert!(
        [land::exit::LANDED, land::exit::REJECTED, land::exit::DEFERRED].contains(&res.code),
        "{} {}",
        res.code,
        to_json(&res.raw)
    );
    if let Some(w) = want {
        assert_eq!(res.result, w, "{}", serde_json::to_string_pretty(&res.raw).unwrap());
    }
    res
}

/// bob (wt-b) changes h0's signature and updates the existing calls, commits, and lands it through the landing check.
fn bob_lands_scale(sb: &Sandbox) {
    bob_lands_scale_as(sb, &agent(sb, "cc-bob", sb.wt("b")));
}

fn bob_lands_scale_as(sb: &Sandbox, bob: &Agent) {
    bob.read("pkg/h0.py");
    bob.edit("pkg/h0.py", H0, H0_SCALE);
    bob.edit("pkg/m10.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3");
    bob.edit("pkg/m11.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3");
    bob.commit("h0: scale");
    land_as(sb, sb.wt("b"), Some(land::LANDED));
}

/// alice (wt-a) reads h0 and adds a function to m10 that calls it the old way, uncommitted.
fn alice_uses_h0(sb: &Sandbox) -> Agent<'_> {
    alice_uses_h0_as(agent(sb, "cc-alice", sb.wt("a")))
}

fn alice_uses_h0_as(alice: Agent<'_>) -> Agent<'_> {
    alice.read("pkg/h0.py");
    alice.read("pkg/m10.py");
    alice.edit("pkg/m10.py", "    return x + 4\n", "    return x + 4\n\n\ndef feat_10(x):\n    return h0.h0(x) * 2\n");
    alice
}

/// One more call by the agent; what that call delivered.
fn next_call(a: &Agent) -> String {
    let n = a.len();
    a.read("README.md");
    a.notes()[n..].join("\n")
}

fn read_wt(sb: &Sandbox, rel: &str) -> String {
    fs::read_to_string(sb.wt("a").join(rel)).unwrap()
}

// ---------------------------------------------------------------- conformance: automation.sync auto

// The store refuses every write once the sync has merged (as it can under load: its write lock stays busy past the
// hook's deadline). The merge stays, so the agent is still told, in this call's answer, that mascc merged main into
// its files and what to update; nothing is marked delivered that the agent did not get, and nothing is said twice.
#[test]
fn auto_a_store_busy_after_the_merge_still_gives_the_agent_the_syncs_message() {
    let sb = h_sandbox();
    sync_policy(&sb, None, json!({}));
    let alice = alice_uses_h0(&sb);
    bob_lands_scale(&sb);
    let main = head(&sb.main);
    sb.set_env(env::TEST_BUSY_AFTER, "sync");
    let said = next_call(&alice);
    sb.unset_env(env::TEST_BUSY_AFTER);
    assert_eq!(git(sb.wt("a"), &["merge-base", "--is-ancestor", &main, "HEAD"]), "", "the workspace has main");
    assert_match(&said, r"(?m)^- \[high\] mascc merged main into this workspace \(your uncommitted changes are kept\)\. It brings agent cc-bob's change to pkg/h0\.py, pkg/m10\.py\. ");
    assert_match(&said, r"Your code still uses the old version; update it:\n  h0 \(pkg/h0\.py\): changed the signature of h0");
    let log = sb.errors_log().unwrap_or_default();
    assert_match(&log, r"the mascc store is busy: .* \(the sync merged main into the workspace; its message is in this answer, and it is recorded at a later event\)");
    let refresh_notes = || sb.sql("SELECT delivered_call, hook_ms, message FROM notification WHERE kind = 'refresh'", &[]);
    assert!(refresh_notes().is_empty(), "nothing recorded yet: {:?}", refresh_notes());
    let deferred = sb.store_path().parent().unwrap().join("sync-unrecorded");
    assert_eq!(fs::read_dir(&deferred).unwrap().count(), 1, "the record waits in the state directory");
    // The store is free again: the next event records the sync, its message delivered at the call that showed it;
    // the agent is not told again, and nothing is merged again.
    let n = alice.len();
    assert_no_match(&next_call(&alice), "mascc merged main");
    assert_eq!(fs::read_dir(&deferred).unwrap().count(), 0, "recorded, and removed");
    let notes = refresh_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0]["delivered_call"].as_i64().is_some() && notes[0]["hook_ms"].as_i64().is_some(), "{notes:?}");
    assert_match(notes[0]["message"].as_str().unwrap(), "^mascc merged main into this workspace");
    assert!(!events(&sb, "refresh").is_empty());
    assert!(alice.notes()[n..].iter().all(|t| !t.contains("mascc merged main")));
    assert_eq!(git(sb.wt("a"), &["merge-base", "--is-ancestor", &main, "HEAD"]), "");
}

// ---------------------------------------------------------------- the SDK's sync, through mascc serve (gRPC)

/// Alice works through the gRPC service the SDKs use (a server without the busy switch): she reads h0 and m10, and
/// adds a call of h0 the old way to m10, uncommitted. Bob then lands h0's new signature (hooks, no server). Then a
/// server whose store refuses every write once a sync has merged (`MASCC_TEST_BUSY_AFTER=sync`), and alice's handle.
fn sdk_alice_then_bob_lands(sb: &Sandbox) -> (Server, pb::TxnHandle) {
    let a = {
        let s = Server::start(sb, &["--tick", "20"]);
        let g = s.grpc();
        let a = g.begin(&sb.wt("a"), "alice", "s-alice");
        g.observe(&a, read_of("pkg/h0.py", Some(sb.read_file(sb.wt("a"), "pkg/h0.py")))).expect("alice reads h0");
        let before = sb.read_file(sb.wt("a"), "pkg/m10.py");
        g.observe(&a, read_of("pkg/m10.py", Some(before.clone()))).expect("alice reads m10");
        let after = before.replacen("    return x + 4\n", "    return x + 4\n\n\ndef feat_10(x):\n    return h0.h0(x) * 2\n", 1);
        sb.write_file(sb.wt("a"), "pkg/m10.py", &after);
        g.observe(&a, write_of("pkg/m10.py", &before, &after)).expect("alice writes m10");
        assert_eq!(s.stop(), Some(0));
        a
    };
    bob_lands_scale(sb);
    (Server::start_env(sb, &["--tick", "20"], &[(env::TEST_BUSY_AFTER, "sync")]), a)
}

/// The sync's text, when it merged.
fn merged_text(r: Option<&pb::SyncResult>) -> Option<String> {
    match r.and_then(|r| r.result.as_ref()) {
        Some(pb::sync_result::Result::Merged(m)) => Some(m.text.clone()),
        _ => None,
    }
}

/// After a sync whose record the store refused: the merge is in git, nothing is in the store yet, the record waits
/// in the state directory, and errors.log says so. Then the next call records it, once: the deferred directory is
/// empty, one `refresh` event; a later call merges nothing again.
fn sdk_after_a_refused_record(sb: &Sandbox, g: &GrpcConn, a: &pb::TxnHandle, main: &str) -> pb::InvalidationsResponse {
    assert!(is_ancestor(sb.wt("a"), main, "HEAD"), "the workspace has main");
    assert!(read_wt(sb, "pkg/m10.py").contains("def feat_10(x):"), "alice's uncommitted work is kept");
    assert!(events(sb, "refresh").is_empty(), "nothing recorded yet");
    let deferred = sb.store_path().parent().unwrap().join("sync-unrecorded");
    assert_eq!(fs::read_dir(&deferred).unwrap().count(), 1, "the record waits in the state directory");
    let log = sb.errors_log().unwrap_or_default();
    assert_match(&log, r"the mascc store is busy: .* \(the sync merged main into the workspace; its record is kept and recorded at a later call\)");
    // The store is free again (the switch covers only the sync's own step): the next call records it.
    let inv = g.invalidations(a).expect("invalidations");
    assert_eq!(fs::read_dir(&deferred).unwrap().count(), 0, "recorded, and removed");
    assert_eq!(events(sb, "refresh").len(), 1, "one sync recorded");
    g.observe(a, read_of("README.md", None)).expect("a later observation");
    let again = g.call(|mut c| {
        let a = a.clone();
        async move { c.sync(pb::SyncRequest { txn: Some(a) }).await }
    });
    assert_eq!(merged_text(again.expect("sync").result.as_ref()), None, "nothing is merged again");
    assert_eq!(events(sb, "refresh").len(), 1, "and nothing recorded twice");
    inv
}

// The SDK's sync(): the store refuses every write once the merge is made (as it can under load). The merge is in git,
// so the caller is told (the result says it merged, with its text) instead of "store busy"; the refused record is
// kept and written at the next call, once.
#[test]
fn sdk_a_store_busy_after_the_merge_still_returns_the_merge_and_records_it_later() {
    let sb = own_server_sandbox(RepoOptions::new().files(&h_files()));
    // advise: the observations do not sync; the explicit sync() does.
    sync_policy(&sb, Some("advise"), json!({}));
    let (s, a) = sdk_alice_then_bob_lands(&sb);
    let g = s.grpc();
    let main = head(&sb.main);
    let r = g.call(|mut c| {
        let a = a.clone();
        async move { c.sync(pb::SyncRequest { txn: Some(a) }).await }
    });
    let r = r.unwrap_or_else(|e| panic!("sync() is not refused once the merge is made: {e:?}"));
    let text = merged_text(r.result.as_ref()).unwrap_or_else(|| panic!("the result says it merged: {r:?}"));
    assert_match(&text, "^mascc merged main into this workspace");
    sdk_after_a_refused_record(&sb, &g, &a, &main);
}

// The SDK's observe() with automation.sync auto: the automatic sync merges, then the store refuses its record. The
// observation's response carries the merge (no sync_error), and the agent's message is queued at the next call,
// delivered once.
#[test]
fn sdk_a_store_busy_after_the_automatic_merge_still_reports_it_and_delivers_its_message_once() {
    let sb = own_server_sandbox(RepoOptions::new().files(&h_files()));
    sync_policy(&sb, None, json!({}));
    let (s, a) = sdk_alice_then_bob_lands(&sb);
    let g = s.grpc();
    let main = head(&sb.main);
    let r = g.observe(&a, read_of("README.md", None)).expect("observe");
    assert!(r.sync_error.is_none(), "no sync error once the merge is made: {r:?}");
    let text = merged_text(r.sync.as_ref()).unwrap_or_else(|| panic!("the observation's sync merged: {r:?}"));
    assert_match(&text, "^mascc merged main into this workspace");
    let inv = sdk_after_a_refused_record(&sb, &g, &a, &main);
    let said = |inv: &pb::InvalidationsResponse| format!("{inv:?}").matches("mascc merged main").count();
    assert!(said(&inv) >= 1, "the sync's message is delivered once recorded: {inv:?}");
    let later = g.invalidations(&a).expect("invalidations");
    assert_eq!(said(&later), 0, "and not again: {later:?}");
    let notes = sb.sql("SELECT delivered_at FROM notification WHERE kind = 'refresh'", &[]);
    assert_eq!(notes.len(), 1, "{notes:?}");
}

// TS: 'a relevant landing is brought in at the next PostToolUse; uncommitted work survives; the warning names the calls to fix'
#[test]
fn auto_a_relevant_landing_is_brought_in_at_the_next_post_tool_use_the_warning_names_the_calls_to_fix() {
    let sb = h_sandbox();
    sync_policy(&sb, None, json!({})); // the default is auto
    let alice = alice_uses_h0(&sb);
    let before = head(sb.wt("a"));
    bob_lands_scale(&sb);
    let main = head(&sb.main);
    let next = alice.read("README.md");
    // PreToolUse doesn't refresh: the agent's tool input is already decided.
    assert_no_match(&next.pre.stdout, "mascc merged");
    assert_ne!(head(sb.wt("a")), before, "HEAD moved");
    assert_eq!(git(sb.wt("a"), &["merge-base", "--is-ancestor", &main, "HEAD"]), "", "the workspace has main");
    assert_eq!(read_wt(&sb, "pkg/h0.py"), H0_SCALE);
    let m10 = read_wt(&sb, "pkg/m10.py");
    assert_match(&m10, r"def f10_0\(x\):\n {4}return h0\.h0\(x, 1\) \+ 3");
    assert_match(&m10, r"def feat_10\(x\):\n {4}return h0\.h0\(x\) \* 2");
    assert_eq!(status(sb.wt("a")), "M pkg/m10.py", "still uncommitted, nothing staged, nothing else changed");
    let text = alice.last();
    assert_match(&text, r"mascc merged main into this workspace \(your uncommitted changes are kept\)\. It brings agent cc-bob's change to pkg/h0\.py, pkg/m10\.py\. ");
    assert_match(&text, r"\[high\]");
    assert_match(&text, r"Your code still uses the old version; update it:");
    assert_match(&text, r"\n  h0 \(pkg/h0\.py\): changed the signature of h0 \(added a parameter: scale\)");
    assert_match(&text, r"Now: `def h0\(x, scale\)`");
    let line = m10.split('\n').position(|l| l.contains("h0.h0(x) * 2")).map_or(0, |i| i + 1);
    assert_match(&text, &format!(r"Your calls that still use the old version: pkg/m10\.py:{line}\b"));
    assert_no_match(&text, r"f10_0|:6\b");
    assert_no_match(&text, "git merge");
    assert!(text.len() < 1800, "{}", text.len());
    let ev = &events(&sb, "refresh")[0];
    assert_eq!(ev["origin"], "mascc");
    assert_eq!(ev["head"], json!(head(sb.wt("a"))));
    assert_eq!(ev["to"], json!(main));
    // A second call does nothing more.
    let n = alice.len();
    alice.read("README.md");
    assert_eq!(alice.len(), n);
    assert_eq!(events(&sb, "refresh").len(), 1);
}

// TS: 'an unrelated landing does not refresh; reading the changed file later makes it relevant'
#[test]
fn auto_an_unrelated_landing_does_not_refresh_reading_the_changed_file_later_makes_it_relevant() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = alice_uses_h0(&sb);
    let before = head(sb.wt("a"));
    let bob = agent(&sb, "cc-bob", sb.wt("b"));
    bob.edit("pkg/other.py", "def other(x):", "def other(x, y):");
    bob.commit("other: y");
    land_as(&sb, sb.wt("b"), Some(land::LANDED));
    alice.read("README.md");
    assert_eq!(head(sb.wt("a")), before, "not refreshed");
    assert!(!alice.notes().iter().any(|n| n.contains("mascc merged")));
    assert_eq!(field(&events(&sb, "refresh_skip"), "reason"), vec![json!("not_relevant")]);
    alice.read("README.md");
    assert_eq!(events(&sb, "refresh_skip").len(), 1, "judged once for this tip and HEAD");
    // Now alice reads the file whose function's signature changed: at that call's end, mascc brings main in.
    alice.read("pkg/other.py");
    assert_ne!(head(sb.wt("a")), before);
    assert_match(
        &alice.last(),
        r"mascc merged main.*You read code it changed; nothing you wrote uses it yet:[\s\S]*Now: `def other\(x, y\)`",
    );
    assert_match(&alice.last(), r"\[medium\]");
}

// TS: 'a merge that would conflict leaves the workspace untouched and gives the advice, with the files (Claude and Codex)'
#[test]
fn auto_a_merge_that_would_conflict_leaves_the_workspace_untouched_and_gives_the_advice_claude_and_codex() {
    for codex in [false, true] {
        let sb = h_sandbox();
        // bob must not build on alice's version (a dirty read would hold his landing)
        sync_policy(&sb, Some("auto"), json!({"warn": {"uncommitted": false}}));
        let alice =
            if codex { codex_agent(&sb, "cx-alice", sb.wt("a")) } else { agent(&sb, "cc-alice", sb.wt("a")) };
        alice.read("pkg/h0.py");
        alice.edit("pkg/h0.py", "def h0(x):", "def h0(x, offset=0):"); // the same line bob changes, uncommitted
        let state = |sb: &Sandbox| (head(sb.wt("a")), snapshot(&sb.wt("a")), status(sb.wt("a")));
        let before = state(&sb);
        bob_lands_scale(&sb);
        let out = next_call(&alice);
        assert_eq!(state(&sb), before, "untouched");
        assert!(
            out.contains("main now has agent cc-bob's change to pkg/h0.py. mascc couldn't merge main into your workspace: the merge would conflict (your uncommitted changes and main change the same lines) in pkg/h0.py; run `git merge --autostash main`, resolve the conflicts, and update your calls."),
            "{out}"
        );
        assert_eq!(
            out.split(CODEX_GIT_DENIED).count() - 1,
            if codex { 1 } else { 0 },
            "Codex is also told (once) what to do if its sandbox stops git"
        );
        let skips: Vec<Value> = events(&sb, "refresh_skip").iter().map(|e| json!([e["reason"], e["files"]])).collect();
        assert_eq!(skips, vec![json!(["not_clean", ["pkg/h0.py"]])]);
    }
}

// TS: 'committed work that conflicts with main: not clean either'
#[test]
fn auto_committed_work_that_conflicts_with_main_not_clean_either() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = agent(&sb, "cc-alice", sb.wt("a"));
    alice.read("pkg/h0.py");
    alice.edit("pkg/h0.py", "return x + 7", "return x + 8");
    alice.commit("h0: 8");
    let before = (head(sb.wt("a")), snapshot(&sb.wt("a")));
    let bob = agent(&sb, "cc-bob", sb.wt("b"));
    bob.edit("pkg/h0.py", "return x + 7", "return x + 9");
    bob.commit("h0: 9");
    land_as(&sb, sb.wt("b"), Some(land::LANDED));
    alice.read("README.md");
    assert_eq!((head(sb.wt("a")), snapshot(&sb.wt("a"))), before);
    assert_match(&alice.last(), r"your commits and main change the same lines\) in pkg/h0\.py");
}

// TS: 'uncommitted, staged and untracked changes all survive, as they were; a file both changed is merged'
#[test]
fn auto_uncommitted_staged_and_untracked_changes_all_survive_a_file_both_changed_is_merged() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = alice_uses_h0(&sb); // m10.py: unstaged, and bob changes another function of it
    let a = sb.wt("a");
    fs::write(a.join("notes.txt"), "untracked\n").unwrap();
    fs::write(a.join("README.md"), "# demo\nstaged\n").unwrap();
    git(&a, &["add", "README.md"]);
    fs::write(a.join("staged-new.py"), "NEW = 1\n").unwrap();
    git(&a, &["add", "staged-new.py"]);
    bob_lands_scale(&sb);
    alice.read("pkg/other.py");
    assert_match(&alice.last(), "mascc merged main");
    assert_eq!(status(&a), "M  README.md\n M pkg/m10.py\nA  staged-new.py\n?? notes.txt");
    assert_eq!(fs::read_to_string(a.join("notes.txt")).unwrap(), "untracked\n");
    assert_eq!(git(&a, &["show", ":README.md"]), "# demo\nstaged");
    assert_match(&read_wt(&sb, "pkg/m10.py"), r"h0\.h0\(x, 1\) \+ 3[\s\S]*feat_10");
}

// TS: 'an operation in progress (merge, rebase) is respected: nothing changes until it is over'
#[test]
fn auto_an_operation_in_progress_merge_rebase_is_respected_nothing_changes_until_it_is_over() {
    for marker in ["MERGE_HEAD", "rebase-merge"] {
        let sb = h_sandbox();
        sync_policy(&sb, Some("auto"), json!({}));
        let alice = alice_uses_h0(&sb);
        bob_lands_scale(&sb);
        let git_dir = git(sb.wt("a"), &["rev-parse", "--absolute-git-dir"]);
        let at = Path::new(&git_dir).join(marker);
        if marker == "MERGE_HEAD" {
            fs::write(&at, format!("{}\n", head(sb.wt("a")))).unwrap();
        } else {
            fs::create_dir(&at).unwrap();
        }
        let before = (head(sb.wt("a")), snapshot(&sb.wt("a")));
        alice.read("README.md");
        assert_eq!((head(sb.wt("a")), snapshot(&sb.wt("a"))), before, "{marker}");
        let busy = re("mascc merged|couldn't merge main into your workspace:");
        assert!(!alice.notes().iter().any(|n| busy.is_match(n)));
        assert_eq!(events(&sb, "refresh_skip").last().unwrap()["reason"], "in_progress_op");
        // The agent is told what changed at once, with the code, and that mascc will merge it.
        assert_match(
            &alice.last(),
            r"main now has agent cc-bob's change to pkg/h0\.py, pkg/m10\.py\. mascc couldn't merge main into your workspace yet: a (merge|rebase) is in progress in it; it tries again at the next step, or run `git merge --autostash main`\.",
        );
        assert_match(&alice.last(), r"Now: `def h0\(x, scale\)`[\s\S]*Your calls that still use the old version: pkg/m10\.py:\d+");
        let n = alice.len();
        alice.read("README.md");
        assert_eq!(alice.len(), n, "told once, not at every step");
        if at.is_dir() {
            fs::remove_dir_all(&at).unwrap();
        } else {
            fs::remove_file(&at).unwrap();
        }
        alice.read("README.md");
        assert_match(&alice.last(), "mascc merged main into this workspace, as announced");
    }
}

// TS: 'the refresh is a refresh point: after adapting, the work lands without a stale read; its origin is mascc'
#[test]
fn auto_the_refresh_is_a_refresh_point_after_adapting_the_work_lands_its_origin_is_mascc() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = alice_uses_h0(&sb);
    bob_lands_scale(&sb);
    alice.read("README.md");
    assert_match(&alice.last(), "still use the old version");
    // alice adapts its call, without reading h0.py again: the merge counts as having seen main's version.
    alice.edit("pkg/m10.py", "return h0.h0(x) * 2", "return h0.h0(x, 1) * 2");
    alice.commit("feat");
    let res = land_as(&sb, sb.wt("a"), None);
    assert_eq!(res.result, land::LANDED, "{}", serde_json::to_string_pretty(&res.raw).unwrap());
    // The refresh is recorded with its origin, and the calls after it ran at the HEAD it made.
    let txn = sb.sql("SELECT id FROM txn_workspace WHERE locator = ? ORDER BY id DESC LIMIT 1", &[json!(sb.wt("a").s())])[0]["id"].clone();
    let refreshes = sb.sql(
        "SELECT json_extract(detail_json, '$.head') AS head, json_extract(detail_json, '$.origin') AS origin FROM txn_event WHERE txn_id = ? AND kind = 'refresh'",
        std::slice::from_ref(&txn),
    );
    assert_eq!(field(&refreshes, "origin"), vec![json!("mascc")]);
    let n = sb.sql("SELECT COUNT(*) AS n FROM call WHERE txn_id = ? AND head_commit = ?", &[txn, refreshes[0]["head"].clone()]);
    assert!(n[0]["n"].as_i64().unwrap() > 0, "calls at the merged HEAD");
}

// TS: 'a peek dependency resolves through a refresh: code built on the warning\'s version lands'
#[test]
fn auto_a_peek_dependency_resolves_through_a_refresh_code_built_on_the_warnings_version_lands() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = agent(&sb, "cc-alice", sb.wt("a"));
    let bob = agent(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/h0.py");
    alice.read("pkg/m10.py");
    bob.read("pkg/h0.py");
    bob.edit("pkg/h0.py", H0, H0_SCALE);
    bob.edit("pkg/m10.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3");
    bob.edit("pkg/m11.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3");
    alice.read("pkg/m11.py");
    let now = re(r"Now: `def h0\(x, scale\)`");
    assert!(alice.notes().iter().any(|n| now.is_match(n)), "{}", alice.notes().join("\n---\n"));
    // Built on the version the warning showed (a dependency on bob's unlanded work).
    alice.edit("pkg/m11.py", "    return x + 4\n", "    return x + 4\n\n\ndef feat_11(x):\n    return h0.h0(x, 1) * 2\n");
    assert!(sb.sql("SELECT COUNT(*) AS n FROM peek_dep", &[])[0]["n"].as_i64().unwrap() > 0, "a dependency");
    bob.commit("h0: scale");
    land_as(&sb, sb.wt("b"), Some(land::LANDED));
    alice.read("README.md");
    // The refresh brought h0 in: its m11 conflicted? No: bob changed f11_0's line, alice added at the end.
    assert_match(&alice.last(), r"mascc merged main[\s\S]*already match");
    assert_match(&alice.last(), r"\[low\]");
    alice.commit("feat");
    land_as(&sb, sb.wt("a"), Some(land::LANDED));
}

// TS: 'nothing in the work uses what changed: one short line'
#[test]
fn auto_nothing_in_the_work_uses_what_changed_one_short_line() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = agent(&sb, "cc-alice", sb.wt("a"));
    alice.read("pkg/m10.py");
    alice.edit("pkg/m10.py", "return x + 4", "return x + 5");
    let bob = agent(&sb, "cc-bob", sb.wt("b"));
    bob.edit("pkg/m10.py", "h0.h0(x) + 3", "h0.h0(x) + 30");
    bob.commit("m10");
    land_as(&sb, sb.wt("b"), Some(land::LANDED));
    alice.read("README.md");
    let text = alice.last();
    assert_eq!(
        text,
        "[mascc] 1 warning about parallel work in this repository:\n- [low] mascc merged main into this workspace (your uncommitted changes are kept). It brings agent cc-bob's change to pkg/m10.py. Read pkg/m10.py again before you edit it. Nothing you wrote depends on what it changed."
    );
    assert_match(&read_wt(&sb, "pkg/m10.py"), r"h0\.h0\(x\) \+ 30[\s\S]*return x \+ 5");
}

// TS: 'advise and off behave as before: no refresh; the landed warning advises a merge (advise) or only says what landed (off)'
#[test]
fn auto_advise_and_off_behave_as_before_no_refresh_the_landed_warning_advises_or_only_says_what_landed() {
    for mode in ["advise", "off"] {
        let sb = h_sandbox();
        sync_policy(&sb, Some(mode), json!({}));
        let alice = agent(&sb, "cc-alice", sb.wt("a"));
        let bob = agent(&sb, "cc-bob", sb.wt("b"));
        alice.read("pkg/h0.py");
        alice.edit("pkg/m10.py", "    return x + 4\n", "    return x + 4\n\n\ndef feat_10(x):\n    return h0.h0(x) * 2\n");
        bob.read("pkg/h0.py");
        bob.edit("pkg/h0.py", H0, H0_SCALE);
        bob.edit("pkg/m11.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3"); // the calls on main (else breaks_callers stops his landing)
        bob.edit("pkg/m10.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3");
        alice.read("README.md"); // the live warning about bob's uncommitted change
        assert!(alice.notes().iter().any(|n| n.contains("uncommitted")));
        let before = head(sb.wt("a"));
        bob.commit("h0: scale");
        land_as(&sb, sb.wt("b"), Some(land::LANDED));
        assert_ne!(sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main).code, 2); // what the post-merge git hook runs
        alice.read("README.md");
        assert_eq!(head(sb.wt("a")), before, "not refreshed");
        assert_eq!(events(&sb, "refresh").len() + events(&sb, "refresh_skip").len(), 0);
        let notes = alice.notes();
        let landed = notes
            .iter()
            .find(|n| n.contains("main now has agent cc-bob's change to h0"))
            .unwrap_or_else(|| panic!("{}", notes.join("\n---\n")));
        if mode == "advise" {
            assert_match(landed, "git merge --autostash main");
        } else {
            assert_no_match(landed, "git merge|into your workspace");
        }
    }
}

// TS: 'auto: the landed warning of the git hook is left to the refresh (no advice to merge first)'
#[test]
fn auto_the_landed_warning_of_the_git_hook_is_left_to_the_refresh_no_advice_to_merge_first() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = agent(&sb, "cc-alice", sb.wt("a"));
    let bob = agent(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/h0.py");
    alice.edit("pkg/m10.py", "    return x + 4\n", "    return x + 4\n\n\ndef feat_10(x):\n    return h0.h0(x) * 2\n");
    bob.read("pkg/h0.py");
    bob.edit("pkg/h0.py", H0, H0_SCALE);
    bob.edit("pkg/m11.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3"); // the calls on main (else breaks_callers stops his landing)
    bob.edit("pkg/m10.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3");
    alice.read("README.md");
    bob.commit("h0: scale");
    land_as(&sb, sb.wt("b"), Some(land::LANDED));
    assert_ne!(sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main).code, 2);
    alice.read("README.md");
    assert!(!alice.notes().iter().any(|n| n.contains("git merge --autostash")), "{}", alice.notes().join("\n---\n"));
    assert_match(&alice.last(), r"mascc merged main[\s\S]*still use the old version");
}

// A landing's warning held for the sync (it announces the merge: "mascc will bring main into your workspace at the next
// step, or run `git merge --autostash main`") can be queued while the sync runs: `mascc check --warn` read alice's
// workspace before the merge, and queues what it found once the merge is made, after the sync looked at the queue. The
// answer that says mascc merged main does not carry it (MASCC_TEST_SYNC_PAUSE_AT: the check pauses before it queues,
// the hook before it delivers; the test lets the check go on in between). The next step answers it: never delivered.
#[test]
fn auto_a_landed_warning_queued_while_the_sync_runs_is_not_delivered_with_the_syncs_message() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = agent(&sb, "cc-alice", sb.wt("a"));
    let bob = agent(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/h0.py");
    alice.edit("pkg/m10.py", "    return x + 4\n", "    return x + 4\n\n\ndef feat_10(x):\n    return h0.h0(x) * 2\n");
    bob.read("pkg/h0.py");
    bob.edit("pkg/h0.py", H0, H0_SCALE);
    bob.edit("pkg/m11.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3");
    bob.edit("pkg/m10.py", "h0.h0(x) + 3", "h0.h0(x, 1) + 3");
    alice.read("README.md");
    assert!(alice.notes().iter().any(|n| n.contains("h0")), "alice was warned of bob's change: {}", alice.notes().join("\n---\n"));
    bob.commit("h0: scale");
    land_as(&sb, sb.wt("b"), Some(land::LANDED));
    let git_dir = |wt: &Path| PathBuf::from(git(wt, &["rev-parse", "--absolute-git-dir"]));
    let (check_paused, sync_paused) = (git_dir(&sb.main).join("mascc-test-sync-paused"), git_dir(&sb.wt("a")).join("mascc-test-sync-paused"));
    let wait_for = |f: &Path, what: &str| {
        let t0 = Instant::now();
        while !f.exists() {
            assert!(t0.elapsed().as_secs() < 30, "{what} never paused");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    // The check: its reports are made against alice's workspace before the merge.
    let check_argv = argv![&sb.bin, cmd::CHECK, "--all", "--warn"];
    let check_env = sb.process_env(&[(env::TEST_SYNC_PAUSE_MS, "20000"), (env::TEST_SYNC_PAUSE_AT, "notify")]);
    let main = sb.main.clone();
    // Alice's next call; its hook merges main, then waits before it delivers.
    let file = sb.wt("a").join("README.md");
    let mut p = json!({"session_id": "cc-alice", "transcript_path": sb.home.join(".claude/projects/conformance/cc-alice.jsonl").s(), "cwd": sb.wt("a").s(),
        "permission_mode": "default", "prompt_id": "prompt-cc-alice", "tool_name": "Read", "tool_input": {"file_path": file.s()}, "tool_use_id": "toolu_sync_race"});
    let hook_argv = argv![&sb.bin, cmd::HOOK, "--agent", AgentKind::ClaudeCode.as_str()];
    let hook_env = sb.process_env(&[(env::HOOK_MARKER, "1"), (env::TEST_SYNC_PAUSE_MS, "20000"), (env::TEST_SYNC_PAUSE_AT, "delivery"), (env::SYNC_BUDGET_MS, "25000")]);
    p["hook_event_name"] = json!("PreToolUse");
    assert_eq!(process::spawn(&hook_argv, &sb.wt("a"), Some(&to_json(&p)), Some(&hook_env)).code, 0);
    p["hook_event_name"] = json!("PostToolUse");
    p["tool_response"] = json!({"type": "text", "file": {"filePath": file.s(), "content": fs::read_to_string(&file).unwrap()}});
    let wt_a = sb.wt("a");
    let post = std::thread::scope(|s| {
        let check = s.spawn(|| process::spawn(&check_argv, &main, None, Some(&check_env)));
        wait_for(&check_paused, "the check");
        let post = s.spawn(|| process::spawn(&hook_argv, &wt_a, Some(&to_json(&p)), Some(&hook_env)));
        wait_for(&sync_paused, "the hook");
        assert!(is_ancestor(sb.wt("a"), "main", "HEAD"), "the sync merged main before the delivery");
        fs::remove_file(&check_paused).unwrap();
        let c = check.join().unwrap();
        assert_ne!(c.code, 2, "{}", c.stderr);
        let held = sb.sql("SELECT message FROM notification WHERE recipient_session = 'cc-alice' AND dedupe_key LIKE 'landed:%' AND delivered_at IS NULL", &[]);
        assert_eq!(held.len(), 1, "the check queued the landing's warning while the sync ran: {held:?}");
        assert_match(held[0]["message"].as_str().unwrap(), r"mascc will bring main into your workspace at the next step, or run `git merge --autostash main`");
        fs::remove_file(&sync_paused).unwrap();
        post.join().unwrap()
    });
    assert_eq!(post.code, 0, "{}", post.stderr);
    assert_match(&post.stdout, r"mascc merged main into this workspace");
    assert_no_match(&post.stdout, "git merge --autostash");
    // The next step: the warning is answered by the merge, never shown.
    let next = next_call(&alice);
    assert_no_match(&next, "git merge --autostash|will bring main");
    let n = sb.sql("SELECT json_extract(detail_json, '$.superseded') AS s FROM notification WHERE recipient_session = 'cc-alice' AND dedupe_key LIKE 'landed:%'", &[]);
    assert_eq!(n.len(), 1);
    assert_eq!(n[0]["s"], json!("merged"), "{n:?}");
}

// TS: 'a shared checkout and the main checkout are never refreshed'
#[test]
fn auto_a_shared_checkout_and_the_main_checkout_are_never_refreshed() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = alice_uses_h0(&sb);
    let carol = agent(&sb, "cc-carol", sb.wt("a")); // a second session in alice's workspace
    carol.read("README.md");
    let main_agent = agent(&sb, "cc-dave", sb.main.clone());
    main_agent.read("pkg/h0.py");
    let before = head(sb.wt("a"));
    bob_lands_scale(&sb);
    alice.read("README.md");
    carol.read("README.md");
    assert_eq!(head(sb.wt("a")), before, "shared: not refreshed");
    assert!(!alice.notes().iter().chain(carol.notes().iter()).any(|n| n.contains("mascc merged")));
    main_agent.read("README.md");
    assert!(!main_agent.notes().iter().any(|n| n.contains("mascc merged")));
    assert_eq!(events(&sb, "refresh").len(), 0);
}

// TS: 'the hook stays within its time budget while refreshing'
// With mascc's own sync budget (3000 ms; the hook's own limit, MASCC_HOOK_SPENT_MS, is merge.rs's), and a merge that would never end: git's
// clean filter of alice's uncommitted file waits until the test lets it go. The hook gives up at its budget, says
// why, and touches nothing. Load can only make the hook slower, so only its upper bound (the harness's timeout) and
// the budget it waited (a lower bound) are checked, never how fast a merge is.
#[test]
fn auto_the_hook_stays_within_its_time_budget_while_refreshing() {
    let sb = h_sandbox();
    sb.unset_env(env::SYNC_BUDGET_MS); // mascc's default (3000 ms), not the sandbox's generous one
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = alice_uses_h0(&sb);
    bob_lands_scale(&sb);
    let go = sb.base.join("filter-go");
    let filter = sb.base.join("paused-filter.sh");
    // At most 120 s, so that a hook that ignored its budget fails the test instead of hanging it.
    fs::write(&filter, format!("#!/bin/sh\nexec 2>/dev/null\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 2400 ]; do sleep 0.05; i=$((i+1)); done\ncat\n", go.s())).unwrap();
    fs::set_permissions(&filter, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // In alice's repository (a worktree's is the main checkout's; a clone has its own).
    let common = PathBuf::from(git(sb.wt("a"), &["rev-parse", "--path-format=absolute", "--git-common-dir"]));
    fs::create_dir_all(common.join("info")).unwrap();
    fs::write(common.join("info/attributes"), "pkg/m10.py filter=paused\n").unwrap();
    git(sb.wt("a"), &["config", "filter.paused.clean", filter.s()]);
    let before = head(sb.wt("a"));
    let r = alice.read("README.md");
    fs::write(&go, "").unwrap();
    let post = r.post.expect("a PostToolUse");
    println!("the hook that synced ran {} ms; {}", post.ms, to_json(&json!(events(&sb, "refresh_skip"))));
    assert_eq!(head(sb.wt("a")), before, "not merged");
    assert_eq!(field(&events(&sb, "refresh_skip"), "reason"), vec![json!("budget")]);
    assert!(events(&sb, "refresh").is_empty());
    assert_match(&alice.notes().join("\n"), "could(n't| not) .*time");
    // It waited its budget (3000 ms from the sync's start, so the hook ran at least that long) …
    assert!(post.ms >= 3000, "the hook gave up after {} ms, before its budget", post.ms);
    // … and gave up within the harness's timeout (10 s), which a merge that never ends would pass.
    assert!(post.ms < 10_000, "the hook took {} ms", post.ms);
}

// ---------------------------------------------------------------- Claude Code's own event shapes

/// Claude Code's own event shapes (2.1.323): several calls in one assistant message run as a batch (PreToolUse for
/// each, PostToolUse as each ends, then one PostToolBatch with every call of the batch); a failed call ends with
/// PostToolUseFailure; a call the permission settings don't allow in `claude -p` gets PreToolUse and PermissionRequest
/// (no tool_use_id), then nothing: no PostToolUse, PostToolUseFailure or PermissionDenied.
struct Raw<'a> {
    sb: &'a Sandbox,
    session: String,
    wt: PathBuf,
    batches: bool,
    notes: RefCell<Vec<String>>,
    seq: Cell<u32>,
}

struct Call {
    id: String,
    tool: String,
    input: Value,
    response: Option<Value>,
}

fn claude_agent<'a>(sb: &'a Sandbox, session: &str, wt: PathBuf, batches: bool) -> Raw<'a> {
    Raw { sb, session: session.into(), wt, batches, notes: RefCell::default(), seq: Cell::new(0) }
}

impl Raw<'_> {
    fn send(&self, p: Value) -> String {
        let mut o = Map::new();
        o.insert("session_id".into(), json!(self.session));
        o.insert("cwd".into(), json!(self.wt.s()));
        let transcript = self.sb.home.join(".claude").join("projects").join("conformance").join(format!("{}.jsonl", self.session));
        o.insert("transcript_path".into(), json!(transcript.s()));
        o.insert("permission_mode".into(), json!("acceptEdits"));
        if let Value::Object(x) = p {
            o.extend(x);
        }
        let c = self.sb.hook(&Value::Object(o)).context;
        if !c.is_empty() {
            self.notes.borrow_mut().push(c.clone());
        }
        c
    }

    fn notes(&self) -> Vec<String> {
        self.notes.borrow().clone()
    }

    fn pre(&self, tool: &str, input: Value) -> Call {
        self.seq.set(self.seq.get() + 1);
        let c = Call { id: format!("toolu_{}_{}", self.session, self.seq.get()), tool: tool.into(), input, response: None };
        self.send(json!({"hook_event_name": "PreToolUse", "tool_name": c.tool, "tool_input": c.input, "tool_use_id": c.id}));
        c
    }

    fn post(&self, c: &mut Call, response: Value) -> String {
        c.response = Some(response.clone());
        self.send(json!({"hook_event_name": "PostToolUse", "tool_name": c.tool, "tool_input": c.input, "tool_use_id": c.id,
                         "tool_response": response, "duration_ms": 3}))
    }

    fn fail(&self, c: &Call, error: &str) -> String {
        self.send(json!({"hook_event_name": "PostToolUseFailure", "tool_name": c.tool, "tool_input": c.input, "tool_use_id": c.id, "error": error}))
    }

    /// The permission settings don't allow it: Claude Code asks the hooks, then denies it (no prompt in `-p`).
    fn permission_request(&self, c: &Call) -> String {
        self.send(json!({"hook_event_name": "PermissionRequest", "tool_name": c.tool, "tool_input": c.input, "permission_suggestions": []}))
    }

    /// The end of a batch (before the next model request); without `batches`, settings from before PostToolBatch.
    fn batch(&self, calls: &[&Call]) -> String {
        if !self.batches {
            return String::new();
        }
        let list: Vec<Value> = calls
            .iter()
            .map(|c| {
                let mut o = json!({"tool_name": c.tool, "tool_input": c.input, "tool_use_id": c.id});
                if let Some(r) = &c.response {
                    o["tool_response"] = r.clone();
                }
                o
            })
            .collect();
        self.send(json!({"hook_event_name": "PostToolBatch", "tool_calls": list}))
    }

    fn read_start(&self, rel: &str) -> Call {
        self.pre("Read", json!({"file_path": self.wt.join(rel).s()}))
    }

    fn read_end(&self, c: &mut Call) -> String {
        let file = PathBuf::from(c.input["file_path"].as_str().unwrap());
        let content = fs::read_to_string(&file).unwrap();
        let n = content.split('\n').count() - 1;
        let resp = json!({"type": "text", "file": {"filePath": file.s(), "content": content, "startLine": 1, "numLines": n, "totalLines": n}});
        self.post(c, resp)
    }

    /// One Read, alone in its message.
    fn read(&self, rel: &str) -> String {
        let mut c = self.read_start(rel);
        let out = self.read_end(&mut c);
        out + &self.batch(&[&c])
    }

    fn edit(&self, rel: &str, from: &str, to: &str) -> String {
        let file = self.wt.join(rel);
        let before = fs::read_to_string(&file).unwrap();
        assert!(before.contains(from), "{rel} has {}", to_json(&json!(from)));
        let mut c = self.pre("Edit", json!({"file_path": file.s(), "old_string": from, "new_string": to}));
        fs::write(&file, before.replacen(from, to, 1)).unwrap();
        let out = self.post(&mut c, json!({"filePath": file.s(), "oldString": from, "newString": to}));
        out + &self.batch(&[&c])
    }
}

/// What the Claude agents of the 2026-11-13 benchmark did (`warn+sync`): parallel
/// reads, a shell command its --allowedTools don't allow (denied: no Post event at all), a failed read.
fn claude_session(sb: &Sandbox, batches: bool) -> Raw<'_> {
    let alice = claude_agent(sb, "cc-alice", sb.wt("a"), batches);
    let mut r1 = alice.read_start("pkg/h0.py");
    let mut r2 = alice.read_start("pkg/m10.py");
    alice.read_end(&mut r1);
    alice.read_end(&mut r2);
    alice.batch(&[&r1, &r2]);
    alice.edit("pkg/m10.py", "    return x + 4\n", "    return x + 4\n\n\ndef feat_10(x):\n    return h0.h0(x) * 2\n");
    let denied = alice.pre("Bash", json!({"command": "find . -name \"*.py\" | wc -l", "description": "Count Python files"}));
    alice.permission_request(&denied);
    alice.batch(&[&denied]);
    let missing = alice.pre("Read", json!({"file_path": sb.wt("a").join("pkg/nope.py").s()}));
    alice.fail(&missing, "File does not exist.");
    alice.batch(&[&missing]);
    alice
}

// ---------------------------------------------------------------- conformance: automation.sync auto with Claude Code's call patterns

// TS: 'parallel calls, a denied call and a failed call: the next call refreshes'
#[test]
fn call_patterns_parallel_calls_a_denied_call_and_a_failed_call_the_next_call_refreshes() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = claude_session(&sb, true);
    let before = head(sb.wt("a"));
    bob_lands_scale(&sb);
    alice.read("README.md");
    assert_ne!(head(sb.wt("a")), before, "refreshed; skips: {}", to_json(&json!(events(&sb, "refresh_skip"))));
    assert_match(
        &alice.notes().join("\n"),
        r"mascc merged main into this workspace[\s\S]*Your calls that still use the old version: pkg/m10\.py:\d+",
    );
    assert_eq!(field(&events(&sb, "refresh_skip"), "reason"), Vec::<Value>::new());
}

// ---------------------------------------------------------------- conformance: automation.sync auto: a refresh that waits, with Claude Code and Codex

// TS: 'a parallel call that is really running delays the refresh; the agent is told at once, and then that it happened'
#[test]
fn waits_a_parallel_call_that_is_really_running_delays_the_refresh_the_agent_is_told_at_once_and_then_that_it_happened() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = claude_agent(&sb, "cc-alice", sb.wt("a"), false); // settings from before PostToolBatch: refreshed at PostToolUse
    alice.read("pkg/h0.py");
    alice.read("pkg/m10.py");
    alice.edit("pkg/m10.py", "    return x + 4\n", "    return x + 4\n\n\ndef feat_10(x):\n    return h0.h0(x) * 2\n");
    let before = head(sb.wt("a"));
    bob_lands_scale(&sb);
    // One message, two calls: a Read, and the tests (still running when the Read ends).
    let mut read = alice.read_start("README.md");
    let mut tests = alice.pre("Bash", json!({"command": "python3 -m pytest -q", "description": "Run the tests"}));
    let first = alice.read_end(&mut read);
    assert_eq!(head(sb.wt("a")), before, "not under the running tests");
    let skips: Vec<Value> =
        events(&sb, "refresh_skip").iter().map(|e| json!([e["reason"], e["detail"], e["busy"]])).collect();
    assert_eq!(skips, vec![json!(["in_progress_op", "another tool call is running in this workspace", "Bash"])]);
    assert_match(
        &first,
        r"main now has agent cc-bob's change to pkg/h0\.py, pkg/m10\.py\. mascc couldn't merge main into your workspace yet: a Bash call is still running in it; it tries again at the next step, or run `git merge --autostash main`\.",
    );
    assert_match(
        &first,
        r"h0 \(pkg/h0\.py\): changed the signature of h0[\s\S]*Now: `def h0\(x, scale\)`[\s\S]*Your calls that still use the old version: pkg/m10\.py:\d+",
    );
    // The tests end: nothing runs any more, mascc merges, and says only that, and what is still to adapt.
    let second = alice.post(&mut tests, json!({"stdout": "3 passed", "stderr": "", "interrupted": false}));
    assert_ne!(head(sb.wt("a")), before);
    assert_match(
        &second,
        r"(?m)mascc merged main into this workspace, as announced \(your uncommitted changes are kept\)\. Read pkg/(h0|m10)\.py, pkg/(h0|m10)\.py again before you edit them\. Your code still uses the old version; update it:\n {2}h0 \(pkg/h0\.py\): your calls that still use the old version: pkg/m10\.py:\d+$",
    );
    assert_no_match(&second, "Now:|It brings");
    // Once adapted, nothing more.
    alice.edit("pkg/m10.py", "return h0.h0(x) * 2", "return h0.h0(x, 1) * 2");
    assert_eq!(events(&sb, "refresh").len(), 1);
    assert_eq!(events(&sb, "refresh")[0]["told"], json!(true));
}

// TS: 'a Claude Code session with PostToolBatch is refreshed when its batch is over, not between its calls'
#[test]
fn waits_a_claude_code_session_with_post_tool_batch_is_refreshed_when_its_batch_is_over_not_between_its_calls() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = claude_session(&sb, true);
    let before = head(sb.wt("a"));
    bob_lands_scale(&sb);
    assert_ne!(sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main).code, 2); // the post-merge git hook: advice, held for the refresh
    let mut read = alice.read_start("README.md");
    let mut other = alice.read_start("pkg/other.py");
    let outs = [alice.read_end(&mut read), alice.read_end(&mut other)];
    assert_eq!(head(sb.wt("a")), before, "nothing changes between the calls of one message");
    let advice = re("git merge|mascc merged|couldn't merge");
    let shown: Vec<&String> = outs.iter().filter(|o| advice.is_match(o)).collect();
    assert!(shown.is_empty(), "the advice waits for the refresh: {shown:?}");
    let end = alice.batch(&[&read, &other]);
    assert_ne!(head(sb.wt("a")), before);
    assert_match(
        &end,
        r"mascc merged main into this workspace \(your uncommitted changes are kept\)\. It brings agent cc-bob's change[\s\S]*Now: `def h0\(x, scale\)`",
    );
    assert!(!alice.notes().iter().any(|n| n.contains("git merge --autostash")), "{}", alice.notes().join("\n---\n"));
    assert_eq!(field(&events(&sb, "refresh_skip"), "reason"), Vec::<Value>::new());
}

// TS: 'Codex (one call at a time) is unchanged: refreshed at the next PostToolUse, one warning, no advice to merge first'
#[test]
fn waits_codex_one_call_at_a_time_is_unchanged_refreshed_at_the_next_post_tool_use_no_advice_to_merge_first() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = alice_uses_h0_as(codex_agent(&sb, "cx-alice", sb.wt("a")));
    let before = head(sb.wt("a"));
    bob_lands_scale(&sb);
    assert_ne!(sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main).code, 2);
    let x = alice.read("README.md");
    assert_ne!(head(sb.wt("a")), before);
    assert_no_match(&x.pre.stdout, "git merge|main now has");
    assert_match(
        &alice.last(),
        r"mascc merged main into this workspace \(your uncommitted changes are kept\)\. It brings agent cc-bob's change[\s\S]*Your calls that still use the old version",
    );
    let bad = re("git merge --autostash|as announced");
    assert!(!alice.notes().iter().any(|n| bad.is_match(n)), "{}", alice.notes().join("\n---\n"));
    assert_eq!(field(&events(&sb, "refresh_skip"), "reason"), Vec::<Value>::new());
}

// The clock (MASCC_NOW per event, spec/gaps.md U20): a short tool's call whose PostToolUse never came stops holding a
// sync back 30 s after its PreToolUse (was test/refresh.test.ts, which moved the call's time back in the store).

// TS: 'without PostToolBatch: a turn\'s end closes a denied call; a short tool lost for more than 30 s does not block'
#[test]
fn clock_without_post_tool_batch_a_turns_end_closes_a_denied_call_a_short_tool_lost_for_more_than_30_s_does_not_block() {
    let sb = h_sandbox();
    let t0: u64 = 1_793_610_000_000; // Date.UTC(2026, 10, 2, 9, 0, 0)
    let at = |t: u64| sb.set_env(env::NOW, t.to_string());
    sync_policy(&sb, Some("auto"), json!({}));
    at(t0);
    let alice = claude_session(&sb, false);
    let transcript = sb.home.join(".claude").join("projects").join("conformance").join("cc-alice.jsonl");
    sb.hook(&json!({"session_id": "cc-alice", "cwd": sb.wt("a").s(), "transcript_path": transcript.s(), "hook_event_name": "Stop", "stop_hook_active": false}));
    let st = sb.sql("SELECT c.status FROM call c JOIN workspace w ON w.id = c.workspace_id WHERE w.locator = ? AND c.tool_name = 'Bash'", &[json!(sb.wt("a").s())]);
    assert_eq!(field(&st, "status"), vec![json!("abandoned")], "the turn's end closed the denied call");
    // A Read whose Post never came (a hook killed).
    alice.read_start("pkg/m11.py");
    let before = head(sb.wt("a"));
    // 10 s later the Read may still be running: no merge under it.
    at(t0 + 10_000);
    bob_lands_scale(&sb);
    alice.read("README.md");
    assert_eq!(head(sb.wt("a")), before, "a Read pending for 10 s holds the sync back");
    let skips: Vec<Value> = events(&sb, "refresh_skip").iter().map(|e| json!([e["reason"], e["busy"]])).collect();
    assert_eq!(skips, vec![json!(["in_progress_op", "Read"])]);
    // A minute after it started, it was lost.
    at(t0 + 60_000);
    alice.read("README.md");
    assert_ne!(head(sb.wt("a")), before, "{}", to_json(&json!(events(&sb, "refresh_skip"))));
    assert_match(&alice.notes().join("\n"), r"mascc merged main into this workspace[\s\S]*\(your uncommitted changes are kept\)");
}

// ---- the sync's merge step (bringIn) and its time budget, through hook events (was test/refresh.test.ts) ----

/// alice's workspace with every kind of local state: an uncommitted change to a file main also changes, a staged file,
/// an untracked one.
fn local_state(sb: &Sandbox, staged: bool) -> Agent<'_> {
    let alice = agent(sb, "cc-alice", sb.wt("a"));
    alice.read("pkg/h0.py");
    alice.read("pkg/m10.py");
    alice.edit("pkg/m10.py", "return x + 4", "return x + 5");
    let a = sb.wt("a");
    fs::write(a.join("notes.txt"), "untracked\n").unwrap();
    if staged {
        fs::write(a.join("README.md"), "# demo\nstaged\n").unwrap();
        git(&a, &["add", "README.md"]);
    }
    alice
}

/// Everything a sync may touch in a workspace.
fn wt_state(wt: &Path) -> (String, BTreeMap<String, String>, String, String) {
    (head(wt), snapshot(wt), status(wt), git(wt, &["diff", "--cached"]))
}

fn merge_step_fault(step: &str) {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = local_state(&sb, true);
    bob_lands_scale(&sb);
    let before = wt_state(&sb.wt("a"));
    sb.set_env(env::TEST_FAIL_AT, step);
    let said = next_call(&alice);
    sb.unset_env(env::TEST_FAIL_AT);
    assert_eq!(wt_state(&sb.wt("a")), before, "files, HEAD, index and untracked files as they were");
    let git_dir = git(sb.wt("a"), &["rev-parse", "--absolute-git-dir"]);
    assert!(!Path::new(&git_dir).join("mascc-refresh.lock").exists(), "the sync lock is gone");
    let skip = events(&sb, "refresh_skip").last().cloned().unwrap();
    assert_eq!(skip["reason"], "failed", "{}", to_json(&skip));
    let detail = match &skip["detail"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    assert_match(&detail, &format!("^test failure after the {step} update; the workspace was restored$"));
    assert_eq!(events(&sb, "refresh").len(), 0);
    assert_match(&said, "git merge --autostash main");
    assert_eq!(sb.errors_log(), None);
    // Without the fault, the next landing is merged into the same (restored) state.
    let bob = agent(&sb, "cc-bob", sb.wt("b"));
    bob.edit("pkg/h0.py", "return (x + 7) * scale", "return (x + 8) * scale");
    bob.commit("h0: comment");
    land_as(&sb, sb.wt("b"), Some(land::LANDED));
    assert_match(&next_call(&alice), "mascc merged main");
    assert_match(&read_wt(&sb, "pkg/m10.py"), r"h0\.h0\(x, 1\) \+ 3[\s\S]*return x \+ 5");
    assert_eq!(status(sb.wt("a")), "M  README.md\n M pkg/m10.py\n?? notes.txt");
}

// TS: `a git failure right after the ${step} step (${ENV.testFailAt}) restores the workspace exactly; a later landing is merged` (files)
#[test]
fn merge_step_a_git_failure_right_after_the_files_step_restores_the_workspace_exactly_a_later_landing_is_merged() {
    merge_step_fault("files");
}

// TS: `a git failure right after the ${step} step (${ENV.testFailAt}) restores the workspace exactly; a later landing is merged` (ref)
#[test]
fn merge_step_a_git_failure_right_after_the_ref_step_restores_the_workspace_exactly_a_later_landing_is_merged() {
    merge_step_fault("ref");
}

// TS: `a git failure right after the ${step} step (${ENV.testFailAt}) restores the workspace exactly; a later landing is merged` (index)
#[test]
fn merge_step_a_git_failure_right_after_the_index_step_restores_the_workspace_exactly_a_later_landing_is_merged() {
    merge_step_fault("index");
}

// TS: 'out of time (MASCC_SYNC_BUDGET_MS=0): nothing is touched; the third skip still advises the agent, and the hook logs no error'
#[test]
fn merge_step_out_of_time_nothing_is_touched_the_third_skip_still_advises_the_agent_and_the_hook_logs_no_error() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = local_state(&sb, true);
    bob_lands_scale(&sb);
    let before = wt_state(&sb.wt("a"));
    // A budget of 0: the first step is out of time every time, before the landed works are known.
    sb.set_env(env::SYNC_BUDGET_MS, "0");
    let said = [next_call(&alice), next_call(&alice), next_call(&alice)].join("\n");
    sb.unset_env(env::SYNC_BUDGET_MS);
    assert_eq!(wt_state(&sb.wt("a")), before, "not merged, nothing touched");
    let skips: Vec<Value> = events(&sb, "refresh_skip").iter().map(|e| json!([e["reason"], e["budgetSkips"]])).collect();
    assert_eq!(skips, vec![json!(["budget", 1]), json!(["budget", 2]), json!(["budget", 3])]);
    assert_match(&said, "could(n't| not) .*time budget");
    assert_eq!(sb.errors_log(), None, "the hook logged no error");
}

// TS: 'the workspace already has the landing (the agent merged it): no_change, nothing touched'
#[test]
fn merge_step_the_workspace_already_has_the_landing_the_agent_merged_it_no_change_nothing_touched() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = local_state(&sb, false);
    bob_lands_scale(&sb);
    // The agent merges main itself, between two tool calls.
    git(sb.wt("a"), &["merge", "-q", "--no-ff", "--no-edit", "--autostash", "main"]);
    let before = wt_state(&sb.wt("a"));
    let said = next_call(&alice);
    assert_eq!(wt_state(&sb.wt("a")), before);
    let by_mascc = || events(&sb, "refresh").into_iter().filter(|e| e["origin"] == "mascc").count();
    assert_eq!(by_mascc(), 0);
    assert_eq!(events(&sb, "refresh_skip").last().map(|e| e["reason"].clone()), Some(json!("no_change")));
    assert_no_match(&said, "mascc merged|git merge --autostash");
    // And after a sync, the same tip again changes nothing.
    let bob = agent(&sb, "cc-bob", sb.wt("b"));
    bob.edit("pkg/h0.py", "return (x + 7) * scale", "return (x + 8) * scale");
    bob.commit("h0: comment");
    land_as(&sb, sb.wt("b"), Some(land::LANDED));
    assert_match(&next_call(&alice), "mascc merged main");
    let merged = wt_state(&sb.wt("a"));
    assert_eq!(next_call(&alice), "");
    assert_eq!(wt_state(&sb.wt("a")), merged);
    assert_eq!(by_mascc(), 1, "{}", to_json(&json!(events(&sb, "refresh"))));
}

// TS: 'an uncommitted edit of the same size, made in the same second as the checkout, is never taken for unchanged'
#[test]
fn merge_step_an_uncommitted_edit_of_the_same_size_made_in_the_same_second_as_the_checkout_is_never_taken_for_unchanged() {
    // The sync's scratch index is a copy of the workspace's: without the index's own time on it, git's racy-clean check
    // failed, `git add -A` saw no change, and the sync overwrote the edit (found under load: 1 run in 15).
    for i in 0..5 {
        let sb = Sandbox::with(RepoOptions::new().files(&[("src/app.py", "RATE = 3\n")]).workspaces(&["b"]));
        sync_policy(&sb, Some("auto"), json!({}));
        let init = head(&sb.main);
        let bob = agent(&sb, "cc-bob", sb.wt("b"));
        bob.edit("src/app.py", "RATE = 3", "RATE = 7");
        bob.commit("rate 7");
        land_as(&sb, sb.wt("b"), Some(land::LANDED));
        // alice's workspace is checked out from before the landing, and edited in the same second (by hand, or a tool
        // whose hooks ran before the checkout); her next call, a second later, is where the sync runs.
        sb.add_workspace_from("a", &init);
        fs::write(sb.wt("a").join("src/app.py"), "RATE = 4\n").unwrap();
        let second = now_ms() / 1000;
        while now_ms() / 1000 <= second {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        agent(&sb, "cc-alice", sb.wt("a")).read("src/app.py");
        assert_eq!(read_wt(&sb, "src/app.py"), "RATE = 4\n", "run {i}: the edit is kept");
        assert_eq!(head(sb.wt("a")), init, "run {i}: nothing merged");
        let skips = events(&sb, "refresh_skip");
        let first: Vec<Value> = field(&skips, "reason").into_iter().filter(|r| r != "not_relevant").take(1).collect();
        assert_eq!(first, vec![json!("not_clean")], "{}", to_json(&json!(skips)));
    }
}

// ---------------------------------------------------------------- conformance: a state only a race makes (seeded, spec/store.md §5.1)

// TS: 'advice to merge that was still queued when mascc merged is superseded, not shown'
#[test]
fn seeded_advice_to_merge_that_was_still_queued_when_mascc_merged_is_superseded_not_shown() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let alice = alice_uses_h0(&sb);
    bob_lands_scale(&sb);
    // As if a landed warning had been queued under advise (the policy changed since, or a race with the git hook)
    // while alice's next tool call runs: after its PreToolUse delivered what was queued, before its PostToolUse.
    let txn = sb.sql("SELECT id FROM txn_workspace WHERE locator = ? ORDER BY id DESC LIMIT 1", &[json!(sb.wt("a").s())])[0]["id"].clone();
    let a = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let readme = sb.wt("a").join("README.md");
    let x = a.call("Read", json!({"file_path": readme.s()}), || {
        sb.seed1(
            "INSERT INTO notification (recipient_session, recipient_txn, kind, severity, path, message, detail_json, dedupe_key, created_at)
          VALUES ('cc-alice', ?, 'stale_read', 'high', 'pkg/h0.py', 'OLD ADVICE: git merge --autostash main', ?, 'landed:main:test', ?)",
            vec![txn.clone(), json!(to_json(&json!({"landed": true, "commit": head(&sb.main)}))), json!(now_ms())],
        );
        json!({"type": "text", "file": {"filePath": readme.s(), "content": "# demo\n", "numLines": 1, "startLine": 1, "totalLines": 1}})
    });
    assert_match(x.post.as_ref().map(|p| p.context.as_str()).unwrap_or(""), "mascc merged main");
    assert!(!std::iter::once(&x.context).chain(alice.notes().iter()).any(|n| n.contains("OLD ADVICE")));
    assert_no_match(&next_call(&alice), "OLD ADVICE");
    let row = &sb.sql(
        "SELECT delivered_at AS at, delivered_call AS c, json_extract(detail_json, '$.superseded') AS s FROM notification WHERE dedupe_key = 'landed:main:test'",
        &[],
    )[0];
    assert_eq!(json!([!row["at"].is_null(), row["c"], row["s"]]), json!([true, null, "refresh"]));
}

// ---------------------------------------------------------------- the sync as a view of what it merged

fn blocking_of(r: &LandResult) -> Vec<String> {
    r.blocking.iter().map(|f| format!("{} {} {}", f["kind"].as_str().unwrap_or(""), f["path"].as_str().unwrap_or(""), f["message"].as_str().unwrap_or(""))).collect()
}

// Reported by the branch-coord worker (2026-11-26): an automatic sync between the agent's read and its write. The sync
// merged main's change of pkg/h0.py and told the agent its new signature (`Now: def h0(x, scale)`); the line written
// after it, in the new form, rests on that merge, as it does for the resting rule.
#[test]
fn a_line_written_after_an_automatic_sync_rests_on_what_the_sync_merged() {
    for reads in ["read-committed", "read-set", "snapshot"] {
        let sb = h_sandbox();
        sync_policy(&sb, Some("auto"), json!({"landing": {"reads": reads, "scope": "whole"}}));
        let alice = agent(&sb, "cc-alice", sb.wt("a"));
        alice.read("pkg/h0.py");
        alice.read("pkg/m10.py");
        bob_lands_scale(&sb);
        alice.read("README.md");
        assert!(alice.notes().iter().any(|n| n.contains("mascc merged main")), "{reads}: {:?}", alice.notes());
        alice.edit("pkg/m10.py", "    return x + 4\n", "    return x + 4\n\n\ndef feat_10(x):\n    return h0.h0(x, 2) * 2\n");
        alice.commit("feat_10");
        let r = land(&sb, sb.wt("a"), NO_ARGS);
        assert_eq!(r.result, land::LANDED, "{reads}: {:?}", blocking_of(&r));
    }
}

// The same order with a re-read: the agent read main's version, then an automatic sync brought an unrelated change of
// another file it had read, then it rewrote its line. The sync does not undo the re-read.
#[test]
fn an_automatic_sync_between_a_re_read_and_the_rewrite_keeps_the_re_read() {
    for reads in ["read-committed", "read-set", "snapshot"] {
        let sb = Sandbox::with(RepoOptions::new().files(&h_files()).workspaces(&["a", "b", "c"]));
        sync_policy(&sb, Some("auto"), json!({"landing": {"reads": reads, "scope": "whole"}}));
        let alice = alice_uses_h0(&sb);
        alice.read("pkg/other.py");
        bob_lands_scale(&sb);
        alice.read("README.md");
        alice.read("pkg/h0.py");
        let carol = agent(&sb, "cc-carol", sb.wt("c"));
        carol.edit("pkg/other.py", "def other(x):", "def other(x, y):");
        carol.commit("other: y");
        land_as(&sb, sb.wt("c"), Some(land::LANDED));
        let n = alice.len();
        alice.read("README.md");
        assert!(alice.notes()[n..].iter().any(|t| t.contains("mascc merged main")), "{reads}: {:?}", &alice.notes()[n..]);
        alice.edit("pkg/m10.py", "return h0.h0(x) * 2", "return h0.h0(x, 2) * 2");
        alice.commit("feat_10");
        let r = land(&sb, sb.wt("a"), NO_ARGS);
        assert_eq!(r.result, land::LANDED, "{reads}: {:?}", blocking_of(&r));
    }
}

/// A little more than mascc's bound for a quiet session of the same owner (mascc-stig-store `SAME_OWNER_QUIET_MS`, 2 s).
const QUIET: std::time::Duration = std::time::Duration::from_millis(2200);

// A session of the same owner whose turn ended without a word (the Codex SDK runs no hooks, so
// no Stop) held back the sync of that owner's other session for two hours ("a checkout shared with another session").
#[test]
fn auto_a_quiet_session_of_the_same_owner_does_not_hold_the_sync_back_one_with_a_call_in_flight_does() {
    let sb = h_sandbox();
    sync_policy(&sb, Some("auto"), json!({}));
    let a = sb.wt("a");
    // alice's first chat works and never ends its turn; her second chat works in the same worktree.
    let first = ClaudeAgent::new(&sb, "alice-codex-thread", &a).env("MASCC_OWNER", "alice u1");
    first.read("pkg/h0.py");
    first.read("pkg/m10.py");
    first.edit("pkg/m10.py", "    return x + 4\n", "    return x + 4\n\n\ndef feat_10(x):\n    return h0.h0(x) * 2\n");
    let second = ClaudeAgent::new(&sb, "alice-chat", &a).env("MASCC_OWNER", "alice u1");
    second.read("README.md");
    // The first chat is in the middle of a call: that holds the sync back.
    let (_, pending) = first.pre("Bash", json!({ "command": "sleep 1" }));
    let before = head(&a);
    bob_lands_scale(&sb);
    std::thread::sleep(QUIET);
    second.read("README.md");
    assert_eq!(head(&a), before, "a call of the same owner in flight: not merged");
    // The call ends, and the first chat goes quiet (no Stop): the second chat's next call merges main in.
    first.post(&pending, json!({ "stdout": "", "stderr": "", "interrupted": false }));
    std::thread::sleep(QUIET);
    let r = second.read("README.md");
    assert!(is_ancestor(&a, "main", "HEAD"), "the quiet session of the same owner doesn't hold the sync back: {}", r.context);
    assert!(sb.read_file(&a, "pkg/m10.py").contains("def feat_10"), "the uncommitted work is kept");
    assert_eq!(events(&sb, "refresh").len(), 1);
}
