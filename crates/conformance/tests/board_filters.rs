//! The board: the filters of `Read` and `Threads` (spec/board.md §8.6): by label, ref, author and kind, and for
//! `Threads` by the root's task state; over the wire and from `mascc board read|threads`. Every test skips while
//! `mascc board serve` is not built (src/board.rs).

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;

fn draft(text: &str, labels: &[(&str, &str)], refs: &[(&str, &str)]) -> pb::ItemDraft {
    pb::ItemDraft {
        text: text.into(),
        labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        refs: refs.iter().map(|(k, v)| pb::Ref { kind: k.to_string(), value: v.to_string(), repo: None }).collect(),
        ..Default::default()
    }
}

fn ids(items: &[pb::Item]) -> Vec<&str> {
    items.iter().map(|i| i.id.as_str()).collect()
}

fn roots(ts: &[pb::ThreadSummary]) -> Vec<String> {
    let mut v: Vec<String> = ts.iter().map(|t| t.root.as_ref().expect("a root").id.clone()).collect();
    v.sort();
    v
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn read(b: &Board, f: impl FnOnce(&mut pb::ReadRequest)) -> pb::ReadResponse {
    let mut req = pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), ..Default::default() };
    f(&mut req);
    b.read(req).expect("Read")
}

fn threads(b: &Board, f: impl FnOnce(&mut pb::ThreadsRequest)) -> pb::ThreadsResponse {
    let mut req = pb::ThreadsRequest { channel: "dev".into(), ..Default::default() };
    f(&mut req);
    b.ok("Threads", |mut s| async move { s.threads(req).await })
}

/// board.md §8.6: `Read` keeps the items every given filter matches: labels and refs all, authors and kinds one;
/// `limit` and `more` count the matches.
#[test]
fn read_filters_by_label_ref_author_and_kind() {
    let b = board_or_skip!();
    let me = b.person();
    let fx = b.agent("fx");
    let a = me.post("dev", draft("a", &[("epic", "board")], &[("file", "src/a.rs")])).expect("post").item.expect("item");
    let r = me.post("dev", draft("r", &[("epic", "board"), ("resolved", "yes")], &[("url", "https://x.test/1")])).expect("post").item.expect("item");
    let c = fx.post("dev", draft("c", &[("sync.slack", "C1:17.2")], &[])).expect("post").item.expect("item");
    me.post("ops", draft("elsewhere", &[("epic", "board")], &[])).expect("post");
    let ask = me
        .reply(&r.id, pb::ItemDraft { message_kind_name: "ask".into(), ..draft("an ask", &[("epic", "board")], &[]) })
        .expect("reply")
        .item
        .expect("item");

    let got = read(&me, |q| q.labels = vec!["epic=board".into()]);
    assert_eq!(ids(&got.items), vec![&a.id, &r.id, &ask.id], "key=value, in this channel, in seq order");
    let got = read(&me, |q| q.labels = vec!["epic=board".into(), "resolved".into()]);
    assert_eq!(ids(&got.items), vec![&r.id], "all labels must match; `key` is any value");
    let got = read(&me, |q| q.labels = vec!["sync.slack=C1:17.2".into()]);
    assert_eq!(ids(&got.items), vec![&c.id], "a bridge's external id");
    let got = read(&me, |q| q.refs = vec!["url:https://x.test/1".into()]);
    assert_eq!(ids(&got.items), vec![&r.id], "kind:value, the value holding ':'");
    let got = read(&me, |q| q.refs = vec!["file".into()]);
    assert_eq!(ids(&got.items), vec![&a.id], "a kind alone");
    let got = read(&me, |q| q.authors = vec![fx.name()]);
    assert_eq!(ids(&got.items), vec![&c.id], "by name, as Wait's authors");
    let got = read(&me, |q| q.authors = vec![me.name()]);
    assert_eq!(ids(&got.items), vec![&a.id, &r.id, &ask.id], "exactly: the person is not their agent");
    let got = read(&me, |q| q.kinds = vec!["ask".into()]);
    assert_eq!(ids(&got.items), vec![&ask.id], "a message kind");
    let got = read(&me, |q| {
        q.labels = vec!["epic=board".into()];
        q.limit = Some(2);
    });
    assert_eq!((ids(&got.items), got.more), (vec![r.id.as_str(), ask.id.as_str()], true), "the newest matches, more of them");
    let got = read(&me, |q| {
        q.labels = vec!["epic".into()];
        q.after = Some(a.id.clone());
    });
    assert_eq!(ids(&got.items), vec![&r.id, &ask.id], "after a cursor");
    let got = read(&me, |q| {
        q.scope = Some(pb::read_request::Scope::Thread(r.id.clone()));
        q.kinds = vec!["ask".into()];
    });
    assert_eq!(ids(&got.items), vec![&ask.id], "a thread's read filters too");

    let bad = |f: fn(&mut pb::ReadRequest)| {
        let mut req = pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), ..Default::default() };
        f(&mut req);
        me.read(req)
    };
    assert_fails(bad(|q| q.labels = vec!["=x".into()]), "invalid", "field");
    assert_fails(bad(|q| q.refs = vec![":x".into()]), "invalid", "field");
    assert_fails(bad(|q| q.labels = (0..33).map(|i| format!("k{i}")).collect()), "invalid", "too-large");
    assert_fails(bad(|q| q.authors = vec!["not a name!".into()]), "invalid", "");
}

/// board.md §8.6: `Threads` filters on the thread's root, and by the root's task state.
#[test]
fn threads_filter_on_the_root_and_its_task_state() {
    let b = board_or_skip!();
    let me = b.person();
    let open = me.post("dev", draft("a comment", &[("resolved", "no")], &[("file", "src/a.rs")])).expect("post").item.expect("item");
    let done = me.post("dev", draft("another", &[("resolved", "yes")], &[])).expect("post").item.expect("item");
    me.reply(&open.id, draft("a reply that is resolved", &[("resolved", "yes")], &[])).expect("reply");
    let t1 = me.new_task("dev", "one", &[]);
    let t2 = me.new_task("dev", "two", &[]);
    me.cancel(&t2.id).expect("cancel");

    let got = threads(&me, |q| q.labels = vec!["resolved=yes".into()]);
    assert_eq!(roots(&got.threads), vec![done.id.clone()], "the root's labels, not a reply's");
    let got = threads(&me, |q| q.refs = vec!["file:src/a.rs".into()]);
    assert_eq!(roots(&got.threads), vec![open.id.clone()]);
    let got = threads(&me, |q| q.kinds = vec!["task".into()]);
    assert_eq!(roots(&got.threads), sorted(vec![t1.id.clone(), t2.id.clone()]));
    let got = threads(&me, |q| q.task_states = vec![pb::TaskState::Canceled as i32]);
    assert_eq!(roots(&got.threads), vec![t2.id.clone()], "a task state");
    let got = threads(&me, |q| q.task_states = vec![pb::TaskState::Open as i32, pb::TaskState::Canceled as i32]);
    assert_eq!(roots(&got.threads), sorted(vec![t1.id.clone(), t2.id.clone()]), "any of several; threads without a task are left out");
    let got = threads(&me, |q| {
        q.labels = vec!["resolved".into()];
        q.limit = Some(1);
    });
    assert!(got.more && !got.next.is_empty(), "{got:?}");
    let first = roots(&got.threads);
    let rest = threads(&me, |q| {
        q.labels = vec!["resolved".into()];
        q.before = Some(got.next.clone());
    });
    assert!(!rest.more);
    assert_eq!(sorted([first, roots(&rest.threads)].concat()), sorted(vec![open.id.clone(), done.id.clone()]), "pages of matches");
}

/// cli.md `mascc board`: `read` and `threads` take `--label`, `--ref`, `--author`, `--kind`, and `threads` `--state`.
#[test]
fn the_cli_filters_read_and_threads() {
    let b = board_or_skip!();
    let me = b.person();
    let a = me.post("dev", draft("a", &[("epic", "board")], &[("file", "src/a.rs")])).expect("post").item.expect("item");
    me.post("dev", draft("b", &[("epic", "keys")], &[])).expect("post");
    let t = me.new_task("dev", "a task", &[]);
    let json = |args: &[&str]| -> serde_json::Value {
        let mut all = vec!["board"];
        all.extend_from_slice(args);
        all.extend(["--project", &b.project, "--json"]);
        let o = b.cli(&all);
        assert!(o.status.success(), "mascc {all:?}: {}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).expect("json")
    };
    let item_ids = |v: &serde_json::Value| v["items"].as_array().expect("items").iter().map(|i| i["id"].as_str().unwrap_or_default().to_string()).collect::<Vec<_>>();
    let root_ids = |v: &serde_json::Value| v["threads"].as_array().expect("threads").iter().map(|t| t["root"]["id"].as_str().unwrap_or_default().to_string()).collect::<Vec<_>>();
    assert_eq!(item_ids(&json(&["read", "dev", "--label", "epic=board"])), vec![a.id.clone()]);
    assert_eq!(item_ids(&json(&["read", "dev", "--ref", "file:src/a.rs", "--author", &me.name()])), vec![a.id.clone()]);
    assert_eq!(root_ids(&json(&["threads", "dev", "--kind", "task"])), vec![t.id.clone()]);
    assert_eq!(root_ids(&json(&["threads", "dev", "--state", "open", "--label", "epic"])), Vec::<String>::new(), "both must match");
    assert_eq!(root_ids(&json(&["threads", "dev", "--label", "epic=keys"])).len(), 1);
    let o = b.cli(&["board", "threads", "dev", "--state", "nope", "--project", &b.project]);
    assert_eq!(o.status.code(), Some(2), "a state that is none is wrong usage");
}
