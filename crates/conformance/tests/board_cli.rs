//! The board's command line where it reads the log and threads (spec/cli.md `mascc board`, `mascc task get`): `tail`
//! from the log's start, wake events that name their actor, a thread read after an item. Every test skips while
//! `mascc board serve` is not built (src/board.rs).

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;
use serde_json::Value;
use std::io::BufRead;
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn json_out(o: &std::process::Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

/// Run `mascc board tail <args>` until `done` holds for the lines read so far (or 20 s), stop it, and give its lines.
fn tail_until(b: &BoardServer, args: &[&str], done: impl Fn(&[String]) -> bool) -> Vec<String> {
    let mut argv = vec!["board", "tail"];
    argv.extend(args);
    let mut child = b.cli_spawn(&argv);
    let out = child.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for l in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    let (mut lines, until) = (vec![], Instant::now() + Duration::from_secs(20));
    while !done(&lines) {
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(l) => lines.push(l),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let o = child.wait_with_output().expect("tail");
    assert!(done(&lines), "tail {args:?} gave {lines:#?}; stderr: {}", String::from_utf8_lossy(&o.stderr));
    lines
}

fn events_of(lines: &[String]) -> Vec<Value> {
    lines.iter().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter_map(|v| v.get("event").cloned()).collect()
}

/// cli.md `mascc board`, board.md §8.3: `tail --from-start` (and `--cursor start`) replays the log from its first
/// event, the events written before the tail began among them, in order; `--from-start` with `--cursor` is wrong
/// usage, and `Wait` from `start` gives the same first events.
#[test]
fn tail_from_start_replays_from_the_first_event() {
    let b = board_or_skip!("core");
    let me = b.person();
    let (one, two) = (me.say("dev", "one"), me.say("dev", "two"));
    let first = me.events_after("start");
    assert!(first.first().is_some_and(|e| e.revision <= one.revision), "the log from its start: {first:?}");
    let p = b.project.clone();
    let has_both = |l: &[String]| events_of(l).iter().any(|e| e["subject"] == two.id.as_str());
    for start in [&["--from-start"][..], &["--cursor", "start"][..]] {
        let mut args = vec!["--project", &p, "--json"];
        args.extend(start);
        let lines = tail_until(&b, &args, has_both);
        let started: Value = serde_json::from_str(&lines[0]).expect("json");
        assert_eq!(started["started"]["fromCurrent"], false, "{lines:?}");
        let events = events_of(&lines);
        assert_eq!(events[0]["id"], first[0].id.as_str(), "the first event of the log comes first: {lines:#?}");
        let subjects: Vec<&str> = events.iter().filter(|e| e["type"] == ev::ITEM_POSTED).filter_map(|e| e["subject"].as_str()).collect();
        assert_eq!(subjects, [one.id.as_str(), two.id.as_str()], "{lines:#?}");
    }
    let o = b.cli(&["board", "tail", "--from-start", "--cursor", &one.id, "--project", &p]);
    assert_eq!(o.status.code(), Some(2), "{}", String::from_utf8_lossy(&o.stderr));
}

/// cli.md `mascc board`: a `wake.created` event in `tail --json` names the actor it wakes (`wake.actor`), and its
/// text line does too.
#[test]
fn a_wake_event_in_tail_names_its_actor() {
    let b = board_or_skip!("core", "inbox");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    fx.post("dev", draft_to("ask", "stuck", &[gx.actor()])).expect("ask");
    let p = b.project.clone();
    let lines = tail_until(&b, &["--from-start", "--type", "wake.created", "--project", &p, "--json"], |l| !events_of(l).is_empty());
    let w = &events_of(&lines)[0]["wake"];
    assert_eq!(w["actor"]["profile"], "gx", "{lines:#?}");
    assert_eq!(w["actor"]["principal"], fx.actor().principal.as_str(), "{lines:#?}");
    let lines = tail_until(&b, &["--from-start", "--type", "wake.created", "--project", &p], |l| l.iter().any(|l| l.starts_with("wake.created")));
    let line = lines.iter().find(|l| l.starts_with("wake.created")).expect("a wake");
    assert!(line.contains(&format!("for gx via {}", fx.actor().principal)), "{line}");
}

/// cli.md `mascc task get`: `--thread --since <item>` prints only the thread's items after that one (named by id,
/// short key or seq), not the task's text; `board read --thread --after <item>` does the same through `Read`.
#[test]
fn a_thread_read_since_an_item_has_only_the_later_items() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let t = me.new_task("dev", "long brief", &[]);
    let r1 = me.answer(&t.id, "first reply");
    let r2 = me.answer(&t.id, "second reply");
    let r3 = me.answer(&t.id, "third reply");
    let p = b.project.clone();
    let seq = r1.seq.to_string();
    for since in [r1.id.as_str(), r1.short_key.as_str(), seq.as_str()] {
        let v = json_out(&b.cli(&["task", "get", &t.id, "--thread", "--since", since, "--project", &p, "--json"]));
        let ids: Vec<&str> = v["items"].as_array().expect("items").iter().filter_map(|i| i["id"].as_str()).collect();
        assert_eq!(ids, [r2.id.as_str(), r3.id.as_str()], "--since {since}: {v}");
        assert_eq!(v["since"], r1.seq, "{v}");
        assert_eq!(v["task"]["id"], t.id.as_str(), "{v}");
    }
    let o = b.cli(&["task", "get", &t.id, "--thread", "--since", &r2.id, "--project", &p]);
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success() && text.contains("third reply") && !text.contains("second reply") && !text.contains("first reply"), "{text}");
    // The task's line, but not its text again.
    assert!(text.lines().next().is_some_and(|l| l.contains(&t.id)) && text.matches("long brief").count() <= 1, "{text}");

    let o = b.cli(&["task", "get", &t.id, "--thread", "--since", "no-such-item", "--project", &p, "--json"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(json_out(&o)["error"]["code"], "not-found");
    let o = b.cli(&["task", "get", &t.id, "--since", &r1.id, "--project", &p]);
    assert_eq!(o.status.code(), Some(2), "--since needs --thread");

    let v = json_out(&b.cli(&["board", "read", "--thread", &t.id, "--after", &r1.id, "--project", &p, "--json"]));
    let ids: Vec<&str> = v["items"].as_array().expect("items").iter().filter_map(|i| i["id"].as_str()).collect();
    assert_eq!(ids, [r2.id.as_str(), r3.id.as_str()], "{v}");
}
