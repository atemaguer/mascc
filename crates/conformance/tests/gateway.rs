//! The gateway, a sandbox's one link out (spec/grpc.md "Gateways"). One host simulates it:
//! the coordinator (the sandbox's main checkout, its store and `mascc serve --listen` on localhost with TLS and
//! tokens), `mascc gateway` outside the sandbox, and a sandbox: its own HOME, no `MASCC_SERVER`, no token, no CA and no
//! path to the shared remote; only the gateway's socket, and `git-remote-mascc` on its PATH. Everything the sandbox
//! does with mascc and git goes through that socket.

use mascc_conformance::gateway_kit::*;
use mascc_conformance::scenario::AREA_SIG;
use mascc_conformance::*;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

fn commit_all(w: &World, s: &Inside, clone: &Path, msg: &str) {
    assert_eq!(w.git_in(s, &["add", "-A"], clone).code, 0);
    let r = w.git_in(s, &["commit", "-q", "-m", msg], clone);
    assert_eq!(r.code, 0, "{}", r.stderr);
}

fn method(r: &Value) -> &str {
    r["method"].as_str().unwrap_or("")
}

/// Fetch and push through the helper and the gateway; each one is in the log, with the refs a push sent. A sandbox
/// without git in the configuration is refused, clearly.
#[test]
fn git_fetch_and_push_go_through_the_gateway_and_each_is_logged() {
    let w = World::new();
    let _g = w.gateway(&w.gateway_token, &[(SANDBOX, USER, AGENT, true), ("sb-nogit", USER, "agent-2", false)]);
    let s = w.sandbox("sandbox");
    let url = format!("mascc::{}", w.socket(SANDBOX).s());
    let r = w.git_in(&s, &["clone", "-q", &url, "work"], &s.root);
    assert_eq!(r.code, 0, "clone: {}", r.stderr);
    let work = s.root.join("work");
    assert!(work.join("pkg/geo.py").exists(), "the clone has the target's files");

    // Push a branch.
    std::fs::write(work.join("NOTES.md"), "from the sandbox\n").unwrap();
    commit_all(&w, &s, &work, "sandbox: notes");
    let head = w.git_in(&s, &["rev-parse", "HEAD"], &work).stdout.trim().to_string();
    let r = w.git_in(&s, &["push", "-q", "origin", "HEAD:refs/heads/sb-work"], &work);
    assert_eq!(r.code, 0, "push: {}", r.stderr);
    assert_eq!(git(&w.sb.main, &["--git-dir", &w.remote, "rev-parse", "refs/heads/sb-work"]), head, "the shared remote has it");

    // Fetch what another pushed to the shared remote.
    git(&w.sb.main, &["push", "-q", &w.remote, "HEAD:refs/heads/from-coordinator"]);
    let r = w.git_in(&s, &["fetch", "-q", "origin", "from-coordinator"], &work);
    assert_eq!(r.code, 0, "fetch: {}", r.stderr);

    // Each request is in the log: the clone, the push with its ref, the fetch.
    let git_log = w.logged(3, |r| r["kind"] == "git" && r["sandbox"] == SANDBOX);
    let services: Vec<&str> = git_log.iter().map(|r| r["service"].as_str().unwrap_or("")).collect();
    assert_eq!(services, ["git-upload-pack", "git-receive-pack", "git-upload-pack"], "{git_log:#?}");
    for r in &git_log {
        assert_eq!((r["user"].as_str(), r["agent"].as_str(), r["result"].as_str()), (Some(USER), Some(AGENT), Some("ok")), "{r}");
        assert!(r["ts"].as_str().is_some_and(|t| t.ends_with('Z')) && r["ms"].is_i64(), "{r}");
    }
    assert_eq!(git_log[1]["refs"], json!([{ "ref": "refs/heads/sb-work", "old": "0".repeat(40), "new": head, "result": "ok" }]));

    // A sandbox whose configuration has no remote: no git at all, and the message says why.
    let other = w.sandbox("other");
    let url = format!("mascc::{}", w.socket("sb-nogit").s());
    let r = w.git_in(&other, &["clone", "-q", &url, "work"], &other.root);
    assert_ne!(r.code, 0);
    assert!(r.stderr.contains("relays no git for the sandbox sb-nogit"), "{}", r.stderr);
    let refused = w.logged(1, |r| r["sandbox"] == "sb-nogit");
    assert_eq!((refused[0]["kind"].as_str(), refused[0]["result"].as_str()), (Some("git"), Some("error")), "{refused:?}");
}

/// A sandbox joins, works through hooks and lands, all through its gateway; the coordinator records the gateway's
/// identity (user, agent, sandbox), not what the sandbox claims (MASCC_MACHINE, MASCC_AGENT), and the log has every
/// call.
#[test]
fn a_sandbox_works_and_lands_through_its_gateway_under_the_gateways_identity() {
    let w = World::new();
    let _g = w.gateway(&w.gateway_token, &[(SANDBOX, USER, AGENT, true)]);
    let s = w.sandbox("sandbox");
    let (clone, joined) = w.join(&s, &w.socket(SANDBOX), "a");
    assert_eq!((joined["user"].as_str(), joined["machine"].as_str()), (Some(USER), Some(SANDBOX)), "the gateway's identity: {joined}");
    assert_eq!(git(&clone, &["config", "mascc.machine"]), SANDBOX, "the clone records the machine the coordinator gave it");

    let a = w.agent(&s, "sess-a", &clone);
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    a.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    let r = w.mascc_in(&s, &["workspace", "publish"], &clone);
    assert_eq!(r.code, 0, "publish: {}{}", r.stdout, r.stderr);
    let rows = w.sb.sql("SELECT machine, user, owner FROM workspace WHERE kind = 'sandbox'", &[]);
    assert_eq!(rows, vec![json!({"machine": SANDBOX, "user": USER, "owner": AGENT})]);
    let label = w.sb.sql("SELECT label FROM session WHERE id = 'sess-a'", &[]);
    assert_eq!(label, vec![json!({"label": AGENT})], "the agent is the gateway's tag, not MASCC_AGENT");
    let calls = w.sb.sql("SELECT COUNT(*) AS n FROM call WHERE session_id = 'sess-a'", &[]);
    assert_eq!(calls[0]["n"], json!(3));

    commit_all(&w, &s, &clone, "sandbox: unit");
    let r = w.mascc_in(&s, &["land", "--json"], &clone);
    let v: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|_| panic!("land --json (exit {}): {}{}", r.code, r.stdout, r.stderr));
    assert_eq!((r.code, v["results"][0]["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{v:#}");
    let main = git(&w.sb.main, &["--git-dir", &w.remote, "show", "refs/heads/main:pkg/geo.py"]);
    assert!(main.contains(AREA_SIG.1.lines().next().unwrap().trim()), "the landing is on the shared remote: {main}");

    // The log: each call the sandbox made, by method, under the gateway's identity; the pushes of its state.
    let grpc = w.logged(1, |r| r["kind"] == "grpc" && method(r).ends_with("/Commit"));
    assert_eq!(grpc.len(), 1, "one Commit: {grpc:?}");
    let all = w.log();
    for m in ["/mascc.v1.Mascc/RegisterWorkspace", "/mascc.v1.Mascc/Forward", "/mascc.v1.Mascc/Open", "/mascc.v1.Mascc/Commit"] {
        assert!(all.iter().any(|r| method(r) == m && r["result"] == "ok"), "{m} is logged: {all:#?}");
    }
    assert!(all.iter().all(|r| r["sandbox"] == SANDBOX && r["user"] == USER && r["agent"] == AGENT), "{all:#?}");
    let wip = format!("refs/mascc/wip/{}", joined["id"].as_str().unwrap());
    assert!(
        all.iter().any(|r| r["service"] == "git-receive-pack" && r["refs"].as_array().is_some_and(|refs| refs.iter().any(|x| x["ref"] == json!(wip) && x["result"] == "ok"))),
        "the clone's pushes of its state are logged with their ref: {all:#?}"
    );
}

/// What a sandbox sends about itself never wins over the gateway's tag: its own identity metadata and token are
/// dropped, and its claims in requests (machine, owner, agent) are replaced. A sandbox may not work in another
/// sandbox's workspace. Every call is in the log.
#[test]
fn the_gateways_identity_wins_over_a_sandboxs_claims() {
    let w = World::new();
    let _g = w.gateway(&w.gateway_token, &[(SANDBOX, USER, AGENT, true), ("sb-2", USER, "agent-2", true)]);
    let conn = GrpcConn::open(&w.socket(SANDBOX));
    // The sandbox's own claims: another user, agent and sandbox, and alice's token.
    #[derive(Clone)]
    struct Claims(String);
    impl tonic::service::Interceptor for Claims {
        fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
            let m = req.metadata_mut();
            m.insert("mascc-identity-user", "mallory".parse().unwrap());
            m.insert("mascc-identity-agent", "mallory-agent".parse().unwrap());
            m.insert("mascc-identity-sandbox", "sb-2".parse().unwrap());
            m.insert("authorization", format!("Bearer {}", self.0).parse().unwrap());
            Ok(req)
        }
    }
    let liar = MasccClient::with_interceptor(conn.channel.clone(), Claims(w.user_token.clone()));
    type Liar = MasccClient<tonic::codegen::InterceptedService<tonic::transport::Channel, Claims>>;
    type Answer = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, tonic::Status>>>>;
    let call = |f: &dyn Fn(Liar) -> Answer| conn.rt.block_on(f(liar.clone()));
    let mut calls = 0;

    let open = call(&|mut c| Box::pin(async move { c.open(pb::OpenRequest::default()).await.map(|r| json!(r.into_inner().user)) }));
    calls += 1;
    assert_eq!(open.unwrap(), json!(USER), "Open says who the coordinator takes the sandbox to be");

    let ws = call(&|mut c| {
        Box::pin(async move {
            let req = pb::RegisterWorkspaceRequest {
                workspace: Some(pb::WorkspaceLocator { kind: "clone".into(), locator: "/work/x".into() }),
                owner: Some("mallory-owner".into()),
                machine: Some("mallory-machine".into()),
                clone_id: Some("c0ffee".into()),
            };
            c.register_workspace(req).await.map(|r| {
                let r = r.into_inner();
                json!({ "id": r.id, "machine": r.machine, "user": r.user })
            })
        })
    })
    .expect("RegisterWorkspace");
    calls += 1;
    assert_eq!((ws["machine"].as_str(), ws["user"].as_str()), (Some(SANDBOX), Some(USER)), "{ws}");
    let id = ws["id"].as_str().unwrap().to_string();
    assert_eq!(w.sb.sql("SELECT owner, user FROM workspace WHERE id = ?", &[json!(id)]), vec![json!({"owner": AGENT, "user": USER})]);

    let id2 = id.clone();
    let begun = call(&|mut c| {
        let id = id2.clone();
        Box::pin(async move {
            let req = pb::BeginRequest { r#where: Some(pb::begin_request::Where::WorkspaceId(id)), agent: Some("mallory-agent".into()), session: Some("sess-x".into()), task: None, owner: None };
            c.begin(req).await.map(|r| json!(r.into_inner().txn.and_then(|t| t.agent)))
        })
    });
    calls += 1;
    assert_eq!(begun.unwrap(), json!(AGENT), "the handle's agent is the gateway's tag");

    // Another sandbox (same user, its own gateway socket) may not work in this one's workspace.
    let other = GrpcConn::open(&w.socket("sb-2"));
    let id3 = id.clone();
    let r = other.call(|mut c| async move {
        let req = pb::BeginRequest { r#where: Some(pb::begin_request::Where::WorkspaceId(id3)), agent: None, session: Some("sess-y".into()), task: None, owner: None };
        c.begin(req).await
    });
    let e = r.expect_err("another sandbox's workspace");
    assert_eq!(e.code(), "forbidden", "{e:?}");
    assert!(e.error.message.contains("sandbox sb-2"), "{e:?}");

    // The log has each call, once, under the gateway's identity.
    let mine = w.logged(calls, |r| r["sandbox"] == SANDBOX && r["kind"] == "grpc");
    let methods: Vec<&str> = mine.iter().map(method).collect();
    assert_eq!(methods, ["/mascc.v1.Mascc/Open", "/mascc.v1.Mascc/RegisterWorkspace", "/mascc.v1.Mascc/Begin"], "{mine:#?}");
    assert!(mine.iter().all(|r| r["user"] == USER && r["agent"] == AGENT && r["status"] == 0 && r["result"] == "ok"), "{mine:#?}");
    let theirs = w.logged(1, |r| r["sandbox"] == "sb-2");
    assert_eq!(theirs.len(), 1, "{theirs:#?}");
    assert_eq!((theirs[0]["method"].as_str(), theirs[0]["status"].as_i64(), theirs[0]["result"].as_str()), (Some("/mascc.v1.Mascc/Begin"), Some(7), Some("error")), "PERMISSION_DENIED is logged: {theirs:#?}");
}

/// A gateway whose token is not a gateway's (a user's token): the coordinator ignores the identity metadata it adds.
/// The calls act as the token's user, and the request's own fields stand.
#[test]
fn a_user_tokens_identity_metadata_is_ignored() {
    let w = World::new();
    let _g = w.gateway(&w.user_token, &[(SANDBOX, USER, AGENT, true)]);
    let conn = GrpcConn::open(&w.socket(SANDBOX));
    let open = conn.ok("Open", |mut c| async move { c.open(pb::OpenRequest::default()).await });
    assert_eq!(open.user, "alice", "the token's user, not the gateway's tag");
    let ws = conn.ok("RegisterWorkspace", |mut c| async move {
        let req = pb::RegisterWorkspaceRequest {
            workspace: Some(pb::WorkspaceLocator { kind: "clone".into(), locator: "/work/x".into() }),
            owner: None,
            machine: Some("m-own".into()),
            clone_id: Some("c0ffee".into()),
        };
        c.register_workspace(req).await
    });
    assert_eq!((ws.machine.as_str(), ws.user.as_deref()), ("m-own", Some("alice")));
    let id = ws.id.clone();
    let h = conn.ok("Begin", |mut c| async move {
        let req = pb::BeginRequest { r#where: Some(pb::begin_request::Where::WorkspaceId(id)), agent: Some("my-agent".into()), session: Some("sess-x".into()), task: None, owner: None };
        c.begin(req).await
    });
    assert_eq!(h.txn.and_then(|t| t.agent).as_deref(), Some("my-agent"));
}

/// The gateway goes away (its socket with it): git in the sandbox fails and says why; the hooks still answer at once
/// and their events queue; when the gateway is back, the forwarding process delivers them.
#[test]
fn without_its_gateway_a_sandbox_cant_fetch_and_its_events_queue() {
    let w = World::new();
    let g = w.gateway(&w.gateway_token, &[(SANDBOX, USER, AGENT, true)]);
    let s = w.sandbox("sandbox");
    let (clone, _) = w.join(&s, &w.socket(SANDBOX), "a");
    let a = w.agent(&s, "sess-a", &clone);
    a.read("pkg/geo.py");
    assert_eq!(w.mascc_in(&s, &["workspace", "publish"], &clone).code, 0);
    let calls = || w.sb.sql("SELECT COUNT(*) AS n FROM call WHERE session_id = 'sess-a'", &[])[0]["n"].as_i64().unwrap();
    assert_eq!(calls(), 1);
    drop(g);
    assert!(!w.socket(SANDBOX).exists(), "the gateway removes its socket when it stops");

    let r = w.git_in(&s, &["fetch", "origin"], &clone);
    assert_ne!(r.code, 0);
    assert!(r.stderr.contains("can't reach the gateway") && r.stderr.contains("ask the operator to start it"), "{}", r.stderr);
    let t0 = Instant::now();
    a.read("pkg/report.py");
    a.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return 2\n\n\ndef summary(w, h):");
    assert!(t0.elapsed() < Duration::from_secs(20), "the hook never waits for the gateway");
    let queued = std::fs::read_dir(clone.join(".git/mascc-remote/queue")).unwrap().count();
    assert!(queued >= 4, "the events wait in the sandbox ({queued})");
    let r = w.mascc_in(&s, &["workspace", "publish"], &clone);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("gateway") || r.stderr.contains(w.socket(SANDBOX).s()), "{}", r.stderr);

    let _back = w.start_gateway();
    let until = Instant::now() + Duration::from_secs(60);
    while calls() < 3 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(calls(), 3, "the queued events were delivered once the gateway was back");
    let r = w.git_in(&s, &["fetch", "-q", "origin"], &clone);
    assert_eq!(r.code, 0, "{}", r.stderr);
}
