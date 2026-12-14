//! The board: tenancy, projects, boards and the store (spec/board.md §9.4, §2.1, §2.11, §1.2, §8.3, §10.2, §10.3).
//! Every test skips while `mascc board serve` is not built (src/board.rs).
//!
//! Locally there is one implicit organisation; a project names a store (`<home>/boards/<project>/board.db`) and is
//! served by its own `mascc board serve`; a project has boards (`main` unless named).

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;
use std::collections::BTreeSet;

/// board.md §1.2, §10.2, §1.3: the board needs no repository: it is served from a directory with none, keeps its
/// store at `<home>/boards/<project>/board.db` (or, served on a database, makes none), and never touches the
/// awareness store (`<home>/repos`).
#[test]
fn the_board_needs_no_repository_and_has_its_own_store() {
    let b = board_or_skip!();
    let me = b.person();
    me.say("dev", "hello");
    if database().is_some() {
        assert!(!b.store().exists(), "on a database there is no {}", b.store().display());
    } else {
        assert!(b.store().is_file(), "the store is {}", b.store().display());
    }
    assert!(!b.cwd.join(".git").exists());
    assert!(std::fs::read_dir(&b.cwd).map(|d| d.count()).unwrap_or(0) == 0, "nothing written in the server's directory");
    assert!(!b.home.join("repos").exists(), "the awareness store is not touched");
}

/// board.md §2.1, §9.4, §8.3: two projects are isolated: one's items, channels and ids are unknown to the other, one's
/// cursor fails `invalid` reason `cursor` on the other, and (locally, where each project is its own store, §8.1) one's
/// writes do not move the other's revision. On a database the projects of a tenant share its counter (§8.1).
#[test]
fn two_projects_are_isolated() {
    let a = board_or_skip!();
    let b = a.start_project("other");
    let (pa, pb_) = (a.person(), b.person());
    assert_eq!(pb_.open.project, "other");
    assert_ne!(a.store(), b.store());
    let item = pa.say("dev", "only in conf");
    let rev_b = pb_.now().revision;
    for i in 0..3 {
        pa.say("dev", &format!("{i}"));
    }
    if database().is_none() {
        assert_eq!(pb_.now().revision, rev_b, "a's writes do not move b's revision");
    }
    assert_fails(pb_.reply(&item.id, note("x")), "not-found", "");
    let read = pb_.read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel("dev".into())), ..Default::default() });
    match read {
        Ok(r) => assert!(r.items.is_empty(), "{r:?}"),
        Err(f) => assert_eq!(f.code(), "not-found"),
    }
    let cursor = pa.now().cursor;
    assert_fails(pb_.wait(pb::WaitRequest { cursor: Some(cursor), filter: None, timeout_ms: Some(10), limit: None }), "invalid", "cursor");
    // An item id of a is no cursor on b either, nor is one the board never made.
    for c in [item.id.clone(), "made-up".to_string(), "0".to_string()] {
        assert_fails(pb_.wait(pb::WaitRequest { cursor: Some(c), filter: None, timeout_ms: Some(10), limit: None }), "invalid", "cursor");
    }
    // The same names mean different things in each.
    pa.register_schema("x.s", 1, serde_json::json!({"type": "object"})).expect("a");
    pb_.register_schema("x.s", 1, serde_json::json!({"type": "string"})).expect("b: another project, another schema");
}

/// board.md §10.2, §10.3: a server serves one project: `Open` naming another fails `not-found` reason `project`.
#[test]
fn a_server_serves_one_project() {
    let a = board_or_skip!();
    let _b = a.start_project("other");
    let r = Board::connect(&a.socket, Some(pb::BoardOptions { project: Some("other".into()), ..Default::default() }));
    assert_fails(r.map(|c| c.open), "not-found", "project");
}

/// board.md §2.1, §8.1, §8.2, §8.3: a board other than `main` is made by the first `Open` that names it (locally any
/// caller has `manage`), writing nothing; two boards of one project are separate (items, `source`), a cursor of one
/// fails `invalid` reason `cursor` on the other, and the boards of a project share its revision counter.
#[test]
fn two_boards_of_a_project_are_separate() {
    let b = board_or_skip!();
    let main = b.person();
    let before = main.now();
    let side = b.on_board("side", None).expect("Open board side: made on demand (§2.1)");
    assert_eq!(side.open.board, "side");
    assert_eq!(main.now().revision, before.revision, "making a board writes nothing");
    let start = side.now().cursor;
    let m = main.say("dev", "on main");
    let s = side.say("dev", "on side");
    assert!(s.revision > m.revision, "one revision counter per tenant (§8.1): {} > {}", s.revision, m.revision);
    let side_items = side.channel_items("dev");
    assert_eq!(side_items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), vec![s.id.clone()]);
    assert!(main.channel_items("dev").iter().all(|i| i.id != s.id));
    let ev = side.events_after(&start);
    assert!(ev.iter().all(|e| e.source.ends_with("/side")), "{:?}", ev.iter().map(|e| &e.source).collect::<Vec<_>>());
    assert!(ev.iter().all(|e| e.subject != m.id), "main's events are not on side");
    assert_fails(side.wait(pb::WaitRequest { cursor: Some(main.now().cursor), filter: None, timeout_ms: Some(10), limit: None }), "invalid", "cursor");
}

/// board.md §2.11, §2.2: ids made concurrently are unique, and a channel's seqs stay without gaps or repeats under
/// concurrent posts.
#[test]
fn concurrent_posts_get_unique_ids_and_gapless_seqs() {
    let b = board_or_skip!();
    let n = 8;
    let per = 15;
    let agents: Vec<Board> = (0..n).map(|i| b.agent(&format!("a{i}"))).collect();
    let items: Vec<pb::Item> = at_once(n, |i| (0..per).map(|j| agents[i].say("dev", &format!("{i}.{j}"))).collect::<Vec<_>>()).into_iter().flatten().collect();
    let ids: BTreeSet<&str> = items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids.len(), n * per, "unique ids");
    let mut seqs: Vec<i64> = items.iter().map(|i| i.seq).collect();
    seqs.sort();
    let first = seqs[0];
    assert_eq!(seqs, (first..first + (n * per) as i64).collect::<Vec<_>>(), "no gaps, no repeats");
    let revs: BTreeSet<i64> = items.iter().map(|i| i.revision).collect();
    assert_eq!(revs.len(), n * per, "one revision per write");
    // seq order is revision order: the seq is taken in the write's transaction (§2.2).
    let mut by_seq = items.clone();
    by_seq.sort_by_key(|i| i.seq);
    assert!(by_seq.windows(2).all(|w| w[0].revision < w[1].revision));
}

/// board.md §1.3, §10.3: `Open` lists the parts built by the names of §1.3, always at least `core`.
#[test]
fn open_lists_its_parts() {
    let b = board_or_skip!();
    let parts = b.person().open.parts;
    assert!(parts.iter().any(|p| p == "core"), "{parts:?}");
    for p in &parts {
        assert!(PARTS.contains(&p.as_str()), "a part of §1.3: {p:?} in {parts:?}");
    }
}

/// board.md §10.2: the socket is `<home>/boards/<project>/board.sock`, mode 0600, in a directory of mode 0700.
#[test]
fn the_socket_is_beside_the_store_and_private() {
    use std::os::unix::fs::PermissionsExt;
    let b = board_or_skip!();
    let dir = b.home.join("boards").join(&b.project);
    assert_eq!(b.socket, dir.join("board.sock"));
    let mode = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.permissions().mode() & 0o777).expect("metadata");
    assert_eq!(mode(&b.socket), 0o600, "the socket");
    assert_eq!(mode(&dir), 0o700, "its directory");
}

/// board.md §10.3, §2.1: malformed options fail `invalid` reason `options`: a board or profile name that is not a
/// channel segment of at most 64 bytes.
#[test]
fn malformed_options_are_refused() {
    let b = board_or_skip!();
    let bad = [
        pb::BoardOptions { board: Some("Side".into()), ..Default::default() },
        pb::BoardOptions { board: Some("a/b".into()), ..Default::default() },
        pb::BoardOptions { board: Some("b".repeat(65)), ..Default::default() },
        pb::BoardOptions { profile: Some("fx+gx".into()), ..Default::default() },
        pb::BoardOptions { profile: Some("".into()), ..Default::default() },
    ];
    for o in bad {
        assert_fails(Board::connect(&b.socket, Some(o.clone())).map(|c| c.open), "invalid", "options");
    }
    assert!(Board::connect(&b.socket, Some(pb::BoardOptions { board: Some("b".repeat(64)), ..Default::default() })).is_ok(), "64 bytes");
}

/// board.md §10.2: the test controls work only with `--test`: without it, a call that carries one fails `invalid`
/// reason `options` and writes nothing (the clock does not move, the log is not compacted).
#[test]
fn the_test_controls_need_the_test_flag() {
    let b = board_or_skip!();
    let me = b.person();
    me.say("dev", "before");
    let cursor = me.now().cursor;
    me.say("dev", "after");
    let b = b.restart_without_test_controls();
    let me = b.person();
    let before = me.now();
    assert_fails(me.control(TEST_ADVANCE_MS, "3600000"), "invalid", "options");
    assert_fails(me.control(TEST_COMPACT, &cursor), "invalid", "options");
    assert_eq!(me.now().revision, before.revision, "nothing written");
    assert_eq!(me.events_after(&cursor).len(), 1, "the log is whole");
}
