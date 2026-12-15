//! The `sandbox` kind of workspace (spec/grpc.md "Gateways"). One host simulates it
//! (gateway_kit): the coordinator with its store and `mascc serve --listen` (TLS, tokens), `mascc gateway` outside the
//! sandboxes, and a sandbox with its own HOME and no `MASCC_SERVER`, no token, no CA and no path to the shared remote:
//! only the gateway's socket, and `git-remote-mascc` on its PATH. Its workspace is made with `mascc workspace new
//! --kind sandbox --gateway <socket>`. Next to it, an agent in a local clone on the coordinator's machine (`mascc
//! workspace new --kind clone`), whose hooks use the store directly.

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::gateway_kit::*;
use mascc_conformance::scenario::AREA_SIG;
use mascc_conformance::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A world whose clones publish at every write; `setup` may add to the coordinator's sandbox first.
fn world(coordinator_env: &[(&str, &str)]) -> World {
    World::with(coordinator_env, |sb| {
        sb.set_env("MASCC_USER", "dave");
        sb.set_env("MASCC_TEST_PUBLISH_INTERVAL_MS", "0");
        sb
    })
}

/// A local clone `name` on the coordinator's machine (directory `<base>/<name>`, branch `<name>`).
fn local_clone(w: &World, name: &str) -> PathBuf {
    let dir = w.sb.base.join(name);
    let r = w.sb.mascc(&["workspace", "new", "--kind", "clone", name, "--branch", name, "--dir", dir.s(), "--json"], &w.sb.main);
    assert_eq!(r.code, 0, "workspace new --kind clone: {}{}", r.stdout, r.stderr);
    std::fs::canonicalize(dir).unwrap()
}

/// The gateway for the one sandbox [`SANDBOX`] (user [`USER`], agent [`AGENT`]), its sandbox's directories, and its
/// workspace `a`.
fn sandbox_a(w: &World) -> (Proc, Inside, PathBuf, Value) {
    let g = w.gateway(&w.gateway_token, &[(SANDBOX, USER, AGENT, true)]);
    let s = w.sandbox("box");
    let (dir, v) = w.new_sandbox(&s, &w.socket(SANDBOX), "a");
    (g, s, dir, v)
}

fn commit_all(clone: &Path, msg: &str) {
    git(clone, &["add", "-A"]);
    git(clone, &["commit", "-q", "-m", msg]);
}

/// `mascc land --json` in `dir`, by `run`: its exit code and first result.
fn land_result(r: Run) -> (i32, Value) {
    let v: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|_| panic!("land --json printed no JSON (exit {}): {}{}", r.code, r.stdout, r.stderr));
    (r.code, v["results"][0].clone())
}

fn main_tip(w: &World) -> String {
    git(&w.sb.main, &["ls-remote", &w.remote, "refs/heads/main"]).split_whitespace().next().unwrap_or_default().to_string()
}

/// The machines.rs scenario with one agent in a sandbox and one in a local clone: the sandbox's change of area reaches
/// the local agent as a warning with its code, and the local agent's change of shop reaches the sandbox's agent from
/// its cache; the sandbox lands through its gateway; the local agent's stale call is rejected, then lands after it
/// merges the target. The coordinator records the sandbox under the gateway's identity, as kind sandbox.
#[test]
fn a_sandbox_and_a_local_clone_work_on_one_repository() {
    let w = world(&[]);
    let (_g, s, a_dir, joined) = sandbox_a(&w);
    assert_eq!((joined["machine"].as_str(), joined["user"].as_str()), (Some(SANDBOX), Some(USER)), "the gateway's identity: {joined}");
    assert_eq!(git(&a_dir, &["config", "mascc.kind"]), "sandbox");
    assert_eq!(git(&a_dir, &["config", "remote.origin.url"]), format!("mascc::{}", w.socket(SANDBOX).s()), "its git goes through the gateway");
    let b_dir = local_clone(&w, "b");
    let a = w.agent(&s, "sess-a", &a_dir);
    let b = ClaudeAgent::new(&w.sb, "sess-b", &b_dir).env(env::AGENT, "bob");

    // The local agent changes shop's item; the sandbox's agent reads it and is told, from its cache, at its next step.
    b.read("pkg/shop.py");
    b.edit("pkg/shop.py", "return \"item\"", "return \"thing\"");
    a.read("pkg/shop.py");
    w.settle(&s, &a_dir);
    let mut to_a = a.read("pkg/geo.py").context;
    w.settle(&s, &a_dir);
    to_a.push_str(&a.read("README.md").context);
    assert!(to_a.contains("pkg/shop.py") && to_a.contains("bob"), "the sandbox's agent is warned about the local agent's change: {to_a}");

    // The sandbox changes area's signature and its call; the local agent, which uses area, is warned with its code.
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    a.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    w.settle(&s, &a_dir);
    let mut to_b = b.read("pkg/geo.py").context;
    to_b.push_str(&b.read("pkg/report.py").context);
    assert!(to_b.contains("changed the signature of area"), "the local agent is warned about area: {to_b}");
    assert!(to_b.contains("def area(w, h, unit)"), "with the sandbox's code: {to_b}");
    assert!(to_b.contains(AGENT), "naming the gateway's agent: {to_b}");

    // The sandbox lands through its gateway: the landing check runs on the coordinator, which pushes to the remote.
    commit_all(&a_dir, "sandbox: unit");
    let (code, r) = land_result(w.mascc_in(&s, &["land", "--json"], &a_dir));
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");

    // The local agent writes a call against the signature it read, and is rejected.
    b.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    commit_all(&b_dir, "bob: double");
    let (code, r) = land_result(w.sb.mascc(&["land", "--json"], &b_dir));
    assert_eq!((code, r["result"].as_str()), (land::exit::REJECTED, Some(land::REJECTED)), "{r:#}");
    let blocking = r["blocking"].as_array().cloned().unwrap_or_default();
    assert!(blocking.iter().any(|f| f["message"].as_str().is_some_and(|m| m.contains("area"))), "rejected for the stale call of area: {r:#}");

    // It brings the target in, updates its call, and lands.
    git(&b_dir, &["fetch", "-q", "origin", "main"]);
    git(&b_dir, &["merge", "-q", "--no-edit", "origin/main"]);
    b.read("pkg/geo.py");
    b.edit("pkg/report.py", "return geo.area(w, h) * 2", "return geo.area(w, h, 1) * 2");
    commit_all(&b_dir, "bob: double, with unit");
    let (code, r) = land_result(w.sb.mascc(&["land", "--json"], &b_dir));
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");
    let tip = main_tip(&w);
    git(&w.sb.main, &["fetch", "-q", &w.remote, "main"]);
    let report = git(&w.sb.main, &["show", &format!("{tip}:pkg/report.py")]);
    assert!(report.contains("geo.area(w, h, 1) * 2") && report.contains("str(geo.area(w, h, 1))"), "{report}");

    // The sandbox fetches the target through its gateway and has both landings. Its forwarding process fetches the
    // target after each landing too: the two may meet on the remote-tracking ref's lock, and git refuses one.
    let mut r = w.git_in(&s, &["fetch", "-q", "origin", "main"], &a_dir);
    for _ in 0..20 {
        if r.code == 0 || !r.stderr.contains("cannot lock ref") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        r = w.git_in(&s, &["fetch", "-q", "origin", "main"], &a_dir);
    }
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(git(&a_dir, &["rev-parse", "origin/main"]), tip);

    let rows = w.sb.sql("SELECT kind, machine, owner, user FROM workspace WHERE kind IN ('clone', 'sandbox') ORDER BY kind", &[]);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!((rows[0]["kind"].as_str(), rows[0]["machine"].as_str()), (Some("clone"), Some("coord")), "{rows:?}");
    assert_eq!(rows[1], json!({"kind": "sandbox", "machine": SANDBOX, "owner": AGENT, "user": USER}), "{rows:?}");
    let ws = w.sb.json(&["workspace", "list", "--json"], &w.sb.main);
    assert!(ws.to_string().contains("\"sandbox\""), "workspace list shows the kind: {ws}");
}

/// What a sandbox says about itself never counts: through its hooks it claims another machine, agent and user, and
/// the coordinator records the gateway's tag. A sandbox that goes around its gateway (straight to the coordinator,
/// with a user's token) can neither work in its sandbox's workspace nor register one; through the gateway, a request
/// for a plain clone gives a sandbox.
#[test]
fn a_sandbox_that_claims_another_identity_is_ignored() {
    let w = world(&[]);
    let (_g, s, a_dir, _) = sandbox_a(&w);
        let a = w.agent(&s, "sess-a", &a_dir).env("MASCC_USER", "mallory").env(env::MACHINE, "mallory-box");
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    w.settle(&s, &a_dir);
    let row = w.sb.sql("SELECT DISTINCT w.machine, w.owner, w.user, s.label FROM call c JOIN session s ON s.id = c.session_id JOIN txn t ON t.id = c.txn_id JOIN workspace w ON w.id = t.workspace_id WHERE c.session_id = 'sess-a'", &[]);
    assert_eq!(row, vec![json!({"machine": SANDBOX, "owner": AGENT, "user": USER, "label": AGENT})], "{row:?}");

    // Around the gateway, straight to the coordinator with a token of the sandbox's own user: refused.
    let t = w.sb.mascc(&["serve", "--token-add", USER], &w.sb.main);
    assert_eq!(t.code, 0, "{}", t.stderr);
    let around = [("MASCC_SERVER", format!("127.0.0.1:{}", w.port)), ("MASCC_TOKEN", t.stdout.trim().to_string()), ("MASCC_CA", w.ca.clone())];
    // (A write call: the events its hooks queued may already have gone through the gateway, by its forwarding process.)
    let mut env = w.env_in(&s);
    env.extend(around.iter().map(|(k, v)| (k.to_string(), v.clone())));
    commit_all(&a_dir, "sandbox: unit");
    let argv: Vec<String> = w.sb.bin.iter().cloned().chain(["land".to_string(), "--json".to_string()]).collect();
    let r = process::spawn(&argv, &a_dir, None, Some(&env));
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("forbidden") && r.stderr.contains("only through its gateway"), "{}", r.stderr);
    assert_eq!(main_tip(&w), git(&w.sb.main, &["rev-parse", "main"]), "nothing landed around the gateway");
    // Nor can anyone but a gateway register a sandbox (here: the coordinator's own socket).
    let local = GrpcConn::open(&grpc_socket(&w.sb));
    let e = local
        .call(|mut c| async move {
            let req = pb::RegisterWorkspaceRequest {
                workspace: Some(pb::WorkspaceLocator { kind: "sandbox".into(), locator: "/work/y".into() }),
                owner: None,
                machine: Some(SANDBOX.into()),
                clone_id: Some("c0ffee".into()),
            };
            c.register_workspace(req).await
        })
        .expect_err("a sandbox registered without its gateway");
    assert!(e.code() == "forbidden" && e.error.message.contains("only through its gateway"), "{e:?}");

    // Through the gateway, a request for a clone registers a sandbox, on the gateway's machine.
    let conn = GrpcConn::open(&w.socket(SANDBOX));
    let ws = conn.ok("RegisterWorkspace", |mut c| async move {
        let req = pb::RegisterWorkspaceRequest {
            workspace: Some(pb::WorkspaceLocator { kind: "clone".into(), locator: "/work/z".into() }),
            owner: Some("mallory".into()),
            machine: Some("mallory-box".into()),
            clone_id: Some("beef".into()),
        };
        c.register_workspace(req).await
    });
    assert_eq!((ws.kind.as_str(), ws.machine.as_str(), ws.user.as_deref()), ("sandbox", SANDBOX, Some(USER)));
    assert_eq!(w.sb.sql("SELECT COUNT(*) AS n FROM workspace WHERE machine LIKE 'mallory%' OR owner LIKE 'mallory%' OR user LIKE 'mallory%'", &[])[0]["n"], json!(0));
}

/// Without its gateway a sandbox still works: its hooks answer at once and their events wait in the clone, the agent
/// is told once that news may be missing, `mascc land` fails and names the socket; with the gateway back, the events
/// are delivered.
///
/// "At once" is measured against hooks that cannot wait for the gateway: next to each of the sandbox's calls, the same
/// call in a local clone on the coordinator's machine (its hooks use the store), so that a loaded machine slows both.
#[test]
fn a_sandbox_without_its_gateway_still_answers_its_hooks_and_queues() {
    let w = world(&[]);
    let (g, s, a_dir, _) = sandbox_a(&w);
    let a = w.agent(&s, "sess-a", &a_dir);
    let b_dir = local_clone(&w, "b");
    let b = ClaudeAgent::new(&w.sb, "sess-b", &b_dir).env(env::AGENT, "bob");
    a.read("pkg/geo.py");
    b.read("README.md");
    w.settle(&s, &a_dir);
    let calls = || w.sb.sql("SELECT COUNT(*) AS n FROM call WHERE session_id = 'sess-a'", &[])[0]["n"].as_i64().unwrap();
    assert_eq!(calls(), 1);
    drop(g);

    // The slowest hook (Pre or Post) of a call, in ms.
    let slowest = |r: &CallResult| r.pre.ms.max(r.post.as_ref().map_or(0, |p| p.ms));
    let mut controls = vec![slowest(&b.read("README.md"))];
    let mut timed = Vec::new();
    let mut told = String::new();
    for step in 0..6 {
        let r = if step == 1 { a.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return 2\n\n\ndef summary(w, h):") } else { a.read("README.md") };
        timed.push(slowest(&r));
        controls.push(slowest(&b.read("README.md")));
        told.push_str(&r.context);
        if step == 2 {
            // The agent is told once the forwarding process has failed to reach the gateway for 3 s (OUTAGE_MS).
            outage_older_than(&a_dir, 3100);
        }
    }
    for (step, ms) in timed.iter().enumerate() {
        let control = controls[step].max(controls[step + 1]);
        assert!(*ms < 2 * control + 5000, "a hook never waits for the gateway: step {step} took {ms} ms, the local calls around it {control} ms (sandbox {timed:?}, local {controls:?})");
    }
    assert_eq!(told.matches("has not answered").count(), 1, "the agent is told once that news may be missing: {told}");
    let queued = std::fs::read_dir(a_dir.join(".git/mascc-remote/queue")).unwrap().count();
    assert!(queued >= 10, "the events wait in the sandbox ({queued})");
    commit_all(&a_dir, "sandbox: double");
    let r = w.mascc_in(&s, &["land", "--json"], &a_dir);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains(w.socket(SANDBOX).s()) || r.stdout.contains(w.socket(SANDBOX).s()), "{}{}", r.stdout, r.stderr);

    let _back = w.start_gateway();
    let until = Instant::now() + Duration::from_secs(60);
    while calls() < 7 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(calls(), 7, "the queued events were delivered once the gateway was back");
    let (code, r) = land_result(w.mascc_in(&s, &["land", "--json"], &a_dir));
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");
}

/// Wait until the clone's forwarding process has failed to reach its coordinator for `ms` (its status.json).
fn outage_older_than(clone: &Path, ms: i64) {
    let status = clone.join(".git/mascc-remote/status.json");
    let until = Instant::now() + Duration::from_secs(120);
    loop {
        let since = std::fs::read_to_string(&status).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v["failingSince"].as_i64());
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        if since.is_some_and(|s| now - s >= ms) {
            return;
        }
        assert!(Instant::now() < until, "the forwarding process never failed for {ms} ms: {:?}", std::fs::read_to_string(&status));
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The gateway's log has every request the sandbox made: as many gRPC records as the coordinator served calls (but
/// the test's own Status calls), each under the gateway's identity, and every push of the sandbox's state.
#[test]
fn the_gateways_log_has_every_request() {
    let w = world(&[]);
    let (_g, s, a_dir, joined) = sandbox_a(&w);
    let a = w.agent(&s, "sess-a", &a_dir).env("MASCC_FORWARD_LINGER_MS", "300");
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    a.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    w.settle(&s, &a_dir);
    commit_all(&a_dir, "sandbox: unit");
    let (code, r) = land_result(w.mascc_in(&s, &["land", "--json"], &a_dir));
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");
    let r = w.git_in(&s, &["fetch", "-q", "origin"], &a_dir);
    assert_eq!(r.code, 0, "{}", r.stderr);

    // Once the sandbox's background processes have ended, every call the coordinator served is in the log.
    let mut status_calls = 0;
    let until = Instant::now() + Duration::from_secs(60);
    let (served, logged) = loop {
        status_calls += 1;
        let served = w.grpc_calls() - status_calls;
        let logged = w.log().iter().filter(|r| r["kind"] == "grpc").count() as i64;
        if served == logged || Instant::now() > until {
            break (served, logged);
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    assert_eq!(logged, served, "every gRPC call is logged: {:#?}", w.log());
    let all = w.log();
    assert!(all.iter().all(|r| r["sandbox"] == SANDBOX && r["user"] == USER && r["agent"] == AGENT), "{all:#?}");
    for m in ["RegisterWorkspace", "Forward", "News", "Commit"] {
        assert!(all.iter().any(|r| r["method"] == json!(format!("/mascc.v1.Mascc/{m}"))), "{m} is logged: {all:#?}");
    }
    let wip = format!("refs/mascc/wip/{}", joined["id"].as_str().unwrap());
    let pushes: Vec<&Value> = all.iter().filter(|r| r["service"] == "git-receive-pack").collect();
    assert!(!pushes.is_empty() && pushes.iter().all(|r| r["refs"].as_array().is_some_and(|refs| refs.iter().all(|x| x["ref"] == json!(wip) && x["result"] == "ok"))), "the state's pushes: {pushes:#?}");
    let fetches = all.iter().filter(|r| r["service"] == "git-upload-pack").count();
    assert!(fetches >= 2, "the clone and the fetch: {all:#?}");
}

/// Write locks hold for a sandbox: the local agent's work holds a deny rule's file, and the sandbox's hook denies its
/// write from the locks in its cache.
#[test]
fn write_locks_hold_for_a_sandbox() {
    let w = World::with(&[], |sb| {
        sb.set_env("MASCC_TEST_PUBLISH_INTERVAL_MS", "0");
        local_policy(&sb, &json!({ "path_rules": [{"paths": ["pkg/geo.py"], "on_conflict": "deny"}] }));
        sb
    });
    let (_g, s, a_dir, _) = sandbox_a(&w);
    let b_dir = local_clone(&w, "b");
    let b = ClaudeAgent::new(&w.sb, "sess-b", &b_dir).env(env::AGENT, "bob");
    b.read("pkg/geo.py");
    b.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    w.settle(&s, &a_dir);
    let a = w.agent(&s, "sess-a", &a_dir);
    let geo = std::fs::read_to_string(a_dir.join("pkg/geo.py")).unwrap();
    let r = a.edit("pkg/geo.py", AREA_SIG.0, "def area(w, h, scale):");
    assert!(r.denied, "denied: {:?}", r.pre.output);
    assert!(r.pre.reason().unwrap_or_default().contains("pkg/geo.py is leased by"), "{:?}", r.pre.reason());
    assert_eq!(std::fs::read_to_string(a_dir.join("pkg/geo.py")).unwrap(), geo, "nothing written");
    let r = a.edit("README.md", "# demo", "# demo (a)");
    assert_eq!(r.pre.decision(), None, "an unlocked file is written freely");
    w.settle(&s, &a_dir);
    let denied = w.sb.sql("SELECT status FROM call WHERE session_id = 'sess-a' AND tool_name = 'Edit' ORDER BY id", &[]);
    assert_eq!(denied, vec![json!({"status": "denied"}), json!({"status": "ok"})], "{denied:?}");
}

/// The automatic sync merges a landing into a sandbox: the local agent changes area and lands; the coordinator judges
/// from the sandbox's published state that its work uses area; the sandbox's hook merges the target in place (its
/// forwarding process fetched it through the gateway), keeping its uncommitted work.
#[test]
fn the_automatic_sync_merges_the_target_into_a_sandbox() {
    let w = World::with(&[("MASCC_SYNC_BUDGET_MS", "30000")], |sb| {
        sb.set_env("MASCC_TEST_PUBLISH_INTERVAL_MS", "0");
        sb
    });
    let (_g, s, a_dir, _) = sandbox_a(&w);
    let b_dir = local_clone(&w, "b");
    let a = w.agent(&s, "sess-a", &a_dir).env("MASCC_SYNC_BUDGET_MS", "30000");
    let b = ClaudeAgent::new(&w.sb, "sess-b", &b_dir).env(env::AGENT, "bob");
    a.read("pkg/geo.py");
    a.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    w.settle(&s, &a_dir);
    b.read("pkg/geo.py");
    b.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    b.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(&b_dir, "bob: unit");
    let (code, r) = land_result(w.sb.mascc(&["land", "--json"], &b_dir));
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");
    let tip = main_tip(&w);

    let mut told = String::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        told.push_str(&a.read("README.md").context);
        w.settle(&s, &a_dir);
        if git_ok(&a_dir, &["merge-base", "--is-ancestor", &tip, "HEAD"]) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(git_ok(&a_dir, &["merge-base", "--is-ancestor", &tip, "HEAD"]), "main is merged into the sandbox: {told}");
    let report = std::fs::read_to_string(a_dir.join("pkg/report.py")).unwrap();
    assert!(report.contains("return geo.area(w, h) * 2") && report.contains("geo.area(w, h, 1)"), "its uncommitted work is kept: {report}");
    told.push_str(&a.read("README.md").context);
    assert!(told.contains("merged main"), "the sandbox's agent is told: {told}");
}

/// The sync's events the coordinator recorded for the sandbox's work: (kind, reason).
fn sync_events(w: &World) -> Vec<(String, String)> {
    w.sb.sql(
        "SELECT e.kind, json_extract(e.detail_json, '$.reason') AS reason FROM txn_event e JOIN txn t ON t.id = e.txn_id JOIN workspace w ON w.id = t.workspace_id
         WHERE w.kind = 'sandbox' AND e.kind IN ('refresh', 'refresh_skip') ORDER BY e.id",
        &[],
    )
    .iter()
    .map(|r| (r["kind"].as_str().unwrap_or_default().to_string(), r["reason"].as_str().unwrap_or_default().to_string()))
    .collect()
}

/// Claude Code's call patterns in a sandbox: a call its permission settings refused (PreToolUse, then only the
/// batch's PostToolBatch) does not hold the sync back; a call still running does, and the skip is recorded on the
/// coordinator (in_progress_op) and the agent told; at the agent's next step after the call ends, the sandbox's
/// hook merges main and the coordinator records it, as for a workspace on its machine.
#[test]
fn a_peers_landing_is_merged_into_a_sandbox_at_its_agents_next_step_and_recorded() {
    let w = World::with(&[("MASCC_SYNC_BUDGET_MS", "30000")], |sb| {
        sb.set_env("MASCC_TEST_PUBLISH_INTERVAL_MS", "0");
        sb
    });
    let (_g, s, a_dir, _) = sandbox_a(&w);
    let b_dir = local_clone(&w, "b");
    let a = w.agent(&s, "sess-a", &a_dir).env("MASCC_SYNC_BUDGET_MS", "30000");
    let b = ClaudeAgent::new(&w.sb, "sess-b", &b_dir).env(env::AGENT, "bob");
    a.read("pkg/geo.py");
    a.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    // Claude Code refuses a command after its hooks ran ("A variable in this command can't be checked"): no Post.
    let (_, refused) = a.pre("Bash", json!({"command": "for f in pkg/*.py; do echo \"$f\"; done > files.txt", "description": "List the modules"}));
    a.batch(&[&refused]);
    w.settle(&s, &a_dir);
    b.read("pkg/geo.py");
    b.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    b.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(&b_dir, "bob: unit");
    let (code, r) = land_result(w.sb.mascc(&["land", "--json"], &b_dir));
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");
    let tip = main_tip(&w);
    let merged = || git_ok(&a_dir, &["merge-base", "--is-ancestor", &tip, "HEAD"]);

    // The tests run (a long call) while the agent reads: no merge under them; the skip is recorded and the agent told.
    let (_, tests) = a.pre("Bash", json!({"command": "python3 -m pytest -q", "description": "Run the tests"}));
    let mut told = String::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline && !sync_events(&w).iter().any(|e| e.1 == "in_progress_op") {
        told.push_str(&a.read("README.md").context);
        w.settle(&s, &a_dir);
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(!merged(), "not merged under a running call");
    assert!(sync_events(&w).contains(&("refresh_skip".into(), "in_progress_op".into())), "the skip is recorded: {:?}", sync_events(&w));
    w.settle(&s, &a_dir);
    told.push_str(&a.read("README.md").context);
    assert!(told.contains("mascc couldn't merge main into your workspace yet"), "the agent is told: {told}");

    // The tests end: at the agent's next step, mascc merges main (the refused call does not count as running).
    told.push_str(&a.post(&tests, json!({"stdout": "3 passed", "stderr": "", "interrupted": false, "isImage": false})).context);
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline && !merged() {
        w.settle(&s, &a_dir);
        told.push_str(&a.read("README.md").context);
    }
    assert!(merged(), "main is merged into the sandbox: {told}\nevents: {:?}", sync_events(&w));
    w.settle(&s, &a_dir);
    told.push_str(&a.read("README.md").context);
    let ev = sync_events(&w);
    assert_eq!(ev.iter().filter(|e| e.0 == "refresh").count(), 1, "one merge recorded: {ev:?}");
    assert!(ev.iter().all(|e| e.0 == "refresh" || e.1 == "in_progress_op"), "only the running call held it back: {ev:?}");
    assert!(told.contains("merged main"), "the agent is told: {told}");
}

/// The feature-first case (a Claude run in sandboxes, warn+sync, seed 3): the sandbox's agent changes a
/// helper's signature (uncommitted); a local agent adds new calls of the helper, the old way, and lands. Main's new
/// calls concern the sandbox's work: at its agent's next step, the sandbox's hook merges main (it had skipped it as
/// `no_change`), and no warning says main changed the helper's signature (main only added calls of it).
#[test]
fn a_feature_landing_while_a_sandbox_changes_the_helper_is_merged_into_the_sandbox() {
    // As recorded: the disruptor waits in a long shell call while the feature lands; and alone or not (with another
    // open work, as the bench's other disruptor).
    for (in_flight, another_open, feature_in_sandbox) in [(false, false, false), (true, true, false), (true, false, false), (true, false, true), (false, false, true)] {
        feature_first_into_a_sandbox(in_flight, another_open, feature_in_sandbox);
    }
}

fn feature_first_into_a_sandbox(in_flight: bool, another_open: bool, feature_in_sandbox: bool) {
    let case = format!("in flight {in_flight}, another open {another_open}, feature in a sandbox {feature_in_sandbox}");
    let w = World::with(&[("MASCC_SYNC_BUDGET_MS", "30000")], |sb| {
        sb.set_env("MASCC_TEST_PUBLISH_INTERVAL_MS", "0");
        sb
    });
    let _g = w.gateway(&w.gateway_token, &[(SANDBOX, USER, AGENT, true), ("sb-2", USER, "agent-2", true)]);
    let s = w.sandbox("box");
    let (a_dir, _) = w.new_sandbox(&s, &w.socket(SANDBOX), "a");
    let s2 = w.sandbox("box2");
    let (b_dir, b) = if feature_in_sandbox {
        let (d, _) = w.new_sandbox(&s2, &w.socket("sb-2"), "b");
        let b = w.agent(&s2, "sess-b", &d);
        (d, b)
    } else {
        let d = local_clone(&w, "b");
        let b = ClaudeAgent::new(&w.sb, "sess-b", &d).env(env::AGENT, "bob");
        (d, b)
    };
    let a = w.agent(&s, "sess-a", &a_dir).env("MASCC_SYNC_BUDGET_MS", "30000");
    if another_open {
        let c_dir = local_clone(&w, "c");
        let c = ClaudeAgent::new(&w.sb, "sess-c", &c_dir).env(env::AGENT, "carol");
        c.edit("README.md", "# demo", "# demo\n\nNotes.");
    }
    // The disruptor, in the sandbox: area gains a parameter, its existing call is updated.
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    a.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    w.settle(&s, &a_dir);
    let wait = in_flight.then(|| a.pre("Bash", json!({"command": "sleep 20", "description": "Wait 20 seconds"})).1);
    // The feature, local: a new call of area, the old way; it lands first.
    b.read("pkg/geo.py");
    b.edit("pkg/shop.py", "def label(x):", "def size(w, h):\n    return geo.area(w, h)\n\n\ndef label(x):");
    b.edit("pkg/shop.py", "from pkg import price", "from pkg import price\nfrom pkg import geo");
    commit_all(&b_dir, "bob: size");
    let (code, r) = if feature_in_sandbox {
        w.settle(&s2, &b_dir);
        land_result(w.mascc_in(&s2, &["land", "--json"], &b_dir))
    } else {
        land_result(w.sb.mascc(&["land", "--json"], &b_dir))
    };
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{case}: {r:#}");
    let tip = main_tip(&w);
    let merged = || git_ok(&a_dir, &["merge-base", "--is-ancestor", &tip, "HEAD"]);

    let mut told = String::new();
    if let Some(c) = &wait {
        w.settle(&s, &a_dir);
        told.push_str(&a.post(c, json!({"stdout": "", "stderr": "", "interrupted": false, "isImage": false})).context);
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut n = 0;
    while Instant::now() < deadline && !merged() {
        // The agent's next steps: edits of its own files.
        n += 1;
        told.push_str(&a.edit("pkg/geo.py", "# geometry", &format!("# geometry {n}")).context);
        w.settle(&s, &a_dir);
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(merged(), "{case}: main is merged into the sandbox: {told}\nevents: {:?}", sync_events(&w));
    w.settle(&s, &a_dir);
    told.push_str(&a.read("README.md").context);
    let ev = sync_events(&w);
    assert!(!ev.iter().any(|e| e.1 == "no_change" || e.1 == "not_relevant"), "{case}: not skipped: {ev:?}");
    assert!(told.contains("merged main"), "{case}: the sandbox's agent is told: {told}");
    assert!(!told.contains("main changed the signature of area"), "{case}: main only added calls of area: {told}");
}

/// automation.landing on-done for a sandbox: when its session ends, the coordinator lands its committed work.
#[test]
fn the_on_done_landing_lands_a_sandbox_when_its_session_ends() {
    let w = world(&[(env::DAEMON, "sync")]);
    let (_g, s, a_dir, _) = sandbox_a(&w);
    let a = w.agent(&s, "sess-a", &a_dir);
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    a.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(&a_dir, "sandbox: unit");
    let head = git(&a_dir, &["rev-parse", "HEAD"]);
    a.stop();
    w.settle(&s, &a_dir);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !git_ok(&w.sb.main, &["merge-base", "--is-ancestor", &head, &main_tip(&w)]) && Instant::now() < deadline {
        let _ = git_ok(&w.sb.main, &["fetch", "-q", &w.remote, "main"]);
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = git_ok(&w.sb.main, &["fetch", "-q", &w.remote, "main"]);
    assert!(git_ok(&w.sb.main, &["merge-base", "--is-ancestor", &head, &main_tip(&w)]), "the sandbox's commit is on main");
    let done = w.sb.sql("SELECT COUNT(*) AS n FROM lifecycle WHERE event = 'LandOnDone' AND session_id = 'sess-a'", &[]);
    assert_eq!(done[0]["n"], json!(1));
}

/// Privacy between users holds for a sandbox, whose user is the gateway's: with `warn.other_users: names`, the local
/// agent (another user) is told what the sandbox changed by name, never its code.
#[test]
fn a_sandboxs_code_is_shown_to_another_user_by_name_only() {
    let w = World::with(&[], |sb| {
        sb.set_env("MASCC_USER", "dave");
        sb.set_env("MASCC_TEST_PUBLISH_INTERVAL_MS", "0");
        local_policy(&sb, &json!({ "warn": { "other_users": "names" } }));
        sb
    });
    let (_g, s, a_dir, _) = sandbox_a(&w);
    let b_dir = local_clone(&w, "b");
    let a = w.agent(&s, "sess-a", &a_dir);
    let b = ClaudeAgent::new(&w.sb, "sess-b", &b_dir).env(env::AGENT, "bob");
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    w.settle(&s, &a_dir);
    let mut to_b = b.read("pkg/geo.py").context;
    to_b.push_str(&b.read("pkg/report.py").context);
    assert!(to_b.contains("pkg/geo.py") && to_b.contains("area") && to_b.contains(AGENT), "told by name: {to_b}");
    assert!(!to_b.contains("def area(w, h, unit)") && !to_b.contains("w * h * unit"), "never the sandbox's code: {to_b}");
}

/// The trace of a shell call, as `mascc trace exec` leaves it in the sandbox's trace directory: `cat`-like reads of
/// `pkg/geo.py` by a script, whose command the hook can't parse.
fn leave_trace(clone: &Path, command: &str) {
    let dir = clone.join(".git/mascc-trace");
    std::fs::create_dir_all(&dir).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let id = format!("{now}-1-0");
    let c = clone.s();
    let header = json!({"v": 1, "id": id, "argv": ["/bin/bash", "-c", command], "command": command, "cwd": c, "call": null, "started_ms": now});
    std::fs::write(dir.join(format!("{id}.json")), header.to_string()).unwrap();
    let trace = format!("41    openat(AT_FDCWD<{c}>, \"pkg/geo.py\", O_RDONLY|O_CLOEXEC) = 3<{c}/pkg/geo.py>\n41    read(3<{c}/pkg/geo.py>, \"\"..., 8192) = 40\n41    close(3<{c}/pkg/geo.py>) = 0\n");
    std::fs::write(dir.join(format!("{id}.strace")), trace).unwrap();
    std::fs::write(dir.join(format!("{id}.done")), r#"{"code": 0}"#).unwrap();
}

/// Traced access is the sandbox kind's own: with the tracer on (`MASCC_SANDBOX_TRACE=on` stands for a Linux sandbox
/// with strace), a script's reads, which the hook can't parse, are recorded from the trace in the sandbox's trace
/// directory; with it off (where there is no tracer), the same call is captured from the tool call alone, as before.
#[test]
fn a_sandbox_traces_its_shell_calls_where_the_tracer_is_available() {
    let w = world(&[]);
    let g = w.gateway(&w.gateway_token, &[(SANDBOX, USER, AGENT, true), ("sb-2", USER, "agent-2", true)]);
    let s = w.sandbox("box");
    let (a_dir, _) = w.new_sandbox(&s, &w.socket(SANDBOX), "a");
    let s2 = w.sandbox("box2");
    let (c_dir, _) = w.new_sandbox(&s2, &w.socket("sb-2"), "c");
    let script = "python3 tools/area_report.py";
    let reads = |session: &str| {
        w.sb.sql("SELECT r.path FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id WHERE c.session_id = ? AND c.tool_name = 'Bash' AND a.mode = 'read'", &[json!(session)])
    };
    for (inside, dir, session, trace) in [(&s, &a_dir, "sess-traced", "on"), (&s2, &c_dir, "sess-untraced", "off")] {
        let agent = w.agent(inside, session, dir).env("MASCC_SANDBOX_TRACE", trace);
        agent.bash(script, || {
            leave_trace(dir, script);
            String::new()
        });
        w.settle(inside, dir);
    }
    assert_eq!(reads("sess-traced"), vec![json!({"path": "pkg/geo.py"})], "the traced read is recorded");
    assert_eq!(reads("sess-untraced"), Vec::<Value>::new(), "without the tracer nothing is guessed");
    drop(g);
}

/// `mascc prepare` and `mascc abort` in a sandbox ask the coordinator, through the gateway: its work is prepared
/// against the target, then aborted (the coordinator records it), and a second abort finds no open work.
#[test]
fn a_sandbox_prepares_and_aborts_its_work_through_its_gateway() {
    let w = world(&[]);
    let (_g, s, a_dir, _) = sandbox_a(&w);
    let a = w.agent(&s, "sess-a", &a_dir);
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", "return w * h", "return h * w");
    commit_all(&a_dir, "sandbox: commutes");
    let r = w.mascc_in(&s, &["prepare", "--json"], &a_dir);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!((v["prepared"].as_bool(), v["target"].as_str()), (Some(true), Some("main")), "{v}");
    let id = v["txnId"].as_i64().unwrap();
    assert_eq!(w.sb.sql("SELECT COUNT(*) AS n FROM txn_event WHERE txn_id = ? AND kind = 'prepare'", &[json!(id)]), vec![json!({"n": 1})], "the coordinator recorded it as prepared");
    let r = w.mascc_in(&s, &["abort", "--reason", "not needed", "--json"], &a_dir);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!((v["txnId"].as_i64(), v["aborted"].as_bool()), (Some(id), Some(true)), "{v}");
    assert_eq!(w.sb.sql("SELECT status FROM txn WHERE id = ?", &[json!(id)]), vec![json!({"status": "aborted"})]);
    let r = w.mascc_in(&s, &["abort"], &a_dir);
    assert_eq!(r.code, 2, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("no open work"), "{}", r.stderr);
    let r = w.mascc_in(&s, &["abort", "--txn", "1"], &a_dir);
    assert_eq!(r.code, 2, "--txn is not for a sandbox: {}", r.stderr);
    let calls = w.logged(3, |r| r["method"] == "/mascc.v1.Mascc/Prepare" || r["method"] == "/mascc.v1.Mascc/Abort");
    assert!(calls.len() >= 2 && calls.iter().all(|r| r["sandbox"] == SANDBOX), "{calls:#?}");
}
