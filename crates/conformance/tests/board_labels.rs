//! The board: labels and compare-and-set (spec/board.md §3.5, §4.2). Every test skips while `mascc board serve` is
//! not built (src/board.rs).

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;
use std::collections::HashMap;

fn set(item: &str, kv: &[(&str, &str)]) -> pb::LabelRequest {
    pb::LabelRequest { item: item.into(), set: kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), ..Default::default() }
}

fn expect_value(key: &str, value: &str) -> pb::LabelExpectation {
    pb::LabelExpectation { key: key.into(), expect: Some(pb::label_expectation::Expect::Value(value.into())) }
}

fn expect_unset(key: &str) -> pb::LabelExpectation {
    pb::LabelExpectation { key: key.into(), expect: Some(pb::label_expectation::Expect::Unset(true)) }
}

fn labels_of(i: &pb::Item) -> HashMap<String, String> {
    i.labels.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

fn map(kv: &[(&str, &str)]) -> HashMap<String, String> {
    kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// board.md §3.5, §8.2: `Label` sets and removes labels in one write (one revision, one `item.labeled`), one value per
/// key.
#[test]
fn label_sets_and_removes_in_one_write() {
    let b = board_or_skip!();
    let me = b.person();
    let it = me.post("dev", pb::ItemDraft { labels: [("a".to_string(), "1".to_string())].into(), ..note("x") }).expect("post").item.expect("item");
    assert_eq!(labels_of(&it), map(&[("a", "1")]), "labels on a post");
    let cursor = me.now().cursor;
    let r = me.label(pb::LabelRequest { unset: vec!["a".into()], ..set(&it.id, &[("b", "2"), ("c", "")]) }).expect("label");
    assert_eq!(labels_of(r.item.as_ref().expect("item")), map(&[("b", "2"), ("c", "")]), "an empty value is a value");
    let events = me.events_after(&cursor);
    assert_eq!(types_of(&events), vec![ev::ITEM_LABELED.to_string()], "one write, one event");
    assert_eq!(events[0].revision, header(&r.header).revision);
    me.label(set(&it.id, &[("b", "3")])).expect("label");
    assert_eq!(labels_of(&me.root(&it.id)), map(&[("b", "3"), ("c", "")]), "one value per key");
}

/// board.md §3.5: keys `[a-z0-9][a-z0-9._/-]*` of at most 64 bytes, values of at most 256 bytes without line breaks,
/// else `invalid` reason `label`; at most 32 labels per item, else `invalid` reason `too-large`; nothing of a refused
/// write is applied.
#[test]
fn label_keys_values_and_count_are_checked() {
    let b = board_or_skip!();
    let me = b.person();
    let it = me.say("dev", "x");
    let k64 = "k".repeat(64);
    let v256 = "é".repeat(128);
    assert!(me.label(set(&it.id, &[("a.b_c/d-e9", "v"), (k64.as_str(), v256.as_str())])).is_ok());
    let k65 = "k".repeat(65);
    let v257 = format!("{v256}x");
    for (k, v) in [("A", "v"), ("-a", "v"), ("a b", "v"), ("", "v"), (k65.as_str(), "v"), ("a", "line\nbreak"), ("a", "cr\r"), ("a", v257.as_str())] {
        let r = me.label(set(&it.id, &[(k, v)]));
        assert_fails(r, "invalid", "label");
    }
    assert_eq!(me.root(&it.id).labels.len(), 2, "nothing of a refused write is applied");
    let many: Vec<(String, String)> = (0..30).map(|i| (format!("n{i}"), "v".to_string())).collect();
    let many: Vec<(&str, &str)> = many.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert!(me.label(set(&it.id, &many)).is_ok(), "32 labels");
    let r = me.label(set(&it.id, &[("one-too-many", "v")]));
    assert_fails(r, "invalid", "too-large");
    assert_eq!(me.root(&it.id).labels.len(), 32, "nothing applied");
}

/// board.md §3.5: the `mascc.` prefix is reserved: setting or removing such a label, on a post or by `Label`, fails
/// `invalid` reason `reserved-label`.
#[test]
fn the_mascc_prefix_is_reserved() {
    let b = board_or_skip!();
    let me = b.person();
    let draft = pb::ItemDraft { labels: [("mascc.task".to_string(), "done".to_string())].into(), ..note("x") };
    assert_fails(me.post("dev", draft), "invalid", "reserved-label");
    let it = me.say("dev", "x");
    assert_fails(me.label(set(&it.id, &[("mascc.anything", "v")])), "invalid", "reserved-label");
    assert_fails(me.label(pb::LabelRequest { item: it.id.clone(), unset: vec!["mascc.holder".into()], ..Default::default() }), "invalid", "reserved-label");
    // `mascc` without the dot is an ordinary key.
    assert!(me.label(set(&it.id, &[("masccx", "v")])).is_ok());
}

/// board.md §3.5, §4.2: a `Label` with expectations is a compare-and-set: all hold, it applies; any fails, the whole
/// write fails `conflict` reason `label-mismatch` with the current labels, and nothing is applied.
#[test]
fn label_expectations_are_all_or_nothing() {
    let b = board_or_skip!();
    let me = b.person();
    let it = me.post("dev", pb::ItemDraft { labels: map(&[("a", "1"), ("b", "2")]).into_iter().collect(), ..note("x") }).expect("post").item.expect("item");
    let ok = pb::LabelRequest { expect: vec![expect_value("a", "1"), expect_unset("z")], ..set(&it.id, &[("a", "2")]) };
    assert!(me.label(ok).is_ok(), "both expectations hold");
    let before = me.now();
    let bad = pb::LabelRequest { expect: vec![expect_value("a", "2"), expect_unset("b")], ..set(&it.id, &[("a", "3"), ("c", "new")]) };
    let f = assert_fails(me.label(bad), "conflict", "label-mismatch");
    assert_eq!(f.error.labels.get("a").map(String::as_str), Some("2"), "the current labels: {f:?}");
    assert_eq!(f.error.labels.get("b").map(String::as_str), Some("2"), "{f:?}");
    assert_eq!(labels_of(&me.root(&it.id)), map(&[("a", "2"), ("b", "2")]), "nothing applied");
    assert!(me.events_after(&before.cursor).is_empty(), "no event");
    // An expectation of a value on an unset key fails too.
    let bad = pb::LabelRequest { expect: vec![expect_value("z", "")], ..set(&it.id, &[("z", "1")]) };
    assert_fails(me.label(bad), "conflict", "label-mismatch");
}

/// board.md §3.5, §4.2: of concurrent compare-and-sets on one key, exactly one wins; the losers are told the winner's
/// value.
#[test]
fn concurrent_label_cas_has_one_winner() {
    let b = board_or_skip!();
    let me = b.person();
    let it = me.say("dev", "who takes it?");
    let n = 8;
    let agents: Vec<Board> = (0..n).map(|i| b.agent(&format!("a{i}"))).collect();
    let results = at_once(n, |i| {
        let req = pb::LabelRequest { expect: vec![expect_unset("taker")], ..set(&it.id, &[("taker", &format!("a{i}"))]) };
        agents[i].label(req)
    });
    let winners: Vec<usize> = results.iter().enumerate().filter(|(_, r)| r.is_ok()).map(|(i, _)| i).collect();
    assert_eq!(winners.len(), 1, "exactly one wins: {results:?}");
    let won = format!("a{}", winners[0]);
    for r in results.into_iter().filter(|r| r.is_err()) {
        let f = assert_fails(r, "conflict", "label-mismatch");
        assert_eq!(f.error.labels.get("taker"), Some(&won), "{f:?}");
    }
    assert_eq!(me.root(&it.id).labels.get("taker"), Some(&won));
}

/// board.md §4.2: `if_revision` on a label write fails `conflict` reason `revision` with the item's revision now.
#[test]
fn label_with_a_stale_revision_conflicts() {
    let b = board_or_skip!();
    let me = b.person();
    let it = me.say("dev", "x");
    let now = me.label(set(&it.id, &[("a", "1")])).expect("label").item.expect("item");
    let f = assert_fails(me.label(pb::LabelRequest { if_revision: Some(it.revision), ..set(&it.id, &[("a", "2")]) }), "conflict", "revision");
    assert_eq!(f.error.current_revision, Some(now.revision), "{f:?}");
    assert!(me.label(pb::LabelRequest { if_revision: Some(now.revision), ..set(&it.id, &[("a", "2")]) }).is_ok());
}

/// board.md §3.5, §5.3: the board keeps `mascc.task` (the state as a word: `ready`, `waiting`, `claimed`, ...) and
/// `mascc.holder` on every task root, in the write of each transition, so that a label filter finds tasks by state.
#[test]
fn the_board_keeps_mascc_task_and_mascc_holder() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let fx = b.agent("fx");
    let a = me.new_task("dev", "a", &[]);
    let w = me.new_task("dev", "waits on a", &[&a.id]);
    assert_eq!(a.labels.get("mascc.task").map(String::as_str), Some("ready"), "{:?}", a.labels);
    assert_eq!(w.labels.get("mascc.task").map(String::as_str), Some("waiting"), "{:?}", w.labels);
    assert!(!a.labels.contains_key("mascc.holder"));
    let c = fx.hold(&a.id);
    let held = me.root(&a.id);
    assert_eq!(held.labels.get("mascc.task").map(String::as_str), Some("claimed"));
    assert_eq!(held.labels.get("mascc.holder"), Some(&fx.name()), "the holder's actor name");
    let req = pb::ListTasksRequest { labels: vec!["mascc.task=claimed".into()], ..Default::default() };
    let found: Vec<String> = me.list_tasks(req).expect("ListTasks").tasks.into_iter().map(|t| t.id).collect();
    assert_eq!(found, vec![a.id.clone()], "one label filter finds tasks by state");
    fx.release(&a.id, c.token).expect("release");
    let back = me.root(&a.id);
    assert_eq!(back.labels.get("mascc.task").map(String::as_str), Some("ready"));
    assert!(!back.labels.contains_key("mascc.holder"), "no holder, no label: {:?}", back.labels);
    me.complete(&a.id, None).expect("complete");
    assert_eq!(me.root(&a.id).labels.get("mascc.task").map(String::as_str), Some("done"));
    assert_eq!(me.root(&w.id).labels.get("mascc.task").map(String::as_str), Some("ready"), "readied in the same write");
}

/// board.md §5.3: a terminal task's labels never change (`terminal`, naming the state); other items' labels still do.
#[test]
fn a_terminal_tasks_labels_are_immutable() {
    let b = board_or_skip!("core", "tasks");
    let me = b.person();
    let t = me.new_task("dev", "t", &[]);
    me.cancel(&t.id).expect("cancel");
    let f = assert_fails(me.label(set(&t.id, &[("a", "1")])), "terminal", "");
    assert_eq!(f.error.state.as_deref(), Some("canceled"), "{f:?}");
    let r = me.answer(&t.id, "a reply is still allowed");
    assert!(me.label(set(&r.id, &[("a", "1")])).is_ok(), "a reply in the thread is not the task");
}
