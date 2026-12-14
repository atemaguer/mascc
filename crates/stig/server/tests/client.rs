//! The SDK's client backend against an in-process `mascc serve`: the same calls give the same answers as the
//! in-process backend; `client::open` falls back to the store when no server answers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use mascc_stig_sdk::*;

static HOME: OnceLock<tempfile::TempDir> = OnceLock::new();

fn setup() {
    HOME.get_or_init(|| {
        let d = tempfile::Builder::new().prefix("mascc-serve-test-").tempdir().unwrap();
        let home = fs::canonicalize(d.path()).unwrap().join("home");
        fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);
        std::env::set_var("MASCC_HOME", home.join(".mascc"));
        std::env::set_var("MASCC_DAEMON", "off");
        for (k, v) in [("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@example.com"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@example.com"), ("GIT_CONFIG_NOSYSTEM", "1")] {
            std::env::set_var(k, v);
        }
        std::env::remove_var("MASCC_NOW");
        d
    });
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(cwd).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

const GEOMETRY: &str = "def area(width, height):\n    return width * height\n";

struct Repo {
    _dir: tempfile::TempDir,
    main: PathBuf,
}

impl Repo {
    fn new() -> Repo {
        setup();
        let dir = tempfile::Builder::new().prefix("mascc-serve-").tempdir().unwrap();
        let main = fs::canonicalize(dir.path()).unwrap().join("main");
        fs::create_dir_all(main.join("src")).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        fs::write(main.join("src/geometry.py"), GEOMETRY).unwrap();
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-qm", "init"]);
        for n in ["a", "b"] {
            git(&main, &["worktree", "add", "-q", "-b", n, &format!("../wt-{n}")]);
        }
        open(&main, OpenOptions::default()).unwrap().close().unwrap(); // enable it
        Repo { _dir: dir, main }
    }

    fn wt(&self, n: &str) -> PathBuf {
        fs::canonicalize(self.main.join(format!("../wt-{n}"))).unwrap()
    }

    fn socket(&self) -> PathBuf {
        let ctx = mascc_stig_git::context::RepoContext::resolve(&self.main).unwrap();
        mascc_stig_hooks::serve::socket_path(&ctx.data_dir)
    }
}

/// A server on its own thread; stopped by removing its socket.
struct Serving {
    socket: PathBuf,
    t: Option<std::thread::JoinHandle<i32>>,
}

/// The server, on its own thread. A server that finds the store's lock still held when the one before it has just
/// stopped (a process another thread of this test forked, before its exec, holds a copy of the lock's descriptor:
/// slow under load) exits as for another server; it is started again.
fn serve(r: &Repo) -> Serving {
    let socket = r.socket();
    let start = || {
        let mut o = mascc_stig_server::ServeOptions::new(&r.main);
        o.tick = Duration::from_millis(10);
        std::thread::spawn(move || mascc_stig_server::run(o))
    };
    let mut t = start();
    let until = Instant::now() + Duration::from_secs(30);
    while client::connect(&r.main, OpenOptions::default()).is_err() {
        assert!(Instant::now() < until, "the server did not start");
        if t.is_finished() {
            let code = t.join().unwrap();
            assert_eq!(code, mascc_stig_server::EXIT_ANOTHER_SERVER, "the server exited");
            t = start();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Serving { socket, t: Some(t) }
}

/// `client::connect` to a server that is up: it gives up on an answer after 50 ms (so that a hook falls back to the
/// store at once), which a loaded machine can exceed; what these tests check is the answers, so a connection that
/// timed out is tried again. A policy error is the server's answer: returned at once.
fn connect(r: &Repo, o: OpenOptions) -> Result<Mascc> {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        match client::connect(&r.main, o.clone()) {
            Err(e) if !e.is_policy() && Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            got => return got,
        }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
        if let Some(t) = self.t.take() {
            assert_eq!(t.join().unwrap(), 0);
        }
    }
}

/// b reads geometry.py, a changes area's signature: b's invalidations, and a's landing.
fn scenario(m: &Mascc, r: &Repo) -> (Warnings, LandResult, Option<Lease>) {
    let a = m.begin(BeginOptions::new(r.wt("a")).agent("alice")).unwrap();
    let b = m.begin(BeginOptions::new(r.wt("b")).agent("bob")).unwrap();
    b.observe(ReadObservation::new("src/geometry.py")).unwrap();
    let after = GEOMETRY.replace("def area(width, height):", "def area(width, height, unit):");
    fs::write(r.wt("a").join("src/geometry.py"), &after).unwrap();
    a.observe(WriteObservation { before: Some(GEOMETRY.into()), after: Some(after), ..WriteObservation::new("src/geometry.py") }).unwrap();
    // b only read it: the stale read comes with the digest (a natural break of the listener's).
    let w = b.invalidations_with(&InvalidationsOptions { digest: true, ..Default::default() }).unwrap();
    git(&r.wt("a"), &["commit", "-qam", "unit"]);
    let landed = a.commit(&LandOptions::default()).unwrap();
    let lease = b.lease().unwrap();
    let txn = lease.as_ref().map(|_| ());
    let aborted = b.abort(&AbortOptions::default()).unwrap();
    assert!(aborted.id > 0 && txn.is_some(), "{aborted:?}");
    (w, landed, lease)
}

#[test]
fn the_client_gives_the_answers_of_the_store() {
    let local_repo = Repo::new();
    let local = open(&local_repo.main, OpenOptions::default()).unwrap();
    let (lw, ll, llease) = scenario(&local, &local_repo);

    let r = Repo::new();
    let _s = serve(&r);
    let m = connect(&r, OpenOptions::default()).unwrap();
    let rev0 = m.revision().unwrap();
    let (w, l, lease) = scenario(&m, &r);
    assert!(m.revision().unwrap() > rev0);
    // Each assertion names both sides: a failure seen once under load must say what differed.
    assert_eq!(w.warnings.len(), lw.warnings.len(), "through the server: {w:?}\nin process: {lw:?}");
    assert!(!w.warnings.is_empty(), "{w:?}");
    assert_eq!(w.warnings[0].kind, lw.warnings[0].kind);
    assert_eq!((&w.warnings[0].severity, &w.warnings[0].path, &w.warnings[0].symbol), (&lw.warnings[0].severity, &lw.warnings[0].path, &lw.warnings[0].symbol));
    assert_eq!(l.result, ll.result, "through the server: {l:?}\nin process: {ll:?}");
    assert_eq!(l.result, LandOutcome::Landed, "{l:?}");
    assert_eq!(lease.map(|l| l.state), llease.map(|l| l.state));
    // Errors keep their codes.
    let e = m.begin(BeginOptions::new("/")).unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::NotAWorkspace));
    m.close().unwrap();
}

#[test]
fn open_falls_back_to_the_store_without_a_server() {
    let r = Repo::new();
    assert!(client::connect(&r.main, OpenOptions::default()).is_err());
    let t = Instant::now();
    let m = client::open(&r.main, OpenOptions::default()).unwrap();
    assert!(t.elapsed() < Duration::from_secs(2));
    let a = m.begin(BeginOptions::new(r.wt("a"))).unwrap();
    a.observe(ReadObservation::new("src/geometry.py")).unwrap();
    assert!(m.revision().unwrap() > 0);
}

#[test]
fn the_sdk_client_goes_on_after_a_server_restart_without_a_new_begin() {
    let r = Repo::new();
    let s = serve(&r);
    let m = connect(&r, OpenOptions::default()).unwrap();
    let a = m.begin(BeginOptions::new(r.wt("a")).agent("alice")).unwrap();
    let b = m.begin(BeginOptions::new(r.wt("b")).agent("bob")).unwrap();
    b.observe(ReadObservation::new("src/geometry.py")).unwrap();
    drop(s); // the server exits
    let _s = serve(&r);
    // The same Mascc and the same transactions: the channel reconnects, the handles name the same work.
    let after = GEOMETRY.replace("def area(width, height):", "def area(width, height, unit):");
    fs::write(r.wt("a").join("src/geometry.py"), &after).unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        match a.observe(WriteObservation { before: Some(GEOMETRY.into()), after: Some(after.clone()), ..WriteObservation::new("src/geometry.py") }) {
            Ok(_) => break,
            Err(e) => {
                assert!(Instant::now() < until, "no reconnect: {e}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    assert_eq!(b.invalidations_with(&InvalidationsOptions { digest: true, ..Default::default() }).unwrap().len(), 1);
}

#[test]
fn an_invalid_policy_fails_when_the_client_connects() {
    let r = Repo::new();
    let _s = serve(&r);
    let o = OpenOptions { policy: Some(serde_json::json!({ "warn": { "relevance": "everything" } })), ..Default::default() };
    let e = connect(&r, o.clone()).err().unwrap();
    assert!(e.is_policy() && e.to_string().contains("warn.relevance"), "{e}");
    // open does not fall back to the store on a policy error.
    assert!(client::open(&r.main, o).err().unwrap().is_policy());
}

#[test]
fn the_hook_call_runs_an_event_as_the_hook_does() {
    let r = Repo::new();
    let _s = serve(&r);
    let ctx = mascc_stig_git::context::RepoContext::resolve(&r.main).unwrap();
    let sock = mascc_stig_hooks::serve::socket_path(&ctx.data_dir);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let input = serde_json::json!({ "session_id": "s1", "hook_event_name": "PreToolUse", "tool_name": "Read", "tool_use_id": "tu-1",
        "tool_input": { "file_path": r.wt("a").join("src/geometry.py").to_string_lossy() }, "cwd": r.wt("a").to_string_lossy() });
    let out = rt.block_on(async {
        let ch = mascc_proto::connect_unix(mascc_proto::unix_endpoint(), move || mascc_stig_hooks::serve::connect(&sock)).await.unwrap();
        let mut c = mascc_proto::v1::mascc_client::MasccClient::new(ch);
        let req = mascc_proto::v1::HookRequest { args: vec!["--agent".into(), "claude-code".into()], input: input.to_string(), cwd: r.wt("a").to_string_lossy().into_owned(), env: mascc_stig_hooks::serve::env_digest(), elapsed: 0.0, ..Default::default() };
        let out = c.hook(req).await.unwrap().into_inner();
        let st = c.status(mascc_proto::v1::StatusRequest {}).await.unwrap().into_inner();
        (out, st)
    });
    assert_eq!(out.0.exit, 0, "{:?}", out.0);
    assert!(out.0.header.unwrap().revision > 0);
    assert_eq!(out.1.hooks, 1);
    // The hook's own way to the server (mascc-stig-hooks `hook_via_server`): the same call, answered. It gives up when the
    // server does not speak within 50 ms of connecting (the hook then works on the store), which a loaded machine can
    // make it miss; given up, it sent nothing: tried again.
    let args = vec!["--agent".to_string(), "claude-code".to_string()];
    let input = input.to_string().replace("tu-1", "tu-2");
    let until = Instant::now() + Duration::from_secs(30);
    let served = loop {
        match mascc_stig_hooks::serve::hook_via_server(&ctx.data_dir, &args, &input, &r.wt("a"), 0.0, Duration::from_secs(30)) {
            None if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            got => break got,
        }
    };
    assert_eq!(served.map(|o| o.code), Some(0));
    let hooks = rt.block_on(async {
        let sock = mascc_stig_hooks::serve::socket_path(&ctx.data_dir);
        let ch = mascc_proto::connect_unix(mascc_proto::unix_endpoint(), move || mascc_stig_hooks::serve::connect(&sock)).await.unwrap();
        mascc_proto::v1::mascc_client::MasccClient::new(ch).status(mascc_proto::v1::StatusRequest {}).await.unwrap().into_inner().hooks
    });
    assert_eq!(hooks, 2, "the hook's call was served");
}

/// A hook event turns the parsers off for itself (mascc-stig-live `symbols::set_ready`), on its own thread: a call of the SDK
/// on another thread of the same process meanwhile still judges by symbols. When the switch was the whole process's,
/// an in-process server's hook running beside the in-process SDK (this file's tests, in parallel, under load) made
/// `the_client_gives_the_answers_of_the_store` see a stale read without its symbol.
#[test]
fn a_hook_events_parsers_switch_is_its_own_threads() {
    let off = std::sync::Arc::new(std::sync::Barrier::new(2));
    let done = std::sync::Arc::new(std::sync::Barrier::new(2));
    let (o, d) = (off.clone(), done.clone());
    let hook = std::thread::spawn(move || {
        mascc_stig_live::symbols::set_ready(false);
        o.wait();
        d.wait();
        mascc_stig_live::symbols::set_ready(true);
    });
    off.wait();
    let r = Repo::new();
    let m = open(&r.main, OpenOptions::default()).unwrap();
    let (w, _, _) = scenario(&m, &r);
    done.wait();
    hook.join().unwrap();
    assert_eq!(w.warnings.first().and_then(|w| w.symbol.as_deref()), Some("area"), "{w:?}");
}
