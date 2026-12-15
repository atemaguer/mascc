//! Conformance: the event stream (spec/grpc.md "Events", spec/cli.md `mascc events`): what applications follow
//! without polling. One test each:
//!
//! - two works: their events, in revision order, each with its work; a burst of reads is one event;
//! - resume from a revision: every event after it, once, and none before;
//! - a landing mascc makes on its own (`automation.landing: auto`) is seen live: landing, landed with its summary and
//!   files, ended;
//! - a slow subscriber gets a gap (and can resume from it, losing nothing), and no hook waits for it: the hook's
//!   latency with a stalled subscriber is measured against the same hooks without one;
//! - with the isolation profile, another owner sees an open work begin but not what it reads and writes; its owner
//!   and an observer do, and everyone does once it landed;
//! - a look at another work's unlanded changes (`mascc diff --uncommitted`) is a `peeked` event, only when asked for:
//!   the peer, its task, the path and the symbol;
//! - the default kinds plus an opt-in one (`also: ["peeked"]`) are every default kind and it, whatever the default
//!   kinds are: the test names none of them.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use mascc_conformance::scenario::commit_all;
use mascc_conformance::sandbox_env::write_local_policy;
use mascc_conformance::*;
use serde_json::{json, Value};

/// `mascc events --json` with more options, in the main checkout: its events.
fn events(sb: &Sandbox, more: &[&str]) -> Vec<Value> {
    let r = sb.mascc(&argv![cmd::EVENTS, more], &sb.main);
    assert_eq!(r.code, 0, "mascc events {more:?}: {}", r.stderr);
    r.stdout.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON ({e}): {l}"))).collect()
}

fn kinds(es: &[Value]) -> Vec<String> {
    es.iter().map(|e| e["kind"].as_str().unwrap_or("").to_string()).collect()
}

fn revisions(es: &[Value]) -> Vec<i64> {
    es.iter().map(|e| e["revision"].as_i64().unwrap()).collect()
}

fn store_revision(sb: &Sandbox) -> i64 {
    sb.sql("SELECT rev FROM revision WHERE id = 1", &[])[0]["rev"].as_i64().unwrap()
}

fn paths(e: &Value) -> Vec<String> {
    e["files"].as_array().map(|fs| fs.iter().map(|f| f["path"].as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

/// The events of one work, by its branch (the sandbox's workspace `a` is on branch `a`).
fn of<'a>(es: &'a [Value], branch: &str) -> Vec<&'a Value> {
    es.iter().filter(|e| e["work"]["branch"] == branch).collect()
}

#[test]
fn two_works_their_events_in_revision_order_each_with_its_work() {
    let sb = Sandbox::new();
    let alice = ClaudeAgent::new(&sb, "s-alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.read("src/app.py");
    bob.read("README.md");
    alice.read("README.md");
    alice.edit("src/app.py", "return a\n", "return a + 1\n");
    bob.edit("README.md", "# demo", "# demo, by bob");

    // A wide window: alice's two reads are one event (her edit comes between nothing of hers).
    let all = events(&sb, &["--coalesce", "60000"]);
    let revs = revisions(&all);
    assert!(revs.windows(2).all(|w| w[0] <= w[1]), "in revision order: {revs:?}");
    assert!(revs.iter().all(|r| *r <= store_revision(&sb)));
    let a = of(&all, "a");
    let b = of(&all, "b");
    // Alice read README.md, which bob then changed: she is warned, with the finding's sentence and envelope.
    assert_eq!(kinds(&a.iter().map(|e| (*e).clone()).collect::<Vec<_>>()), ["begun", "read", "wrote", "warned"], "{a:#?}");
    assert_eq!(kinds(&b.iter().map(|e| (*e).clone()).collect::<Vec<_>>()), ["begun", "read", "wrote"], "{b:#?}");
    assert_eq!(a.len() + b.len(), all.len(), "every event is one of the two works': {all:#?}");
    // Each with its work: who, the owner, the workspace, the branch.
    let w = &a[0]["work"];
    assert_eq!((w["session"].as_str(), w["agent"].as_str(), w["branch"].as_str()), (Some("s-alice"), Some("alice"), Some("a")), "{w}");
    assert!(w["txn"].as_i64().is_some() && w["workspace"].as_str().is_some_and(|x| x.starts_with("ws-")) && w["owner"].is_string(), "{w}");
    assert_ne!(a[0]["work"]["txn"], b[0]["work"]["txn"]);
    // The burst of reads: one event, both files, two calls, from the first read's revision.
    let reads = a[1];
    assert_eq!(paths(reads), ["src/app.py", "README.md"], "{reads}");
    assert_eq!(reads["calls"], 2, "{reads}");
    assert!(reads["fromRevision"].as_i64().unwrap() < reads["revision"].as_i64().unwrap(), "{reads}");
    assert_eq!(paths(a[2]), ["src/app.py"]);
    let warning = &a[3]["warning"];
    assert_eq!((warning["path"].as_str(), warning["session"].as_str()), (Some("README.md"), Some("s-alice")), "{warning}");
    assert!(warning["sentence"].as_str().is_some_and(|t| !t.is_empty() && !t.contains('\n')), "one sentence: {warning}");
    assert!(warning["finding"]["kind"].is_string() && warning["severity"].is_string(), "{warning}");
    assert_eq!(warning["sourceTxn"], b[0]["work"]["txn"], "about bob's work");
    assert_eq!(warning["envelope"]["who"]["agent"], "bob", "who changed it: {warning}");
    assert!(a[2]["files"][0]["lines"].is_array(), "a write has its lines: {}", a[2]);
    // With symbols: the function alice changed.
    // By the workspace's id or its name (a clone's registered name; a git worktree's directory name).
    let (ws_id, ws_name) = (a[0]["work"]["workspace"].as_str().unwrap().to_string(), a[0]["work"]["workspaceName"].as_str().unwrap().to_string());
    let fine = events(&sb, &["--attention", "symbols", "--kinds", "wrote", "--workspace", &ws_id]);
    assert_eq!(fine.len(), 1, "{fine:#?}");
    assert_eq!(fine, events(&sb, &["--attention", "symbols", "--kinds", "wrote", "--workspace", &ws_name]));
    assert!(fine[0]["files"][0]["symbols"].as_array().is_some_and(|s| s.iter().any(|x| x == "foo")), "{}", fine[0]);
    // Without coalescing: one event per call.
    let each = events(&sb, &["--coalesce", "0", "--kinds", "read"]);
    assert_eq!(each.len(), 3, "{each:#?}");
    // The text: one line per event, with its revision, kind, who and what.
    let text = sb.mascc(&["events", "--coalesce", "60000"], &sb.main);
    assert_eq!(text.code, 0, "{}", text.stderr);
    let lines: Vec<&str> = text.stdout.lines().collect();
    assert_eq!(lines.len(), all.len(), "{}", text.stdout);
    assert!(lines.iter().any(|l| l.contains("wrote") && l.contains("alice") && l.contains("src/app.py:")), "{}", text.stdout);
    assert!(lines.iter().any(|l| l.contains("warned") && l.contains("README.md")), "{}", text.stdout);
    // Wrong usage: an unknown kind.
    let bad = sb.mascc(&["events", "--kinds", "landed,exploded"], &sb.main);
    assert_eq!(bad.code, 1);
    assert!(bad.stderr.contains("no event kind 'exploded'"), "{}", bad.stderr);
    // Off: no reads and writes (the warning stays).
    assert_eq!(kinds(&events(&sb, &["--attention", "off"])), ["begun", "begun", "warned"]);
}

#[test]
fn resume_from_a_revision_every_event_after_it_once_and_none_before() {
    let sb = Sandbox::new();
    let alice = ClaudeAgent::new(&sb, "s-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("b"));
    alice.read("src/app.py");
    bob.read("README.md");
    let mid = store_revision(&sb);
    alice.edit("src/app.py", "return a\n", "return a + 1\n");
    bob.read("src/app.py");
    let full = events(&sb, &["--coalesce", "0"]);
    let after = events(&sb, &["--coalesce", "0", "--since", &mid.to_string()]);
    let before: Vec<Value> = full.iter().filter(|e| e["revision"].as_i64().unwrap() <= mid).cloned().collect();
    assert!(after.iter().all(|e| e["revision"].as_i64().unwrap() > mid), "{after:#?}");
    // Alice's write, bob's read of what she changed, and his warning about it.
    assert_eq!(kinds(&after), ["wrote", "read", "warned"], "{after:#?}");
    // Nothing lost, nothing twice: what came before the cursor and after it is the whole stream.
    let mut joined = before.clone();
    joined.extend(after.iter().cloned());
    assert_eq!(joined, full);

    // Over gRPC, the same, and then live.
    let s = Server::start(&sb, &["--tick", "20"]);
    let g = s.grpc();
    let mut sub = g.events(pb::EventsRequest { since: Some(mid), coalesce_ms: Some(0), ..Default::default() }).unwrap();
    assert_eq!((sub.started.since, sub.started.from_current), (mid, false));
    let replay = stream_events(&sub.take(3, Duration::from_secs(10)));
    assert_eq!(replay.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["wrote", "read", "warned"], "{replay:#?}");
    let Some(pb::event::Body::Warned(w)) = &replay[2].body else { panic!("a warned body: {:?}", replay[2]) };
    assert_eq!((w.path.as_deref(), w.session.as_str()), (Some("src/app.py"), "s-bob"));
    assert!(w.envelope.is_some() && w.finding.is_some(), "{w:?}");
    assert_eq!(replay.iter().map(|e| e.revision).collect::<Vec<_>>(), revisions(&after));
    let Some(pb::event::Body::Attention(at)) = &replay[0].body else { panic!("an attention body: {:?}", replay[0]) };
    assert_eq!(at.files[0].path, "src/app.py");
    assert_eq!(replay[0].work.as_ref().map(|w| w.session.as_deref()), Some(Some("s-alice")));
    let now = store_revision(&sb);
    alice.read("README.md");
    let live = stream_events(&sub.take(1, Duration::from_secs(10)));
    assert_eq!(live.len(), 1, "a new read comes live");
    assert_eq!(live[0].kind, "read");
    assert!(live[0].revision > now);
    // From now: nothing of before.
    let mut fresh = g.events(pb::EventsRequest::default()).unwrap();
    assert!(fresh.started.from_current && fresh.started.since >= live[0].revision, "{:?}", fresh.started);
    assert!(stream_events(&fresh.take(1, Duration::from_millis(600))).is_empty());
    // A kind no one knows is refused.
    let bad = g.events(pb::EventsRequest { kinds: vec!["landed".into(), "exploded".into()], ..Default::default() }).err().expect("invalid");
    assert_eq!(bad.code(), "invalid");
}

#[test]
fn a_landing_mascc_makes_on_its_own_is_seen_live() {
    let sb = Sandbox::new();
    write_local_policy(&sb, &json!({ "automation": { "landing": "auto" } }));
    let s = Server::start(&sb, &["--tick", "20"]);
    let g = s.grpc();
    let mut sub = g.events(pb::EventsRequest { kinds: vec!["landing".into(), "landed".into(), "rejected".into(), "ended".into()], ..Default::default() }).unwrap();
    let a = sb.wt("a");
    let agent = ClaudeAgent::new(&sb, "s-alice", &a).env(env::DAEMON, "sync");
    agent.edit("src/app.py", "return a\n", "return a + 1\n");
    agent.bash("git commit -am one", || {
        commit_all(&a, "one");
        String::new()
    });
    assert_eq!(git(&sb.main, &["merge-base", "--is-ancestor", "a", "main"]), "", "mascc landed it on its own");
    let got = stream_events(&sub.take(3, Duration::from_secs(15)));
    assert_eq!(got.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["landing", "landed", "ended"], "{got:#?}");
    let fields = got[0].fields.as_ref().expect("landing's fields");
    assert!(matches!(fields.fields.get("auto").and_then(|v| v.kind.as_ref()), Some(prost_types::value::Kind::BoolValue(true))), "{fields:?}");
    let Some(pb::event::Body::Outcome(o)) = &got[1].body else { panic!("an outcome: {:?}", got[1]) };
    assert_eq!((o.result.as_str(), o.target.as_str(), o.summary.as_str()), ("landed", "main", "The changes landed in main."), "{o:?}");
    assert_eq!(o.files, ["src/app.py"]);
    assert!(o.candidate.as_ref().is_some_and(|c| c.len() == 40), "{o:?}");
    assert!(got.windows(2).all(|w| w[0].revision <= w[1].revision));
    assert!(got.iter().all(|e| e.work.as_ref().is_some_and(|w| w.session.as_deref() == Some("s-alice"))), "{got:#?}");
    // The CLI says the same.
    let cli = events(&sb, &["--kinds", "landed"]);
    assert_eq!((cli.len(), cli[0]["summary"].as_str(), cli[0]["result"].as_str()), (1, Some("The changes landed in main."), Some("landed")));
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// A hook call (a Read: Pre and Post): its time in milliseconds.
fn timed_read(agent: &ClaudeAgent, i: usize) -> f64 {
    let t0 = Instant::now();
    agent.read(if i.is_multiple_of(2) { "src/app.py" } else { "README.md" });
    t0.elapsed().as_secs_f64() * 1000.0
}

/// `n` hook calls (a Read each): their times in milliseconds.
fn timed_reads(agent: &ClaudeAgent, n: usize) -> Vec<f64> {
    (0..n).map(|i| timed_read(agent, i)).collect()
}

/// The hooks with a stalled subscriber are timed against the same hooks of another server without one, in turns, so
/// that both see the same load on the machine (a loaded machine makes every hook slower, and its load changes from one
/// second to the next).
#[test]
fn a_slow_subscriber_gets_a_gap_and_no_hook_waits_for_it() {
    let sb = Sandbox::new();
    let s = Server::start(&sb, &["--tick", "20"]);
    let g = s.grpc();
    let alice = ClaudeAgent::new(&sb, "s-alice", sb.wt("a"));
    alice.start();
    let other = Sandbox::new();
    let other_server = Server::start(&other, &["--tick", "20"]);
    let carol = ClaudeAgent::new(&other, "s-carol", other.wt("a"));
    carol.start();
    // The hooks without a subscriber.
    let alone = timed_reads(&alice, 40);
    let served = g.status().hooks;
    assert!(served > 0, "the hooks run in the server");
    // A subscriber that reads nothing (an HTTP/2 window of 512 bytes, which a few events fill), from the start, one
    // event per call, 16 held for it.
    let slow = GrpcConn::open_with_window(&s.socket, 512);
    let mut stalled = slow
        .events(pb::EventsRequest { since: Some(0), coalesce_ms: Some(0), buffer: Some(16), kinds: vec!["read".into(), "begun".into()], ..Default::default() })
        .unwrap();
    let other_g = other_server.grpc();
    let other_served = other_g.status().hooks;
    let (mut with, mut control) = (Vec::new(), Vec::new());
    for i in 0..40usize {
        if i.is_multiple_of(2) {
            with.push(timed_read(&alice, i));
            control.push(timed_read(&carol, i));
        } else {
            control.push(timed_read(&carol, i));
            with.push(timed_read(&alice, i));
        }
    }
    // The server went on serving the hooks while it stalled. (A hook works on the store itself when the server does
    // not speak within 50 ms of its connecting, which a loaded machine can make it miss: the server without a
    // subscriber, at the same time, says how many it served. A server that waited for the subscriber would serve
    // none once the subscriber's buffer and window were full.)
    let (stalled_served, other_served) = (g.status().hooks - served, other_g.status().hooks - other_served);
    assert!(stalled_served <= 80 && other_served <= 80, "{stalled_served} and {other_served} hook events served of 80");
    assert!(stalled_served * 2 >= other_served, "hook events served while it stalled: {stalled_served} of 80, and {other_served} by the server without a subscriber");
    let (m0, m1, mc) = (median(alone), median(with.clone()), median(control));
    println!("hook (Read, Pre + Post) median: {m0:.1} ms alone, {m1:.1} ms with a stalled subscriber, {mc:.1} ms at the same time on a server without one; max with: {:.1} ms", with.iter().cloned().fold(0.0, f64::max));
    assert!(m1 < mc * 2.0 + 50.0, "a stalled subscriber slowed the hooks: {mc:.1} ms without one → {m1:.1} ms with it");

    // It reads now: what fit, then the gap, then the end of the stream.
    let got = stalled.until(Duration::from_secs(15), |r| r.iter().any(|m| matches!(m.kind, Some(pb::events_response::Kind::Gap(_)))));
    let gap = got
        .iter()
        .find_map(|m| match &m.kind {
            Some(pb::events_response::Kind::Gap(g)) => Some(g.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a gap after {} responses", got.len()));
    let first = stream_events(&got);
    // The bound (spec/grpc.md "A slow subscriber"): the events the subscriber's buffer holds (16), and what HTTP/2 flow
    // control lets out before the server feels the stall: its window's bytes (512), one event sent whole when the
    // window still had a byte free, and one more held for the window. So beyond the buffer's 16, all but two of the
    // messages sent (the `started` one included) fit in the window. Not a count of events: they differ in size.
    const BUFFER: usize = 16;
    const WINDOW: usize = 512;
    let frames: Vec<usize> = got.iter().filter(|m| !matches!(m.kind, Some(pb::events_response::Kind::Gap(_)))).map(|m| prost::Message::encoded_len(m) + 5).collect();
    let beyond = frames.len().saturating_sub(BUFFER);
    let through: usize = frames[..beyond.saturating_sub(2)].iter().sum();
    println!("events before the gap: {} ({} messages; {through} bytes went through the window before the last two)", first.len(), frames.len());
    assert!(!first.is_empty(), "events before the gap");
    assert!(through <= WINDOW, "{} events before the gap: {through} bytes beyond the buffer and two events, more than the window of {WINDOW}", first.len());
    assert!(first.iter().all(|e| e.revision <= gap.resume_from), "every event up to resume_from was sent: {gap:?}");
    assert!(stalled.until(Duration::from_secs(5), |_| false).is_empty() && stalled.ended, "the stream ends after the gap");
    // Resumed from there, nothing is lost and nothing comes twice.
    let full = events(&sb, &["--coalesce", "0", "--kinds", "read,begun"]);
    let mut again = g.events(pb::EventsRequest { since: Some(gap.resume_from), coalesce_ms: Some(0), kinds: vec!["read".into(), "begun".into()], ..Default::default() }).unwrap();
    let rest_n = full.iter().filter(|e| e["revision"].as_i64().unwrap() > gap.resume_from).count();
    let rest = stream_events(&again.take(rest_n, Duration::from_secs(15)));
    let mut seen: Vec<i64> = first.iter().map(|e| e.revision).collect();
    seen.extend(rest.iter().map(|e| e.revision));
    assert_eq!(seen, revisions(&full), "the events before the gap and after it are the whole stream");
    assert_eq!(seen.iter().collect::<BTreeSet<_>>().len(), seen.len());
}

#[test]
fn isolation_hides_open_works_attention_from_another_owner() {
    let sb = Sandbox::new();
    write_local_policy(&sb, &json!({ "profile": "isolation", "automation": { "landing": "manual" }, "signals": { "observers": ["carol"] } }));
    let a = sb.wt("a");
    let alice = ClaudeAgent::new(&sb, "s-alice", &a).env(env::OWNER, "alice");
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("b")).env(env::OWNER, "bob");
    alice.read("src/app.py");
    alice.edit("src/app.py", "return a\n", "return a + 1\n");
    bob.read("README.md");
    let as_ = |user: &str| events(&sb, &["--as", user]);
    // Bob sees alice's work begin, not what it reads and writes; his own, all.
    let bobs = as_("bob");
    assert_eq!(kinds(&of(&bobs, "a").into_iter().cloned().collect::<Vec<_>>()), ["begun"], "{bobs:#?}");
    assert_eq!(kinds(&of(&bobs, "b").into_iter().cloned().collect::<Vec<_>>()), ["begun", "read"], "{bobs:#?}");
    assert_eq!(of(&bobs, "a")[0]["work"]["owner"], "alice");
    // Alice sees her own; carol (an observer) sees both.
    assert_eq!(kinds(&of(&as_("alice"), "a").into_iter().cloned().collect::<Vec<_>>()), ["begun", "read", "wrote"]);
    let carols = as_("carol");
    assert_eq!((of(&carols, "a").len(), of(&carols, "b").len()), (3, 2), "{carols:#?}");
    // Over gRPC: a local harness names the user it watches for, and the stream says whom it is for.
    let s = Server::start(&sb, &["--tick", "20"]);
    let g = s.grpc();
    let mut sub = g.events(pb::EventsRequest { since: Some(0), as_user: Some("bob".into()), ..Default::default() }).unwrap();
    assert_eq!(sub.started.user, "bob");
    let seen = stream_events(&sub.take(3, Duration::from_secs(10)));
    assert_eq!(seen.iter().map(|e| (e.kind.as_str(), e.work.as_ref().map(|w| w.owner.as_str()).unwrap_or(""))).collect::<Vec<_>>(), [("begun", "alice"), ("begun", "bob"), ("read", "bob")], "{seen:#?}");
    drop(sub);
    drop(g);
    drop(s);
    // Once alice's work landed, it is on the target: bob sees what it read and wrote.
    alice.bash("git commit -am one", || {
        commit_all(&a, "one");
        String::new()
    });
    let r = sb.mascc(&argv![cmd::LAND], &a);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let after = as_("bob");
    let ka = kinds(&of(&after, "a").into_iter().cloned().collect::<Vec<_>>());
    assert!(ka.starts_with(&["begun".to_string(), "read".to_string(), "wrote".to_string()]) && ka.ends_with(&["landing".to_string(), "landed".to_string(), "ended".to_string()]), "{ka:?}");
}

/// A subscriber in a sandbox, through its gateway and the coordinator's TCP listener (TLS, the gateway's token): it is
/// the sandbox's user (carol), whatever it claims; with `signals.events: owners` it sees its own work's attention and
/// only that another owner's open work began. The gateway logs the call under the sandbox's identity.
#[test]
fn a_subscriber_through_a_gateway_over_tcp_is_the_sandboxs_user() {
    use mascc_conformance::gateway_kit::*;
    let w = World::new();
    write_local_policy(&w.sb, &json!({ "signals": { "events": "owners" } }));
    // Replay uses the policy revision recorded in the store. Establish the boundary
    // before Dave reads, independently of the coordinator's next poll.
    let reload = w.sb.mascc(&["policy", "reload"], &w.sb.main);
    assert_eq!(reload.code, 0, "{}", reload.stderr);
    let _g = w.gateway(&w.gateway_token, &[(SANDBOX, USER, AGENT, true)]);
    // dave's open work on the coordinator's machine.
    let d = w.sb.add_workspace("d");
    let dave = ClaudeAgent::new(&w.sb, "s-dave", &d).env(env::OWNER, "dave");
    dave.read("pkg/geo.py");
    // carol's, in the sandbox.
    let s = w.sandbox("sandbox");
    let (clone, _) = w.join(&s, &w.socket(SANDBOX), "a");
    let carol = w.agent(&s, "s-carol", &clone);
    carol.read("pkg/geo.py");
    carol.edit("pkg/geo.py", scenario::AREA_SIG.0, scenario::AREA_SIG.1);
    w.settle(&s, &clone);

    let conn = GrpcConn::open(&w.socket(SANDBOX));
    let mut sub = conn.events(pb::EventsRequest { since: Some(0), as_user: Some("dave".into()), ..Default::default() }).unwrap();
    assert_eq!(sub.started.user, USER, "the sandbox's user, not the one it claims");
    let got = stream_events(&sub.until(Duration::from_secs(10), |r| {
        let es = stream_events(r);
        es.iter().any(|e| e.kind == "wrote") && es.iter().filter(|e| e.kind == "begun").count() >= 2
    }));
    let by = |owner: &str| got.iter().filter(|e| e.work.as_ref().is_some_and(|w| w.owner == owner)).map(|e| e.kind.as_str()).collect::<Vec<_>>();
    assert_eq!(by("dave"), ["begun"], "another owner's open work: only that it began: {got:#?}");
    let mine = by(USER);
    assert!(mine.starts_with(&["begun"]) && mine.contains(&"read") && mine.contains(&"wrote"), "{mine:?} in {got:#?}");
    drop(sub);
    let logged = w.logged(1, |r| r["kind"] == "grpc" && r["method"] == "/mascc.v1.Mascc/Events");
    assert!(!logged.is_empty() && logged.iter().all(|r| r["sandbox"] == SANDBOX && r["user"] == USER), "{logged:#?}");
}

/// The server's resident memory, in KiB (`ps`).
fn rss_kib(pid: u32) -> i64 {
    let o = std::process::Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]).output().expect("ps");
    String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or_else(|_| panic!("no rss for {pid}"))
}

/// `n` events (an observed read each) on a fresh server, with a subscriber that reads nothing from the start when
/// `stalled`, and a hook timed every 500 events: the server's memory at the end (KiB), the hooks' times, and what the
/// subscriber got (its events before the gap, and whether there was one) when it reads at last.
fn events_through(n: usize, stalled: bool) -> (i64, Vec<f64>, Option<(usize, bool)>) {
    let sb = Sandbox::new();
    let s = Server::start(&sb, &["--tick", "20"]);
    let pid = s.child.id();
    let g = s.grpc();
    // A git worktree whatever the run's kind: this is about the server, and a clone would publish at each of the
    // 10,000 observations (MASCC_TEST_PUBLISH_INTERVAL_MS=0).
    let txn = g.begin(&sb.add_worktree_from("mem", "main"), "alice", "s-alice");
    let hooks = ClaudeAgent::new(&sb, "s-bob", sb.wt("b"));
    hooks.start();
    let slow = GrpcConn::open_with_window(&s.socket, 512);
    let mut sub = stalled.then(|| slow.events(pb::EventsRequest { coalesce_ms: Some(0), kinds: vec!["read".into()], ..Default::default() }).unwrap());
    let mut hook_ms = vec![];
    for i in 0..n {
        g.observe(&txn, read_of(if i % 2 == 0 { "src/app.py" } else { "README.md" }, None)).expect("observe");
        if i % 500 == 0 {
            hook_ms.extend(timed_reads(&hooks, 1));
        }
    }
    let rss = rss_kib(pid);
    let got = sub.as_mut().map(|sub| {
        let got = sub.until(Duration::from_secs(30), |r| r.iter().any(|m| matches!(m.kind, Some(pb::events_response::Kind::Gap(_)))));
        (stream_events(&got).len(), got.iter().any(|m| matches!(m.kind, Some(pb::events_response::Kind::Gap(_)))))
    });
    (rss, hook_ms, got)
}

#[test]
fn a_stalled_subscriber_costs_bounded_memory_through_10000_events_and_no_hook_waits() {
    // spec/grpc.md "A slow subscriber": what a subscriber that reads nothing costs the server is its buffer (1000
    // events by default) and its HTTP/2 window, however many events come after; then it gets its gap and the server
    // forgets it. Two fresh servers through the same 10,000 events, one with a subscriber stalled from the start: the
    // stalled one may cost at most a few MiB more, and its hooks run as fast.
    const N: usize = 10_000;
    let (rss_alone, alone, _) = events_through(N, false);
    let (rss_with, with, got) = events_through(N, true);
    let (m0, m1) = (median(alone), median(with.clone()));
    let (n, gap) = got.expect("the subscriber's events");
    println!("after {N} events: server rss {rss_alone} KiB alone, {rss_with} KiB with a stalled subscriber ({:+} KiB); hook median {m0:.1} ms alone, {m1:.1} ms with it (max {:.1}); it got {n} events, then {}", rss_with - rss_alone, with.iter().cloned().fold(0.0, f64::max), if gap { "its gap" } else { "no gap" });
    assert!(rss_with - rss_alone <= 8 * 1024, "a stalled subscriber cost the server {} KiB over {N} events", rss_with - rss_alone);
    assert!(m1 < m0 * 2.0 + 50.0, "a stalled subscriber slowed the hooks: {m0:.1} ms → {m1:.1} ms");
    assert!(gap, "a gap after {n} events (its buffer of 1000 overflowed)");
    assert!((1000..=1100).contains(&n), "{n} events before the gap: its buffer of 1000 and what its window of 512 bytes let through");
}

/// A look at a peer's unlanded changes is a dirty read: `peeked`, opt-in, with the peer's work and task, what was seen and
/// how (spec/grpc.md "Events").
#[test]
fn a_look_at_unlanded_code_is_a_peeked_event_only_when_asked_for() {
    const GEOMETRY: &str = "def area(width, height):\n    return width * height\n";
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/geometry.py", GEOMETRY), ("README.md", "# demo\n")]));
    let alice = ClaudeAgent::new(&sb, "s-alice", sb.wt("a")).env(env::AGENT, "alice").env(env::TASK, "it_area");
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("b")).env(env::AGENT, "bob").env(env::TASK, "it_report");
    alice.write("src/geometry.py", &GEOMETRY.replace("area(width, height)", "area(width, height, unit)"));
    bob.read("README.md");
    bob.bash("mascc diff --uncommitted area", || sb.mascc(&argv![cmd::PEEK, "area"], sb.wt("b")).stdout);
    // Not in a stream that names no kinds.
    assert!(!kinds(&events(&sb, &[])).contains(&"peeked".to_string()));
    let peeked = events(&sb, &["--kinds", "peeked"]);
    assert_eq!(peeked.len(), 1, "{peeked:#?}");
    let e = &peeked[0];
    let alices = events(&sb, &["--kinds", "begun", "--task", "it_area"]);
    assert_eq!(alices.len(), 1, "{alices:#?}");
    assert_eq!((e["work"]["agent"].as_str(), e["work"]["task"].as_str()), (Some("bob"), Some("it_report")), "the reader's work: {e}");
    assert_eq!(e["peer"], alices[0]["work"]["txn"], "{e}");
    assert_eq!((e["peerTask"].as_str(), e["path"].as_str(), e["symbol"].as_str(), e["via"].as_str()), (Some("it_area"), Some("src/geometry.py"), Some("area"), Some("peek")), "{e}");
    assert!(e["revision"].as_i64().unwrap() <= store_revision(&sb));
    // A replay from just before it has it again; from it, not.
    let rev = e["revision"].as_i64().unwrap();
    assert_eq!(events(&sb, &["--kinds", "peeked", "--since", &(rev - 1).to_string()]).len(), 1);
    assert_eq!(events(&sb, &["--kinds", "peeked", "--since", &rev.to_string()]).len(), 0);
    // The text names the peer and what was read.
    let text = sb.mascc(&["events", "--kinds", "peeked"], &sb.main);
    assert!(text.stdout.contains(&format!("read txn #{}'s unlanded area in src/geometry.py", e["peer"])), "{}", text.stdout);
    // Over gRPC: in `fields`.
    let s = Server::start(&sb, &["--tick", "20"]);
    let g = s.grpc();
    let mut sub = g.events(pb::EventsRequest { since: Some(0), kinds: vec!["peeked".into()], ..Default::default() }).unwrap();
    let seen = stream_events(&sub.take(1, Duration::from_secs(10)));
    let f = seen[0].fields.as_ref().expect("fields");
    assert!(matches!(f.fields.get("peerTask").and_then(|v| v.kind.clone()), Some(prost_types::value::Kind::StringValue(t)) if t == "it_area"), "{seen:#?}");
}

/// `also`: the default kinds and these (spec/grpc.md "Events" Filters). The test compares with the stream that names no
/// kinds instead of listing the default kinds, so that a default kind added later must reach the `also` subscriber too.
#[test]
fn the_defaults_plus_an_opt_in_kind_are_every_default_kind_and_it() {
    const GEOMETRY: &str = "def area(width, height):\n    return width * height\n";
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/geometry.py", GEOMETRY), ("README.md", "# demo\n")]));
    let alice = ClaudeAgent::new(&sb, "s-alice", sb.wt("a")).env(env::AGENT, "alice").env(env::TASK, "it_area");
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("b")).env(env::AGENT, "bob").env(env::TASK, "it_report");
    bob.read("README.md");
    alice.write("src/geometry.py", &GEOMETRY.replace("area(width, height)", "area(width, height, unit)"));
    alice.edit("README.md", "# demo", "# demo, by alice");
    bob.bash("mascc diff --uncommitted area", || sb.mascc(&argv![cmd::PEEK, "area"], sb.wt("b")).stdout);
    let key = |es: &[Value]| -> Vec<(i64, String)> { es.iter().map(|e| (e["revision"].as_i64().unwrap(), e["kind"].as_str().unwrap().to_string())).collect() };
    let plain = events(&sb, &["--coalesce", "0"]);
    let more = events(&sb, &["--coalesce", "0", "--also", "peeked"]);
    let plain_kinds: BTreeSet<String> = kinds(&plain).into_iter().collect();
    assert!(plain_kinds.len() >= 3 && !plain_kinds.contains("peeked"), "several default kinds: {plain_kinds:?}");
    // Every event of the default stream, and the peek: nothing else.
    let without_peeks: Vec<Value> = more.iter().filter(|e| e["kind"] != "peeked").cloned().collect();
    assert_eq!(key(&without_peeks), key(&plain), "{more:#?}");
    assert_eq!(kinds(&more).iter().filter(|k| *k == "peeked").count(), 1, "{more:#?}");
    // `--kinds` and `--also` together: those and these; an unknown kind in `--also` is wrong usage.
    assert_eq!(kinds(&events(&sb, &["--kinds", "begun", "--also", "peeked"])), ["begun", "begun", "peeked"]);
    assert_eq!(sb.mascc(&["events", "--also", "exploded"], &sb.main).code, 1);

    // Over gRPC: `started.kinds` is the default stream's and peeked; the events are the same as the CLI's.
    let s = Server::start(&sb, &["--tick", "20"]);
    let g = s.grpc();
    let mut d = g.events(pb::EventsRequest { since: Some(0), coalesce_ms: Some(0), ..Default::default() }).unwrap();
    let mut a = g.events(pb::EventsRequest { since: Some(0), coalesce_ms: Some(0), also: vec!["peeked".into()], ..Default::default() }).unwrap();
    let defaults = d.started.kinds.clone();
    assert!(!defaults.is_empty() && !defaults.contains(&"peeked".to_string()), "{:?}", d.started);
    let mut with: Vec<String> = defaults.iter().cloned().chain(["peeked".to_string()]).collect();
    with.sort();
    let mut got = a.started.kinds.clone();
    got.sort();
    assert_eq!(got, with, "{:?}", a.started);
    for k in &plain_kinds {
        assert!(defaults.contains(k), "{k} is in the default stream, so in started.kinds: {defaults:?}");
    }
    let seen = stream_events(&a.take(more.len(), Duration::from_secs(10)));
    assert_eq!(seen.iter().map(|e| (e.revision, e.kind.clone())).collect::<Vec<_>>(), key(&more), "{seen:#?}");
    assert_eq!(stream_events(&d.take(plain.len(), Duration::from_secs(10))).len(), plain.len());
    // An unknown kind in `also` is invalid, as in `kinds`.
    let bad = g.events(pb::EventsRequest { also: vec!["exploded".into()], ..Default::default() }).err().expect("invalid");
    assert_eq!(bad.code(), "invalid");
    // Attention off: no read or wrote in what it carries.
    let off = g.events(pb::EventsRequest { attention: Some("off".into()), also: vec!["peeked".into()], ..Default::default() }).unwrap();
    assert!(off.started.kinds.contains(&"peeked".to_string()) && !off.started.kinds.iter().any(|k| k == "read" || k == "wrote"), "{:?}", off.started);
}
