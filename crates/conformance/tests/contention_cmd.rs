//! Conformance: `mascc contention` per symbol: the files and symbols of
//! active work with more than one writer, or a reader and a writer; who and since when; hottest first; ended work only
//! with --all. (log has the file-level classification, --since and --exit-code.)

use mascc_conformance::anomaly_kit::read_lines;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "def foo(a):\n    return a * 2\n\n\ndef bar(b):\n    return b + 1\n\n\ndef baz(c):\n    return c - 1\n"),
    ("src/other.py", "X = 1\n"),
];

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

fn sessions(list: &Value) -> Vec<String> {
    list.as_array().unwrap().iter().map(|w| w["session_id"].as_str().unwrap().to_string()).collect()
}

// TS: 'files and symbols, with writers, readers and since when, hottest first'
#[test]
fn files_and_symbols_with_writers_readers_and_since_when_hottest_first() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b", "c"]));
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b"));
    let carol = ClaudeAgent::new(&sb, "carol", sb.wt("c"));
    alice.edit("src/app.py", "return a * 2", "return a * 3"); // foo
    bob.edit("src/app.py", "return a * 2", "return a * 4"); // foo
    read_lines(&carol, "src/app.py", 5, 2); // bar only
    alice.edit("src/app.py", "return b + 1", "return b + 2"); // bar
    carol.edit("src/other.py", "X = 1", "X = 2"); // nobody else
    let entries = sb.json(cmd::CONTENTION, &sb.main);
    let entries = entries.as_array().unwrap();
    let key = |e: &Value| match e["symbol"].as_str() {
        Some(s) => format!("{}:{}:{s}", e["kind"].as_str().unwrap(), e["path"].as_str().unwrap()),
        None => format!("{}:{}", e["kind"].as_str().unwrap(), e["path"].as_str().unwrap()),
    };
    assert_eq!(entries.iter().map(key).collect::<Vec<_>>(), ["file:src/app.py", "symbol:src/app.py:foo", "symbol:src/app.py:bar"]);
    let (file, foo, bar) = (&entries[0], &entries[1], &entries[2]);
    assert_eq!((sessions(&file["writers"]), sessions(&file["readers"])), (vec!["alice".to_string(), "bob".into()], vec!["carol".to_string()]));
    assert_eq!(file["heat"], 5);
    let mut foo_writers = sessions(&foo["writers"]);
    foo_writers.sort();
    assert_eq!(
        json!([foo_writers, foo["readers"].as_array().unwrap().len(), foo["heat"]]),
        json!([["alice", "bob"], 0, 4])
    );
    assert_eq!(json!([sessions(&bar["writers"]), sessions(&bar["readers"]), bar["heat"]]), json!([["alice"], ["carol"], 3]));
    let bob_w = foo["writers"].as_array().unwrap().iter().find(|w| w["session_id"] == "bob").unwrap();
    assert_eq!(foo["since"], bob_w["since"], "contended since bob wrote it");
    assert!(foo["writers"].as_array().unwrap().iter().all(|w| w["txn_id"].as_i64().unwrap() > 0));
    assert!(!entries.iter().any(|e| e["symbol"] == "baz"), "nobody touched baz");

    let text = sb.mascc(cmd::CONTENTION, &sb.main).stdout;
    assert!(re(r"^src/app\.py {2}2 writers, 1 reader, since \d\d:\d\d:\d\d \(just now|\d+ s ago\)").is_match(&text), "{text}");
    assert!(re(r"(?m)^src/app\.py: foo {2}2 writers, since ").is_match(&text), "{text}");
    assert!(re(r"(?m)^src/app\.py: bar {2}1 writer, 1 reader, since ").is_match(&text), "{text}");
    let base = sb.wt("c").file_name().unwrap().to_str().unwrap().to_string();
    assert!(re(&format!(r"\n {{2}}reader {{2}}carol\s+{}\(c\) {{2}}txn #\d+ {{2}}since ", regex::escape(&base))).is_match(&text), "{text}");
}

// TS: 'only active work: an aborted writer drops out; --all shows it again'
#[test]
fn only_active_work_an_aborted_writer_drops_out_all_shows_it_again() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    ClaudeAgent::new(&sb, "alice", sb.wt("a")).edit("src/app.py", "return a * 2", "return a * 3");
    ClaudeAgent::new(&sb, "bob", sb.wt("b")).edit("src/app.py", "return a * 2", "return a * 4");
    assert_eq!(sb.json(cmd::CONTENTION, &sb.main).as_array().unwrap().len(), 2);
    assert_eq!(sb.mascc(cmd::DROP, sb.wt("b")).code, 0);
    let text = sb.mascc(cmd::CONTENTION, &sb.main).stdout;
    assert!(re(r"^no contention among active work").is_match(&text), "{text}");
    let all = sb.json(&argv![cmd::CONTENTION, "--all"], &sb.main);
    let pairs: Vec<Value> = all.as_array().unwrap().iter().map(|e| json!([e["kind"], e["symbol"]])).collect();
    assert_eq!(pairs, vec![json!(["file", null]), json!(["symbol", "foo"])]);
}
