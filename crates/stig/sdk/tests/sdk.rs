//! The SDK on real repositories, with no hooks: the example harness, and each call of the API.

mod common;

#[path = "../../../../examples/two_agents.rs"]
#[allow(dead_code)]
mod two_agents;

use std::sync::mpsc;
use std::time::Duration;

use common::{blob_oid, git, read, write, Repo};
use mascc_stig_sdk::*;
use serde_json::json;

const GEOMETRY: &str = "def area(width, height):\n    return width * height\n\n\ndef perimeter(width, height):\n    return 2 * (width + height)\n";
const REPORT: &str = "from geometry import area\n\n\ndef summary():\n    return area(2, 3)\n";

fn signature() -> String {
    GEOMETRY.replace("def area(width, height):", "def area(width, height, unit):")
}
/// A top-level comment: no symbol changes.
fn comment() -> String {
    GEOMETRY.replacen("\n\n\n", "\n\n# sides are in metres\n\n", 1)
}

struct Pair {
    r: Repo,
    m: Mascc,
    a: Transaction,
    b: Transaction,
}

/// A repository with workspaces a and b (mascc not enabled yet: open() does it), and one transaction in each.
fn pair_with(policy: Option<serde_json::Value>, a: impl FnOnce(BeginOptions) -> BeginOptions, b: impl FnOnce(BeginOptions) -> BeginOptions) -> Pair {
    let r = Repo::new(&[("src/geometry.py", GEOMETRY)], &["a", "b"]);
    let m = open(&r.main, OpenOptions { policy, ..Default::default() }).unwrap();
    let ta = m.begin(a(BeginOptions::new(r.wt("a")).agent("alice"))).unwrap();
    let tb = m.begin(b(BeginOptions::new(r.wt("b")).agent("bob"))).unwrap();
    Pair { r, m, a: ta, b: tb }
}

fn pair(policy: Option<serde_json::Value>) -> Pair {
    pair_with(policy, |o| o, |o| o)
}

/// The warnings a natural break of the listener's takes: those at `interrupt` and the digest (b only read what a
/// changed: a stale read waits for the digest).
fn digest(t: &Transaction) -> Warnings {
    t.invalidations_with(&InvalidationsOptions { digest: true, ..Default::default() }).unwrap()
}

/// b reads geometry.py; a then rewrites it as `after` (on disk, then observed).
fn read_then_change(p: &Pair, after: &str) {
    p.b.observe(ReadObservation::new("src/geometry.py")).unwrap();
    write(p.r.wt("a"), "src/geometry.py", after);
    p.a.observe(WriteObservation { before: Some(GEOMETRY.into()), after: Some(after.into()), ..WriteObservation::new("src/geometry.py") }).unwrap();
}

fn code(r: Result<impl std::fmt::Debug>) -> Option<&'static str> {
    r.expect_err("an error").code().map(ErrorCode::as_str)
}

#[test]
fn the_example_harness_warns_the_reader_about_area_and_rejects_its_stale_work() {
    common::setup();
    let mut lines = vec![];
    let out = two_agents::two_agents(&mut |l| lines.push(l)).unwrap();
    let w = out.warnings.iter().find(|w| w.symbol.as_deref() == Some("area")).unwrap_or_else(|| panic!("a warning naming area: {:?}", out.warnings));
    assert_eq!(w.facet.as_deref(), Some("signature"));
    assert_eq!(w.kind, "stale_read");
    assert_eq!(w.from.agent.as_deref(), Some("refactorer"));
    assert!(w.text.contains("refactorer (workspace refactorer, branch refactorer) changed the signature of area"), "{}", w.text);
    assert_eq!(out.landed.result, LandOutcome::Landed);
    assert_eq!(out.rejected.result, LandOutcome::Rejected);
    assert!(out.rejected.blocking.iter().any(|f| f.path.as_deref() == Some("src/report.py")), "{:?}", out.rejected.blocking);
    let v = serde_json::to_value(&out.rejected.blocking[0]).unwrap();
    assert!(v.get("callIds").is_none(), "findings are cleaned of store ids");
    assert!(lines.iter().any(|l| l.starts_with("[mascc] 1 warning about parallel work in this repository:")));
    assert!(lines.iter().any(|l| l == "warning for reporter: high stale_read src/geometry.py area (signature) from refactorer"), "{lines:?}");
    assert!(lines.iter().any(|l| l == "reporter: rejected: 1 blocking finding (rules at \"error\")"), "{lines:?}");
}

#[test]
fn a_signature_change_is_judged_by_symbols_by_default() {
    let p = pair(None);
    read_then_change(&p, &signature());
    assert!(p.b.invalidations().unwrap().is_empty(), "b only read it: a stale read waits for the digest");
    let ws = digest(&p.b);
    assert_eq!(ws.len(), 1, "{ws:?}");
    let w = &ws[0];
    assert_eq!(w.kind, "stale_read");
    assert_eq!(w.path.as_deref(), Some("src/geometry.py"));
    assert_eq!(w.symbol.as_deref(), Some("area"));
    assert_eq!(w.facet.as_deref(), Some("signature"));
    assert!(w.relevant);
    assert_eq!(w.from, Source { agent: Some("alice".into()), workspace: Some(p.r.wt("a").to_str().unwrap().into()) });
    assert!(w.created_at > 0);
    assert!(w.text.contains("changed the signature of area (added a parameter: unit)"), "{}", w.text);
    // Structured: which read it invalidates, with the version read and the new one (git blob ids).
    assert_eq!(
        w.read,
        Some(InvalidatedRead {
            path: "src/geometry.py".into(),
            symbol: Some("area".into()),
            via: "read".into(),
            lines: Some((1, 6)),
            use_path: None,
            version_read: Some(blob_oid(GEOMETRY)),
            version_now: Some(blob_oid(&signature())),
        })
    );
    assert_eq!(blob_oid(GEOMETRY), git(&p.r.main, &["rev-parse", "HEAD:src/geometry.py"]));
    // `text` is the sentence and its code lines; `format` puts the envelope (a field: `envelope`) after the code
    // lines and before the last line, which says how to see their current code, as the hook does.
    let e = w.envelope.as_ref().expect("an envelope");
    assert_eq!((e.state.as_deref(), e.active, e.merged, e.blocks_landing), (Some("uncommitted"), Some(true), Some(false), Some(false)));
    assert_eq!(e.order.as_ref().map(|o| o.relation.as_str()), Some("after-read"));
    assert_eq!((e.who.agent.as_deref(), e.who.workspace.as_deref()), (Some("alice"), Some("wt-a")));
    assert_eq!((w.hunks.len(), w.more_hunks, w.delivery.as_str()), (0, 0, "digest"));
    let mut lines: Vec<&str> = w.text.split('\n').collect();
    let see = lines.pop().unwrap();
    assert!(see.starts_with("  See their current code: "), "{see}");
    let body = lines[1..].iter().map(|l| format!("\n{l}")).collect::<String>();
    assert_eq!(
        p.m.format(&ws),
        format!(
            "[mascc] 1 warning about parallel work in this repository:\n- [{}] {} [{}]{body}\n  Their work: uncommitted, still being worked on.\n  For you: What you read in src/geometry.py does not have their change: they have not landed it.\n{see}",
            w.severity, lines[0], w.kind
        ),
        "the first line ends with the finding id; the envelope follows the code lines"
    );
    assert!(digest(&p.b).is_empty(), "delivered once");
    assert!(p.a.invalidations().unwrap().is_empty(), "the writer is not warned about its own change");
    assert_eq!(p.m.format(&Warnings::default()), "");
    // In JSON, the TypeScript SDK's Warning.
    let v = serde_json::to_value(w).unwrap();
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["kind", "severity", "path", "symbol", "facet", "from", "text", "relevant", "createdAt", "read", "asOf", "envelope", "hunks", "moreHunks", "delivery"]);
}

#[test]
fn a_signature_change_judged_by_lines() {
    let p = pair(Some(json!({ "warn": { "relevance": "lines" } })));
    read_then_change(&p, &signature());
    let ws = digest(&p.b);
    assert_eq!(ws.len(), 1, "{ws:?}");
    assert_eq!(ws[0].kind, "stale_read");
    assert_eq!(ws[0].symbol, None, "no symbol without symbol relevance");
    assert!(
        ws[0].text.starts_with("src/geometry.py: alice (workspace wt-a, branch a) just changed L1, lines you read (L1-6) in their uncommitted work. You don't have their change in your checkout yet"),
        "{}",
        ws[0].text
    );
}

#[test]
fn a_comment_only_change_warns_by_lines_and_not_by_symbols() {
    let by_symbols = pair(None);
    read_then_change(&by_symbols, &comment());
    assert!(digest(&by_symbols.b).is_empty());
    let by_lines = pair(Some(json!({ "warn": { "relevance": "lines" } })));
    read_then_change(&by_lines, &comment());
    assert_eq!(digest(&by_lines.b).len(), 1);
}

#[test]
fn validate_and_commit_on_stale_work_give_the_findings_of_mascc_check_and_a_rejected_landing() {
    let p = pair(None);
    let (a, b) = (p.r.wt("a").to_path_buf(), p.r.wt("b").to_path_buf());
    p.b.observe(ReadObservation::new("src/geometry.py")).unwrap();
    write(&b, "src/report.py", REPORT);
    p.b.observe(WriteObservation { created: true, ..WriteObservation::new("src/report.py") }).unwrap();
    git(&b, &["add", "-A"]);
    git(&b, &["commit", "-q", "-m", "report"]);
    write(&a, "src/geometry.py", &signature());
    p.a.observe(WriteObservation { before: Some(GEOMETRY.into()), ..WriteObservation::new("src/geometry.py") }).unwrap();
    git(&a, &["commit", "-q", "-am", "unit"]);
    assert_eq!(p.b.validate(&ValidateOptions::default()).unwrap(), vec![], "nothing has landed yet");
    assert_eq!(p.a.commit(&LandOptions::default()).unwrap().result, LandOutcome::Landed);

    let findings = p.b.validate(&ValidateOptions::default()).unwrap();
    // The landing's validation (landing.reads: read-set): the line that calls area in its old form, as land judges it.
    assert!(
        findings.iter().any(|f| f.severity == "high" && f.kind == "read_version_mismatch" && f.path.as_deref() == Some("src/report.py") && f.level.as_deref() == Some("error")),
        "{findings:?}"
    );
    let cli = p.r.check(&b);
    let shown: Vec<_> = cli[0].findings.iter().map(|f| (f.kind.clone(), f.path.clone(), f.message.clone())).collect();
    assert_eq!(findings.iter().map(|f| (f.kind.clone(), f.path.clone(), f.message.clone())).collect::<Vec<_>>(), shown);

    let dry = p.b.commit(&LandOptions { dry_run: true, ..Default::default() }).unwrap();
    assert_eq!(dry.result, LandOutcome::Rejected);
    let r = p.b.commit(&LandOptions::default()).unwrap();
    assert_eq!(r.result, LandOutcome::Rejected);
    assert!(!r.blocking.is_empty());
    assert!(r.reason.as_deref().unwrap_or("").contains("blocking finding"), "{:?}", r.reason);
    assert_eq!(git(&p.r.main, &["ls-tree", "main", "src/report.py"]), "", "the rejected work is not on main");

    assert_eq!(
        p.b.abort(&AbortOptions { reason: Some("stale".into()), ..Default::default() }).unwrap(),
        AbortResult { id: r.txn_id, released: false, readers_warned: vec![] },
        "no reservation to release, no reader"
    );
    assert_eq!(code(p.b.abort(&AbortOptions::default())), Some("no-transaction"), "nothing left to abort");
    assert_eq!(code(p.b.commit(&LandOptions::default())), Some("no-transaction"));
    assert_eq!(p.b.validate(&ValidateOptions::default()).unwrap(), vec![]);
}

#[test]
fn identity_is_the_harness_s_agent_names_in_the_text_else_the_session() {
    let named = pair_with(None, |o| BeginOptions { agent: Some("planner-3".into()), task: Some("units".into()), ..o }, |o| o);
    assert_eq!(named.a.agent(), Some("planner-3"));
    assert_eq!(named.a.task(), Some("units"));
    read_then_change(&named, &signature());
    let ws = digest(&named.b);
    assert_eq!(ws[0].from.agent.as_deref(), Some("planner-3"));
    assert!(ws[0].text.starts_with("src/geometry.py: planner-3 (workspace wt-a, branch a) changed the signature of area"), "{}", ws[0].text);

    // Two Codex-style sessions (UUIDv7, started in the same minute) and no names: the data tells them apart by their
    // random part; the text never names a session id, but their workspace and branch.
    let anon = pair_with(
        None,
        |o| BeginOptions { agent: None, session: Some("019a5e3c-1b2a-7cde-8f01-23456789abcd".into()), ..o },
        |o| BeginOptions { agent: None, session: Some("019a5e3c-1b2a-7cde-9f01-fedcba987654".into()), ..o },
    );
    assert_eq!(anon.a.agent(), None);
    read_then_change(&anon, &signature());
    let ws = digest(&anon.b);
    assert_eq!(ws[0].from.agent.as_deref(), Some("agent 6789abcd"));
    assert!(ws[0].text.starts_with("src/geometry.py: another agent (workspace wt-a, branch a) changed"), "{}", ws[0].text);
    // Without a session: one per workspace, from any directory in it.
    let c = anon.m.begin(BeginOptions::new(anon.r.wt("b").join("src"))).unwrap();
    assert_eq!(c.workspace_id(), mascc_stig_git::kinds::local_id(anon.r.wt("b").to_str().unwrap()));
    assert!(c.session().len() == 16 && c.session().chars().all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()), "{}", c.session());
    assert_eq!(anon.m.begin(BeginOptions::new(anon.r.wt("b"))).unwrap().session(), c.session());
    let e = anon.m.begin(BeginOptions::new(anon.r.base.clone())).unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::NotAWorkspace));
    assert!(e.to_string().contains("not inside a workspace"), "{e}");
}

#[test]
fn on_invalidate_pushes_each_new_warning_with_its_transaction() {
    // Stale reads interrupt here (signals.delivery overrides the tiers): only what interrupts is pushed.
    let p = pair(Some(json!({ "signals": { "delivery": { "stale_read": "interrupt" } } })));
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    p.m.on_invalidate(move |w, t| {
        let _ = tx.lock().unwrap().send((w.clone(), t.clone()));
    });
    read_then_change(&p, &signature());
    let (w, txn) = rx.recv_timeout(Duration::from_secs(5)).expect("a warning pushed");
    assert_eq!(txn, p.b);
    assert_eq!(w.symbol.as_deref(), Some("area"));
    assert!(p.b.invalidations().unwrap().is_empty(), "a pushed warning is delivered");
}

#[test]
fn off_stops_the_pushes_and_close_makes_every_call_fail_with_closed() {
    let p = pair(Some(json!({ "warn": { "relevance": "lines" }, "signals": { "delivery": { "stale_read": "interrupt" } } })));
    let (tx, rx) = mpsc::channel::<String>();
    let tx = std::sync::Mutex::new(tx);
    let id = p.m.on_invalidate(move |w, _| {
        let _ = tx.lock().unwrap().send(w.text.clone());
    });
    assert!(p.m.off(id));
    assert!(!p.m.off(id), "removed once");
    read_then_change(&p, &signature());
    assert!(rx.recv_timeout(Duration::from_millis(1200)).is_err(), "no listener: nothing pushed");
    assert_eq!(p.b.invalidations().unwrap().len(), 1, "still queued for the next call");
    p.m.close().unwrap();
    p.m.close().unwrap();
    assert_eq!(code(p.m.revision()), Some("closed"));
    assert_eq!(code(p.a.invalidations()), Some("closed"));
    assert_eq!(code(p.a.observe(ReadObservation::new("README.md"))), Some("closed"));
    assert_eq!(code(p.m.begin(BeginOptions::new(p.r.wt("a")))), Some("closed"));
}

#[test]
fn a_policy_object_overrides_the_policy_file_and_is_validated() {
    let off = r#"{"version":1,"warn":{"enabled":false}}"#;
    // The committed policy turns warnings off …
    let plain = pair(None);
    write(plain.r.wt("b"), ".mascc/policy.json", off);
    read_then_change(&plain, &signature());
    assert!(digest(&plain.b).is_empty());
    // … and the harness's policy turns them back on.
    let given = pair(Some(json!({ "warn": { "enabled": true } })));
    write(given.r.wt("b"), ".mascc/policy.json", off);
    read_then_change(&given, &signature());
    assert_eq!(digest(&given.b).len(), 1);

    let r = Repo::new(&[], &[]);
    let e = open(&r.main, OpenOptions { policy: Some(json!({ "warn": { "relevance": "everything" } })), ..Default::default() }).err().unwrap();
    assert!(e.is_policy() && e.to_string().contains("<sdk policy>: warn.relevance: expected one of auto, symbol, lines, names"), "{e}");
    let e = open(&r.main, OpenOptions { policy: Some(json!({ "notify": {} })), ..Default::default() }).err().unwrap();
    assert!(e.is_policy() && e.to_string().contains("<sdk policy>: notify: unknown key"), "{e}");
}

#[test]
fn open_fails_outside_a_repository_and_without_create_on_a_repository_not_enabled() {
    let r = Repo::new(&[], &[]);
    let outside = tempfile::tempdir().unwrap();
    assert_eq!(code(open(outside.path(), OpenOptions::default())), Some("not-a-repository"));
    assert_eq!(code(open(&r.main, OpenOptions { create: false, ..Default::default() })), Some("not-enabled"));
    let m = open(&r.main, OpenOptions::default()).unwrap();
    m.close().unwrap();
    open(&r.main, OpenOptions { create: false, ..Default::default() }).unwrap().close().unwrap();
}

#[test]
fn search_is_recorded_as_the_hooks_record_grep_prepare_keeps_the_transaction_open_abort_ends_it() {
    let p = pair(None);
    p.a.observe(SearchObservation { pattern: "def area".into(), matches: vec!["src/geometry.py".into()], ..Default::default() }).unwrap();
    let status = p.r.check(p.r.wt("a"));
    assert_eq!(status[0].coverage.predicates, 1);
    let r = p.a.prepare(&PrepareOptions::default()).unwrap();
    assert_eq!((r.id, r.prepared, r.target.as_str(), r.blocking.len()), (status[0].txn.id, true, "main", 0));
    assert_eq!(r.base.as_deref(), Some(git(&p.r.main, &["rev-parse", "main"]).as_str()), "validated against main's tip");
    assert_eq!(r.summary, "The changes are ready to land in main (validated; its checks run when it lands).");
    let cli = p.r.check(p.r.wt("a"));
    assert_eq!(cli[0].txn.status, "open", "a prepared transaction stays open");
    assert_eq!(cli[0].prepared.as_ref().and_then(|s| s.base.clone()), r.base);
    assert_eq!(p.a.prepare(&PrepareOptions::default()).unwrap().id, r.id, "prepared again: the same transaction");
    assert_eq!(p.r.cli_prepare(p.r.wt("a")), (r.id, true), "the CLI agrees");
    p.a.abort(&AbortOptions::default()).unwrap();
    assert_eq!(code(p.a.prepare(&PrepareOptions::default())), Some("no-transaction"));
}

// ---- Transaction::read (read-uncommitted): what `mascc diff --uncommitted` shows, as data.

fn unit() -> String {
    signature().replace("def area(width, height, unit):\n    return width * height", "def area(width, height, unit):\n    return (width * height, unit)")
}
const USES_UNIT: &str = "from geometry import area\n\n\ndef summary():\n    return area(2, 3, \"m\")[0]\n";

/// a rewrites geometry.py as `after` (on disk, then observed).
fn a_writes(p: &Pair, after: &str) {
    write(p.r.wt("a"), "src/geometry.py", after);
    p.a.observe(WriteObservation { before: Some(GEOMETRY.into()), after: Some(after.into()), ..WriteObservation::new("src/geometry.py") }).unwrap();
}

/// b writes code that uses area as a's unit() has it.
fn b_uses(p: &Pair) {
    let f = p.r.wt("b").join("src/report.py");
    write(p.r.wt("b"), "src/report.py", USES_UNIT);
    p.b.observe(WriteObservation {
        created: true,
        after: Some(USES_UNIT.into()),
        tool: Some(("Write".into(), json!({ "file_path": f.to_str().unwrap(), "content": USES_UNIT }))),
        ..WriteObservation::new("src/report.py")
    })
    .unwrap();
}

#[test]
fn read_uncommitted_by_symbol_and_by_path_uncommitted_then_committed() {
    let p = pair(None);
    let ru = ReadOptions::uncommitted();
    let none = p.b.read("area", &ru).unwrap();
    assert!(none.peers.is_empty());
    assert_eq!(none.text, "No other work is changing area.\n");
    a_writes(&p, &unit());
    let s = p.b.read("area", &ru).unwrap();
    assert_eq!(s.kind, "symbol");
    assert_eq!(s.peers.len(), 1);
    let v = &s.peers[0];
    assert_eq!(v.work.who, "alice (workspace wt-a, branch a)");
    assert_eq!(v.state.as_deref(), Some("uncommitted"));
    assert_eq!(v.path, "src/geometry.py");
    assert_eq!(v.symbol.as_deref(), Some("area"));
    assert_eq!(v.text.as_deref(), Some("def area(width, height, unit):\n    return (width * height, unit)"));
    assert_eq!(
        s.text,
        "area: 1 other work changes it. Their current code (not landed yet):\n\nalice (workspace wt-a, branch a): uncommitted; changed just now\n--- src/geometry.py, area, lines 1–2\ndef area(width, height, unit):\n    return (width * height, unit)\n---\n"
    );
    assert!(p.b.read("perimeter", &ru).unwrap().peers.is_empty(), "a symbol they did not change");

    let f = p.b.read("src/geometry.py", &ru).unwrap();
    assert_eq!(f.kind, "path");
    assert_eq!(f.peers[0].text.as_deref(), Some(unit().as_str()), "the whole file");
    assert!(f.text.contains(unit().trim_end()));

    git(p.r.wt("a"), &["add", "-A"]);
    git(p.r.wt("a"), &["commit", "-q", "-m", "area: units"]);
    assert_eq!(p.b.read("area", &ru).unwrap().peers[0].state.as_deref(), Some("committed, not landed"));
    assert_eq!(read(p.r.wt("a"), "src/geometry.py"), unit(), "nothing changed in their workspace");
    assert_eq!(git(p.r.wt("a"), &["status", "--porcelain"]), "");
}

#[test]
fn read_uncommitted_off_and_other_isolations_are_refused() {
    let p = pair(Some(json!({ "warn": { "uncommitted": false } })));
    assert_eq!(code(p.b.read("area", &ReadOptions::uncommitted())), Some("uncommitted-off"));
    // Only read-uncommitted is supported for now; any other isolation is refused (not silently read uncommitted).
    for isolation in ["read-committed", "snapshot", ""] {
        assert_eq!(code(p.b.read("area", &ReadOptions { isolation: isolation.into() })), Some("unsupported"), "{isolation}");
    }
}

/// abort() warns in `mascc abort`'s words (test/conformance/abort.test.ts).
fn abort_warns_the_reader(how: &str) {
    let p = pair(None);
    if how == "warning" {
        p.b.observe(ReadObservation::new("src/geometry.py")).unwrap();
    }
    a_writes(&p, &unit());
    if how == "read" {
        p.b.read("area", &ReadOptions::uncommitted()).unwrap();
    } else {
        // The stale read comes with the digest; delivered, it shows a's code (an implicit peek).
        digest(&p.b);
    }
    b_uses(&p);
    p.b.invalidations().unwrap();
    let aborted = p.a.abort(&AbortOptions { reason: Some("changed my mind".into()), ..Default::default() }).unwrap();
    let reader = p.r.check(p.r.wt("b"))[0].txn.id;
    assert_eq!(aborted.readers_warned, vec![reader]);
    let ws = p.b.invalidations().unwrap();
    let w = ws.iter().find(|x| x.text.contains("was aborted")).unwrap_or_else(|| panic!("warned: {ws:?}"));
    assert_eq!(w.severity, "high");
    let head = format!("txn #{}, alice (workspace wt-a, branch a), was aborted: its unlanded work will never land. ", aborted.id);
    assert!(w.text.starts_with(&head) && w.text.contains("Your code uses its version of area"), "{}", w.text);
    assert!(!ws.iter().any(|x| x.text.contains("dropped its change")), "not also in the SDK's old words");
    if how == "read" {
        git(p.r.wt("b"), &["add", "-A"]);
        git(p.r.wt("b"), &["commit", "-q", "-m", "report"]);
        let r = p.b.commit(&LandOptions { target: Some("main".into()), ..Default::default() }).unwrap();
        assert_eq!(r.result, LandOutcome::Rejected, "{r:?}");
        assert!(r.blocking.iter().any(|f| f.message.contains("dropped its change to area")), "{:?}", r.blocking);
    }
}

#[test]
fn abort_warns_the_agent_whose_code_uses_the_aborted_version_seen_by_read() {
    abort_warns_the_reader("read");
}

#[test]
fn abort_warns_the_agent_whose_code_uses_the_aborted_version_seen_by_warning() {
    abort_warns_the_reader("warning");
}

#[test]
fn commit_and_prepare_judge_work_no_observation_saw_from_its_diff() {
    common::setup();
    let p = pair(None);
    // a changes the signature and commits with git: nothing observed. b adds a caller of the old one.
    write(p.r.wt("a"), "src/geometry.py", &signature());
    git(p.r.wt("a"), &["commit", "-qam", "a: unit"]);
    write(p.r.wt("b"), "src/report.py", REPORT);
    git(p.r.wt("b"), &["add", "-A"]);
    git(p.r.wt("b"), &["commit", "-qm", "b: report"]);
    let prep = p.b.prepare(&PrepareOptions::default()).unwrap();
    assert!(prep.prepared, "{prep:?}");
    assert_eq!(prep.reads_recorded, Some(false), "said once: no reads recorded");
    let landed = p.b.commit(&LandOptions::default()).unwrap();
    assert_eq!(landed.result, LandOutcome::Landed, "{landed:?}");
    assert_eq!(landed.reads_recorded, Some(false));
    // a's signature change now breaks b's landed call: the outgoing check, from the diff.
    let r = p.a.commit(&LandOptions::default()).unwrap();
    assert_eq!(r.result, LandOutcome::Rejected, "{r:?}");
    assert!(r.blocking.iter().any(|f| f.kind == "write_skew"), "{:?}", r.blocking);
}

#[test]
fn begin_with_an_owner_records_the_person_for_the_session_and_the_workspace() {
    common::setup();
    let r = Repo::new(&[("src/geometry.py", GEOMETRY)], &["a"]);
    let m = open(&r.main, OpenOptions::default()).unwrap();
    let t = m.begin(BeginOptions::new(r.wt("a")).owner("alice").session("chat-1")).unwrap();
    assert_eq!(t.agent(), Some("alice"), "no agent label: the owner names the session");
    t.observe(ReadObservation::new("src/geometry.py")).unwrap();
    let ctx = r.ctx();
    let db = mascc_stig_store::SqliteStore::open(&ctx.db_path, mascc_stig_store::StoreOptions::default()).unwrap();
    assert_eq!(mascc_stig_store::shared::session_owner(&db, "chat-1").unwrap().as_deref(), Some("alice"));
    let user: Option<String> = db.one("SELECT user FROM workspace WHERE user IS NOT NULL", []).unwrap();
    assert_eq!(user.as_deref(), Some("alice"));
}

#[test]
fn the_harness_sync_tells_the_agent_one_digest_with_the_sync_digest_on() {
    common::setup();
    for digest in [true, false] {
        let p = pair(Some(json!({ "signals": { "sync_digest": digest } })));
        p.a.observe(ReadObservation::new("src/geometry.py")).unwrap();
        write(p.r.wt("a"), "src/report.py", REPORT);
        p.a.observe(WriteObservation { created: true, ..WriteObservation::new("src/report.py") }).unwrap();
        write(p.r.wt("b"), "src/geometry.py", &signature());
        p.b.observe(WriteObservation { before: Some(GEOMETRY.into()), ..WriteObservation::new("src/geometry.py") }).unwrap();
        git(p.r.wt("b"), &["commit", "-qam", "b: unit"]);
        assert_eq!(p.b.commit(&LandOptions { force: true, ..Default::default() }).unwrap().result, LandOutcome::Landed);
        let _ = p.a.invalidations().unwrap(); // what was said before the sync
        let r = p.a.sync().unwrap();
        assert!(matches!(r, SyncResult::Merged { .. }), "{r:?}");
        let after = p.a.invalidations().unwrap();
        let refresh: Vec<&Warning> = after.iter().filter(|w| w.kind == "refresh").collect();
        if digest {
            assert_eq!(refresh.len(), 1, "one digest for the agent: {after:?}");
            assert!(refresh[0].text.contains("merged main") && refresh[0].text.contains("bob (workspace wt-b, branch b): last commit \"b: unit\"; landed"), "{}", refresh[0].text);
        } else {
            assert!(refresh.is_empty(), "the harness's sync returns its text, as before: {after:?}");
        }
    }
}
