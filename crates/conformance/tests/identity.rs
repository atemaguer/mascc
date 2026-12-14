//! Conformance: workspace identity (spec/store.md §7, spec/grpc.md "The handle's workspace"). A transaction is the work
//! of a workspace, named by an id: for a git worktree, the id is made of its kind, its machine (`$MASCC_MACHINE`, unset:
//! `local`) and its root, so the same path on two machines is two workspaces and two transactions. A handle carries the
//! workspace's id. On one machine nothing changes but the names.

use mascc_conformance::*;
use serde_json::json;

#[test]
fn one_machine_every_workspace_is_local() {
    let sb = Sandbox::new();
    ClaudeAgent::new(&sb, "s-alice", sb.wt("a")).write("src/one.py", "x = 1\n");
    let rows = sb.sql("SELECT w.kind, w.machine, w.locator FROM txn t JOIN workspace w ON w.id = t.workspace_id", &[]);
    let kind = if sb.is_clone("a") { "clone" } else { "git-worktree" };
    assert_eq!(rows, vec![json!({ "kind": kind, "machine": "local", "locator": sb.wt("a").s() })]);
    let ids = sb.sql("SELECT t.workspace_id AS t, s.workspace_id AS s FROM txn t, session s WHERE s.id = 's-alice'", &[]);
    assert_eq!(ids[0]["t"], ids[0]["s"], "the session and its transaction name the same workspace: {ids:?}");
    let id = ids[0]["t"].as_str().unwrap();
    assert!(id.starts_with("ws-") && !id.contains('/'), "an id, not a path: {id}");
}

#[test]
fn the_same_path_on_two_machines_is_two_transactions() {
    let sb = Sandbox::new();
    if kinds::skip_if_clone(&sb, "a", "a git worktree's id is made of its machine and its path; a clone's id is the one written in its own config when it was made, on its machine") {
        return;
    }
    let on = |machine: &str, session: &str| ClaudeAgent::new(&sb, session, sb.wt("a")).env(env::MACHINE, machine);
    on("m1", "s-one").write("src/one.py", "x = 1\n");
    on("m2", "s-two").write("src/two.py", "y = 2\n");
    on("m1", "s-one").write("src/one.py", "x = 3\n");
    let rows = sb.sql("SELECT id, machine, locator, status FROM txn_workspace ORDER BY id", &[]);
    assert_eq!(rows.len(), 2, "one transaction per machine: {rows:?}");
    let wt = sb.wt("a");
    for (row, machine) in rows.iter().zip(["m1", "m2"]) {
        assert_eq!((row["machine"].as_str(), row["locator"].as_str(), row["status"].as_str()), (Some(machine), Some(wt.s()), Some("open")), "{rows:?}");
    }
    // Each machine's calls went to its own transaction.
    let calls = sb.sql("SELECT c.session_id AS s, t.machine AS m FROM call c JOIN txn_workspace t ON t.id = c.txn_id GROUP BY c.session_id, t.machine ORDER BY s", &[]);
    assert_eq!(calls, vec![json!({ "s": "s-one", "m": "m1" }), json!({ "s": "s-two", "m": "m2" })]);
    // The sessions name their machines' workspaces; neither is "another session in this checkout" of the other.
    let sessions = sb.sql("SELECT s.id, w.machine FROM session s JOIN workspace w ON w.id = s.workspace_id ORDER BY s.id", &[]);
    assert_eq!(sessions, vec![json!({ "id": "s-one", "machine": "m1" }), json!({ "id": "s-two", "machine": "m2" })]);
    // A process with no machine named is a third workspace, `local`.
    ClaudeAgent::new(&sb, "s-three", sb.wt("a")).write("src/three.py", "z = 3\n");
    let local = sb.sql("SELECT COUNT(*) AS n FROM txn_workspace WHERE machine = 'local' AND locator = ?", &[json!(wt.s())]);
    assert_eq!(local[0]["n"], json!(1));
}

#[test]
fn grpc_a_handle_carries_its_workspace_id_and_resolves_after_a_restart() {
    let sb = own_server_sandbox(RepoOptions::new());
    let s = Server::start(&sb, &[]);
    let (handle, id) = {
        let g = s.grpc();
        let h = g.begin(&sb.wt("a"), "alice", "s-alice");
        assert!(h.workspace_id.starts_with("ws-"), "Begin names the workspace by its id: {h:?}");
        let content = sb.read_file(sb.wt("a"), "src/app.py");
        let r = g.observe(&h, read_of("src/app.py", Some(content))).expect("alice reads");
        (h, r.txn_id.expect("the transaction"))
    };
    assert_eq!(s.stop(), Some(0));
    let s = Server::start(&sb, &[]);
    let g = s.grpc();
    let content = sb.read_file(sb.wt("a"), "src/app.py");
    let again = g.observe(&handle, read_of("src/app.py", Some(content.clone()))).expect("the old handle, after a restart");
    assert_eq!(again.txn_id, Some(id), "the same transaction");
    // A handle naming a workspace the store doesn't know.
    let unknown = pb::TxnHandle { workspace_id: "ws-0000000000000000".into(), ..handle.clone() };
    let e = g.observe(&unknown, read_of("src/app.py", Some(content.clone()))).unwrap_err();
    assert_eq!(e.code(), "not-a-workspace", "{e:?}");
    // A workspace on another machine: its files are not here. A git worktree there is refused; a clone there is served
    // from what it published to the shared remote (spec/grpc.md "Workspaces on other machines").
    sb.seed1("UPDATE workspace SET machine = 'elsewhere' WHERE id = ?", vec![json!(handle.workspace_id)]);
    let r = g.observe(&handle, read_of("src/app.py", Some(content)));
    if sb.is_clone("a") {
        assert_eq!(r.expect("a clone of another machine is served").txn_id, Some(id), "its transaction");
    } else {
        assert_eq!(r.unwrap_err().code(), "not-a-workspace");
    }
    let n = sb.sql("SELECT COUNT(*) AS n FROM txn", &[]);
    assert_eq!(n[0]["n"], json!(1), "nothing begun for the other machine");
}
