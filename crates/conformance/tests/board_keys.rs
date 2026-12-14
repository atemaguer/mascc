//! The board: short keys (spec/board.md §15.1). Every item has a key `<channel>-<seq>`, and a request may name an item
//! by its key wherever it names it by id. Every test skips while `mascc board serve` is not built (src/board.rs).

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;
use serde_json::Value;

fn key(i: &pb::Item) -> String {
    format!("{}-{}", i.channel, i.seq)
}

fn get(b: &Board, item: &str) -> Result<pb::Item, Fail> {
    let req = pb::GetItemRequest { item: item.into() };
    b.call(|mut c| async move { c.get_item(req).await }).map(|r| r.item.expect("the item"))
}

fn read_thread(b: &Board, thread: &str, after: Option<&str>) -> Result<pb::ReadResponse, Fail> {
    b.read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Thread(thread.into())), after: after.map(Into::into), limit: Some(500), ..Default::default() })
}

fn json_out(o: &std::process::Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

/// board.md §15.1, §1.3: `Open` lists the part `keys`; every item, a root, a reply and a task, in any channel (one
/// whose name has a `-`, a nested one), has the key `<channel>-<seq>`, the whole channel path; keys are unique on the
/// board and an edit leaves the key as it was.
#[test]
fn every_item_has_its_channel_and_seq_as_its_key() {
    let b = board_or_skip!("core", "keys", "tasks");
    let me = b.person();
    let a = me.say("dev", "first");
    assert_eq!(a.short_key, key(&a));
    assert!(a.short_key.starts_with("dev-"), "{}", a.short_key);
    let r = me.answer(&a.id, "a reply");
    assert_eq!(r.short_key, key(&r), "a reply has a key of its own");
    let t = me.new_task("dev", "a task", &[]);
    assert_eq!(t.short_key, key(&t));
    let n = me.say("dev/reviews", "nested");
    assert_eq!(n.short_key, format!("dev/reviews-{}", n.seq), "the whole path, not its last segment");
    let o = me.say("ops/reviews", "same last segment");
    assert_ne!(n.short_key, o.short_key);
    let h = me.say("my-team", "a dash in the name");
    assert_eq!(h.short_key, format!("my-team-{}", h.seq));
    let keys: std::collections::BTreeSet<&str> = [&a, &r, &t, &n, &o, &h].iter().map(|i| i.short_key.as_str()).collect();
    assert_eq!(keys.len(), 6, "unique: {keys:?}");
    for i in me.channel_items("dev") {
        assert_eq!(i.short_key, key(&i), "as read: {i:?}");
    }
    let e = me.edit(pb::EditRequest { item: a.id.clone(), text: Some("edited".into()), ..Default::default() }).expect("edit").item.expect("item");
    assert_eq!(e.short_key, a.short_key, "never changes");
    let thread = me.threads("dev");
    assert!(thread.iter().all(|t| t.root.as_ref().is_some_and(|r| r.short_key == key(r))), "{thread:?}");
}

/// board.md §15.1: the core's calls take a key where they take an item: `GetItem`, `Read` of a thread, `Reply`,
/// `Edit`, `Label`, `React`, `Delete`, `Link` and `Unlink`, `MarkRead`, `Follow`, a `Wait` filter's threads, an `item`
/// ref (stored as the id, and matched by a `Read` ref filter), and a cursor given as an item id. A write stores the id, never the key.
#[test]
fn the_cores_calls_take_a_key_for_an_item() {
    let b = board_or_skip!("core", "keys", "inbox");
    let me = b.person();
    let root = me.say("dev", "the root");
    let k = root.short_key.clone();
    assert_eq!(get(&me, &k).expect("GetItem by key").id, root.id);
    let reply = me.reply(&k, note("by key")).expect("Reply to a key").item.expect("item");
    assert_eq!(reply.thread, root.id);
    assert_eq!(reply.reply_to.as_deref(), Some(root.id.as_str()), "the id is stored, not the key");
    let items = read_thread(&me, &k, None).expect("Read a thread by its key").items;
    assert_eq!(items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), vec![root.id.clone(), reply.id.clone()]);
    let after = read_thread(&me, &root.id, Some(&k)).expect("a key as a cursor").items;
    assert_eq!(after.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), vec![reply.id.clone()], "after the root's creation");
    let edited = me.edit(pb::EditRequest { item: reply.short_key.clone(), text: Some("changed".into()), ..Default::default() }).expect("Edit by key").item.expect("item");
    assert_eq!((edited.id.as_str(), edited.text.as_str()), (reply.id.as_str(), "changed"));
    let labeled = me.label(pb::LabelRequest { item: k.clone(), set: [("area".to_string(), "x".to_string())].into(), ..Default::default() }).expect("Label by key").item.expect("item");
    assert_eq!(labeled.labels.get("area").map(String::as_str), Some("x"));
    me.react(&k, "+1", false).expect("React by key");
    let other = me.say("dev", "other");
    let link = me.link(&other.short_key, &k, "related").expect("Link by keys").edge.expect("edge");
    assert_eq!((link.from_item.as_str(), link.to_item.as_str()), (other.id.as_str(), root.id.as_str()), "the edge stores ids");
    me.unlink(&other.short_key, &root.id, "related").expect("Unlink by a key and an id");
    let referring = me.post("dev", pb::ItemDraft { refs: vec![pb::Ref { kind: "item".into(), value: k.clone(), repo: None }], ..note("see") }).expect("post").item.expect("item");
    assert_eq!(referring.refs[0].value, root.id, "an item ref is stored as the id");
    let by_ref = me
        .read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), refs: vec![format!("item:{k}")], ..Default::default() })
        .expect("a ref filter by key")
        .items;
    assert_eq!(by_ref.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), vec![referring.id.clone()], "the filter's key is resolved too");
    me.mark_read(&k, None).expect("MarkRead by key");
    let f = me.follow(&reply.short_key).expect("Follow by a reply's key");
    assert_eq!(f.thread, root.id);
    let cursor = me.now().cursor;
    let fx = b.agent("fx");
    fx.reply(&root.id, note("news")).expect("reply");
    let w = me.wait_for(&cursor, pb::EventFilter { threads: vec![k.clone()], ..Default::default() }, 5000);
    assert!(w.events.iter().any(|e| event_item(e).is_some_and(|i| i.thread == root.id)), "a thread filter by key: {:?}", w.events);
    let gone = me.delete(&other.short_key, None).expect("Delete by key").item.expect("item");
    assert!(gone.deleted && gone.id == other.id);
}

/// board.md §15.1: a key that names no item fails `not-found` reason `item` (as a cursor, `invalid` reason `cursor`,
/// §8.3); and a key is no grant: resolving it needs `read` on its channel.
#[test]
fn a_key_of_no_item_is_not_found_and_resolving_needs_read() {
    let b = board_or_skip!("core", "keys", "grants");
    let me = b.person();
    let a = me.say("dev", "one");
    let none = format!("dev-{}", a.seq + 100);
    assert_fails(get(&me, &none), "not-found", "item");
    assert_fails(me.reply(&none, note("x")), "not-found", "item");
    assert_fails(get(&me, "nochannel-1"), "not-found", "item");
    assert_fails(read_thread(&me, &a.id, Some(&none)), "invalid", "cursor");
    let p = me.actor().principal;
    let g = |profile: &str, pattern: &str, verbs: &[&str]| pb::Grant {
        principal: p.clone(),
        profile: profile.into(),
        pattern: pattern.into(),
        verbs: verbs.iter().map(|v| v.to_string()).collect(),
        ..Default::default()
    };
    me.put_grant(g("", "*", &["read", "post", "label", "claim", "assign", "sync", "manage"])).expect("keep all");
    me.put_grant(g("fx", "*", &["read", "post"])).expect("grant");
    me.put_grant(g("fx", "secret", &[])).expect("grant");
    let hidden = me.say("secret", "hidden");
    let fx = b.agent("fx");
    assert_fails(get(&fx, &hidden.short_key), "forbidden", "");
    assert_fails(fx.reply(&hidden.short_key, note("x")), "forbidden", "");
    assert_eq!(get(&fx, &a.short_key).expect("readable").id, a.id);
}

/// board.md §15.1, §5, §6: the work layer's calls take a key for a task: `CreateTask`'s needs and parent, a plan's
/// edges to existing items, `ClaimTask`, `RenewClaim`, `ReleaseClaim`, `BlockTask`, `UnblockTask`, `CompleteTask`,
/// `CancelTask`, `AssignTask`, `ListTasks`'s `before`; the edges store ids.
#[test]
fn the_task_calls_take_a_key_for_a_task() {
    let b = board_or_skip!("core", "keys", "tasks");
    let me = b.person();
    let a = me.new_task("dev", "first", &[]);
    let w = me.create_task("dev", pb::TaskDraft { needs: vec![a.short_key.clone()], ..task_draft("waits on first") }).expect("needs by key");
    assert_eq!(w.edges[0].from_item, a.id);
    let w = w.task.expect("task");
    assert!(!w.task.as_ref().expect("task").ready, "waiting on a key's task");
    let plan = pb::PlanTasksRequest {
        channel: "dev".into(),
        tasks: vec![pb::PlannedTask { key: "p".into(), task: Some(task_draft("planned")) }],
        edges: vec![pb::PlannedEdge { from_item: a.short_key.clone(), to_item: "p".into(), r#type: "blocks".into() }],
        idempotency_key: String::new(),
    };
    let planned = me.plan(plan).expect("a plan's edge from a key");
    assert_eq!(planned.edges[0].from_item, a.id);
    let fx = b.agent("fx");
    let c = fx.claim(&a.short_key, None).expect("ClaimTask by key");
    assert_eq!(c.task.as_ref().expect("task").id, a.id);
    let token = c.claim.expect("claim").token;
    fx.renew(pb::RenewClaimRequest { task: a.short_key.clone(), claim_token: token, ..Default::default() }).expect("a bare renewal by key");
    fx.renew(pb::RenewClaimRequest { task: a.short_key.clone(), claim_token: token, progress: Some("half".into()), ..Default::default() }).expect("RenewClaim by key");
    fx.block(pb::BlockTaskRequest { task: a.short_key.clone(), claim_token: token, ..Default::default() }).expect("BlockTask by key");
    fx.unblock(&a.short_key, token).expect("UnblockTask by key");
    fx.release(&a.short_key, token).expect("ReleaseClaim by key");
    let token = fx.hold(&a.short_key).token;
    let done = fx.complete(&a.short_key, Some(token)).expect("CompleteTask by key").task.expect("task");
    assert_eq!(state_of(done.task.as_ref().expect("task")), State::Done);
    assert!(me.task(&w.id).ready, "readied");
    me.assign(pb::AssignTaskRequest { task: w.short_key.clone(), max_attempts: Some(5), ..Default::default() }).expect("AssignTask by key");
    assert_eq!(me.task(&w.id).max_attempts, 5);
    let page = me.list_tasks(pb::ListTasksRequest { channel: "dev".into(), before: Some(w.short_key.clone()), ..Default::default() }).expect("ListTasks before a key");
    assert_eq!(page.tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>(), vec![a.id.clone()], "only the task created before");
    me.cancel(&w.short_key).expect("CancelTask by key");
    assert_eq!(state_of(&me.task(&w.id)), State::Canceled);
    assert_fails(me.claim(&format!("dev-{}", w.seq + 100), None), "not-found", "");
}

/// cli.md `mascc task`: `--json` carries `shortKey`; a task's line starts with its key and its id; every command that takes
/// a task takes its key; `run` gives the command `MASCC_BOARD_TASK_KEY` beside `MASCC_BOARD_TASK`, and the claimant's calls by key
/// find the token.
#[test]
fn the_cli_shows_keys_and_takes_them() {
    let b = board_or_skip!("core", "keys", "tasks");
    let me = b.person();
    let t = me.new_task("dev", "cli task", &[]);
    let o = b.cli(&["task", "list", "dev", "--project", &b.project, "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v = json_out(&o);
    assert_eq!(v["tasks"][0]["shortKey"].as_str(), Some(t.short_key.as_str()), "{v}");
    let o = b.cli(&["task", "list", "dev", "--project", &b.project]);
    let line = String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").to_string();
    assert!(line.starts_with(&format!("{} {} ready: cli task", t.short_key, t.id)), "{line:?}");
    let o = b.cli(&["task", "get", &t.short_key, "--project", &b.project, "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(json_out(&o)["task"]["id"].as_str(), Some(t.id.as_str()));
    let m = mascc_conformance::mascc_bin().iter().map(|w| format!("'{}'", w.replace('\'', r"'\''"))).collect::<Vec<_>>().join(" ");
    let script = format!("set -e; test \"$MASCC_BOARD_TASK_KEY\" = '{}'; {m} task renew \"$MASCC_BOARD_TASK_KEY\" --progress by-key", t.short_key);
    let o = b.cli(&["task", "run", &t.short_key, "--project", &b.project, "--", "sh", "-c", &script]);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let task = me.task(&t.id);
    assert_eq!(state_of(&task), State::Done);
    assert_eq!(task.progress, "by-key", "the renewal by key used MASCC_BOARD_TASK_TOKEN");
}

