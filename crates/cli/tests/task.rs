//! `mascc task` against a served board: `mascc board serve --test` for a project in a temporary directory with no git
//! repository, and every command run as the binary, in that directory, as a user would (spec/cli.md "mascc task").
#![cfg(feature = "board")]

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PROJECT: &str = "tasks";

struct Served {
    dir: tempfile::TempDir,
    server: Child,
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    /// The last line of stdout as JSON.
    fn json(&self) -> Value {
        let line = self.stdout.lines().last().unwrap_or_else(|| panic!("no output; stderr: {}", self.stderr));
        serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}\nstderr: {}", self.stderr))
    }
}

impl Served {
    fn start() -> Served {
        // Short, under /tmp: the socket's path must fit in a socket address.
        let dir = tempfile::Builder::new().prefix("mtc-").tempdir_in("/tmp").unwrap();
        let server = Command::new(env!("CARGO_BIN_EXE_mascc"))
            .args(["board", "serve", "--project", PROJECT, "--test"])
            .current_dir(dir.path())
            .env("MASCC_HOME", dir.path().join("h"))
            .env("GIT_CEILING_DIRECTORIES", "/tmp")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let s = Served { dir, server };
        let until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < until {
            if s.mascc(&["board", "open", "--json"]).code == 0 {
                assert!(!s.dir.path().join(".git").exists());
                return s;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the board server did not answer");
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mascc"));
        c.args(args)
            .current_dir(self.dir.path())
            .env("MASCC_HOME", self.dir.path().join("h"))
            .env("MASCC_BOARD_PROJECT", PROJECT)
            .env("GIT_CEILING_DIRECTORIES", "/tmp")
            .env_remove("MASCC_BOARD_TASK")
            .env_remove("MASCC_BOARD_TASK_TOKEN")
            .env_remove("MASCC_BOARD_SERVER")
            .env_remove("MASCC_BOARD_PROFILE")
            .env_remove("MASCC_BOARD");
        c
    }

    fn mascc(&self, args: &[&str]) -> Out {
        let o = self.command(args).stdin(Stdio::null()).output().unwrap();
        Out { code: o.status.code().unwrap_or(-1), stdout: String::from_utf8_lossy(&o.stdout).into(), stderr: String::from_utf8_lossy(&o.stderr).into() }
    }

    /// `mascc task <args> --json`, which must succeed: its answer.
    fn task(&self, args: &[&str]) -> Value {
        let mut v = vec!["task"];
        v.extend_from_slice(args);
        v.push("--json");
        let o = self.mascc(&v);
        assert_eq!(o.code, 0, "mascc {v:?}: {}{}", o.stdout, o.stderr);
        o.json()
    }

    /// `mascc task <args> --json`, which must fail with `code`: the error.
    fn task_err(&self, args: &[&str], code: &str) -> Value {
        let mut v = vec!["task"];
        v.extend_from_slice(args);
        v.push("--json");
        let o = self.mascc(&v);
        assert_ne!(o.code, 0, "mascc {v:?} succeeded: {}", o.stdout);
        let e = o.json()["error"].clone();
        assert_eq!(e["code"], code, "mascc {v:?}: {e}");
        e
    }

    fn create(&self, title: &str, extra: &[&str]) -> String {
        let mut v = vec!["create", "dev", title];
        v.extend_from_slice(extra);
        self.task(&v)["task"]["id"].as_str().unwrap().to_string()
    }

    fn state(&self, task: &str) -> (String, bool) {
        let t = &self.task(&["get", task])["task"]["task"];
        (t["state"].as_str().unwrap().to_string(), t["ready"].as_bool().unwrap_or(false))
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let p = self.dir.path().join(name);
        std::fs::write(&p, text).unwrap();
        p
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        unsafe { libc::kill(self.server.id() as libc::pid_t, libc::SIGTERM) };
        let _ = self.server.wait();
    }
}

fn ids(v: &Value) -> Vec<String> {
    v["tasks"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap().to_string()).collect()
}

#[test]
fn a_task_from_creation_to_done() {
    let s = Served::start();
    let a = s.create("first", &["the first task", "--label", "area=cli", "--scope", "src/", "--accept", "it builds", "--accept-command", "make", "--max-attempts", "2"]);
    let b = s.create("second", &["--needs", &a]);
    let got = s.task(&["get", &a]);
    let t = &got["task"]["task"];
    assert_eq!((t["state"].as_str(), t["ready"].as_bool()), (Some("open"), Some(true)), "{got}");
    assert_eq!(t["acceptance"]["command"], "make");
    assert_eq!(t["scope"][0], "src/");
    assert_eq!(t["maxAttempts"], 2);
    assert_eq!(got["task"]["text"], "the first task");
    assert_eq!(s.state(&b), ("open".into(), false));
    assert_eq!(ids(&s.task(&["ready", "dev"])), vec![a.clone()]);
    assert_eq!(ids(&s.task(&["list", "dev", "--label", "area=cli"])), vec![a.clone()]);

    // Claim, renew with progress and a phase, block and unblock, complete with the token.
    let c = s.task(&["claim", &a]);
    let token = c["claim"]["token"].as_i64().unwrap().to_string();
    assert_eq!(c["task"]["task"]["state"], "claimed");
    s.task_err(&["renew", &a], "usage");
    let r = s.task(&["renew", &a, "--claim-token", &token, "--progress", "half way", "--phase", "active"]);
    assert_eq!(r["state"], "active");
    let blocked = s.task(&["block", &a, "which flag?", "--claim-token", &token]);
    assert_eq!(blocked["task"]["task"]["state"], "input_required");
    assert_eq!(s.task(&["unblock", &a, "--claim-token", &token])["task"]["task"]["state"], "active");
    let stale = s.task_err(&["complete", &a, "done", "--claim-token", "1"], "claim-lost");
    assert_eq!(stale["reason"], "stale");
    let done = s.task(&["complete", &a, "it builds", "--claim-token", &token]);
    assert_eq!(done["task"]["task"]["state"], "done");
    assert_eq!(done["readied"], serde_json::json!([b.clone()]));
    let got = s.task(&["get", &a, "--thread"]);
    assert_eq!(got["task"]["task"]["result"]["text"], "it builds");
    assert_eq!(got["task"]["task"]["progress"], "half way");
    assert!(got["items"].as_array().unwrap().iter().any(|i| i["text"] == "which flag?"), "{got}");
    s.task_err(&["cancel", &a], "terminal");

    // Release gives it back; assign raises the cap; cancel ends it.
    let token = s.task(&["claim", "--ready", "dev"])["claim"]["token"].as_i64().unwrap().to_string();
    assert_eq!(s.task(&["release", &b, "--claim-token", &token, "--reason", "later"])["task"]["task"]["state"], "open");
    assert_eq!(s.task(&["assign", &b, "--max-attempts", "7"])["task"]["task"]["maxAttempts"], 7);
    s.task_err(&["assign", &b], "usage");
    assert_eq!(s.task(&["cancel", &b, "--reason", "not needed"])["task"]["task"]["state"], "canceled");
    assert_eq!(ids(&s.task(&["list", "--state", "canceled"])), vec![b.clone()]);
    assert_eq!(ids(&s.task(&["list", "--state", "done,canceled"])).len(), 2);

    // The owner fails a task without a claim.
    let c = s.create("third", &[]);
    assert_eq!(s.task(&["fail", &c, "gave up"])["task"]["task"]["state"], "failed");

    // Human output names the task by its short key and its id, and its state (board.md §15.4).
    let o = s.mascc(&["task", "list", "dev"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains(&format!("dev-1 {a} done: first")), "{}", o.stdout);
    assert_eq!(s.task(&["get", "dev-1"])["task"]["id"], a.as_str(), "a short key for the id");
    // `mascc board task` is the same command.
    assert_eq!(s.mascc(&["board", "task", "list", "dev", "--json"]).code, 0);
}

#[test]
fn edges_link_depend_unlink() {
    let s = Served::start();
    let d = s.create("d", &[]);
    let e = s.create("e", &[]);
    let edge = s.task(&["depend", &e, "--on", &d]);
    assert_eq!((edge["edge"]["type"].as_str(), edge["edge"]["fromItem"].as_str(), edge["edge"]["blocking"].as_bool()), (Some("blocks"), Some(d.as_str()), Some(true)));
    assert_eq!(s.state(&e), ("open".into(), false));
    s.task_err(&["link", &e, &d, "blocks"], "cycle");
    s.task(&["unlink", edge["edge"]["id"].as_str().unwrap()]);
    assert_eq!(s.state(&e), ("open".into(), true));
    let rel = s.task(&["link", &d, &e, "related", "--data", r#"{"why": "same file"}"#]);
    assert_eq!(rel["edge"]["data"]["why"], "same file");
    assert_eq!(s.task(&["link", &d, &e, "related"])["existed"], true);
    s.task(&["unlink", &d, &e, "related"]);
    s.task_err(&["unlink", &d, &e, "related"], "not-found");
    s.task_err(&["link", &d, &e], "usage");
}

#[test]
fn a_plan_from_a_file_is_all_or_nothing() {
    let s = Served::start();
    let plan = s.file(
        "plan.json",
        r#"{"channel": "dev", "tasks": [
            {"key": "build", "title": "build it", "acceptance": {"text": "green", "command": "make"}},
            {"key": "test", "title": "test it", "needs": ["build"], "labels": {"area": "qa"}},
            {"key": "docs", "title": "document it"}],
          "edges": [{"from": "test", "to": "docs", "type": "related"}]}"#,
    );
    let p = s.task(&["plan", plan.to_str().unwrap()]);
    let (build, test) = (p["ids"]["build"].as_str().unwrap().to_string(), p["ids"]["test"].as_str().unwrap().to_string());
    assert_eq!(p["tasks"].as_array().unwrap().len(), 3);
    assert_eq!(s.state(&test), ("open".into(), false));
    let mut ready = ids(&s.task(&["ready", "dev"]));
    ready.sort();
    let mut want = vec![build.clone(), p["ids"]["docs"].as_str().unwrap().to_string()];
    want.sort();
    assert_eq!(ready, want);

    // A cycle: nothing of the plan is created. The channel comes from the command line, the tasks are a list.
    let cyclic = s.file("cycle.json", r#"[{"key": "x", "title": "x", "needs": ["y"]}, {"key": "y", "title": "y", "needs": ["x"]}]"#);
    s.task_err(&["plan", "ops", cyclic.to_str().unwrap()], "cycle");
    assert!(ids(&s.task(&["list", "ops"])).is_empty());
    // Bad files are usage errors, before any call.
    let bad = s.file("bad.json", r#"{"tasks": [{"title": "no key"}]}"#);
    let e = s.task_err(&["plan", "dev", bad.to_str().unwrap()], "usage");
    assert!(e["message"].as_str().unwrap().contains("tasks[0]"), "{e}");
    let o = s.mascc(&["task", "plan", "dev", s.path().join("missing.json").to_str().unwrap()]);
    assert_eq!(o.code, 2);
}

#[test]
fn run_settles_by_exit_code() {
    let s = Served::start();
    let ok = s.create("succeeds", &[]);
    let o = s.mascc(&["task", "run", "--ready", "dev", "--", "sh", "-c", r#"echo "task $MASCC_BOARD_TASK token $MASCC_BOARD_TASK_TOKEN"; echo all good"#]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains(&format!("task {ok} token ")), "{}", o.stdout);
    let got = s.task(&["get", &ok]);
    assert_eq!(got["task"]["task"]["state"], "done");
    assert!(got["task"]["task"]["result"]["text"].as_str().unwrap().contains("all good"), "{got}");

    // A failure fails the task, with the last lines of the output; the exit status is the command's.
    let bad = s.create("fails", &[]);
    let o = s.mascc(&["task", "run", &bad, "--json", "--", "sh", "-c", "echo step one; echo it broke >&2; exit 3"]);
    assert_eq!(o.code, 3, "{}{}", o.stdout, o.stderr);
    let v = o.json();
    assert_eq!((v["exit"].as_i64(), v["task"]["task"]["state"].as_str()), (Some(3), Some("failed")), "{v}");
    let result = v["task"]["task"]["result"]["text"].as_str().unwrap();
    assert!(result.starts_with("exit status 3") && result.contains("step one") && result.contains("it broke"), "{result}");
    // With --json the command's stdout went to stderr.
    assert!(o.stderr.contains("step one"), "{}", o.stderr);

    // The command uses the claim through the environment: `mascc task renew` takes MASCC_BOARD_TASK and its token.
    let third = s.create("reports progress", &[]);
    let mascc = env!("CARGO_BIN_EXE_mascc");
    let o = s.mascc(&["task", "run", &third, "--", "sh", "-c", &format!("{mascc} task renew --progress 'from inside' --json")]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(s.task(&["get", &third])["task"]["task"]["progress"], "from inside");

    // Nothing ready: a board error, 125. A command that cannot start: 127, the claim released.
    let o = s.mascc(&["task", "run", "--ready", "dev", "--json", "--", "true"]);
    assert_eq!(o.code, 125, "{}{}", o.stdout, o.stderr);
    assert_eq!(o.json()["error"]["code"], "not-claimable");
    let fourth = s.create("cannot start", &[]);
    let o = s.mascc(&["task", "run", &fourth, "--", "/nonexistent/command"]);
    assert_eq!(o.code, 127, "{}{}", o.stdout, o.stderr);
    assert_eq!(s.state(&fourth), ("open".into(), true));
    // Usage: no command.
    assert_eq!(s.mascc(&["task", "run", &fourth]).code, 2);
}

#[test]
fn run_stops_the_command_when_the_claim_is_lost() {
    let s = Served::start();
    let t = s.create("long", &[]);
    let started = Instant::now();
    let mut run = s.command(&["task", "run", &t, "--renew-ms", "200", "--", "sh", "-c", "echo started; sleep 60; echo never"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    // The first renewal declares the work active.
    let until = Instant::now() + Duration::from_secs(20);
    while s.state(&t).0 != "active" {
        assert!(Instant::now() < until, "the task never became active");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The owner cancels it: the next renewal fails with claim-lost, and run stops the command.
    s.task(&["cancel", &t, "--reason", "changed my mind"]);
    let until = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(st) = run.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < until, "run did not stop");
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut out = String::new();
    let mut err = String::new();
    std::io::Read::read_to_string(run.stdout.as_mut().unwrap(), &mut out).unwrap();
    std::io::Read::read_to_string(run.stderr.as_mut().unwrap(), &mut err).unwrap();
    assert_eq!(status.code(), Some(124), "{out}{err}");
    assert!(err.contains("claim-lost (canceled)"), "{err}");
    assert!(out.contains("started") && !out.contains("never"), "{out}");
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(s.state(&t).0, "canceled");
}

/// A proxy in front of a served board's socket whose answers can be held back: the server keeps getting the
/// requests (and so renews), but the client hears nothing while `stalled` is set.
struct Stall {
    stalled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Stall {
    fn put_in_front(s: &Served) -> Stall {
        use std::io::{Read, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::atomic::Ordering;
        let sock = s.path().join("h").join("boards").join(PROJECT).join("board.sock");
        let real = sock.with_file_name("board.real.sock");
        std::fs::rename(&sock, &real).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        let stalled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let st = stalled.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { return };
                let Ok(server) = UnixStream::connect(&real) else { return };
                let (mut c_in, mut s_out) = (client.try_clone().unwrap(), server.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut c_in, &mut s_out);
                    let _ = s_out.shutdown(std::net::Shutdown::Write);
                });
                let (mut s_in, mut c_out, st) = (server, client, st.clone());
                std::thread::spawn(move || {
                    let mut buf = [0u8; 16384];
                    loop {
                        let n = match s_in.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        while st.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        if c_out.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = c_out.shutdown(std::net::Shutdown::Write);
                });
            }
        });
        Stall { stalled }
    }

    fn set(&self, on: bool) {
        self.stalled.store(on, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn run_survives_a_renewal_stuck_past_its_deadline() {
    let s = Served::start();
    let t = s.create("slow server", &[]);
    let stall = Stall::put_in_front(&s);
    // Renewals every 500 ms, so each one's deadline is the floor, 3 s; the lease (30 s) outlasts the stall by far.
    let mut run = s.command(&["task", "run", &t, "--renew-ms", "500", "--lease-ms", "30000", "--", "sh", "-c", "echo started; sleep 10; echo finished"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while s.state(&t).0 != "active" {
        assert!(Instant::now() < until, "the task never became active");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The server stops answering for 7 s: two renewals time out, and run goes on.
    stall.set(true);
    std::thread::sleep(Duration::from_secs(7));
    assert!(run.try_wait().unwrap().is_none(), "run stopped while the lease had time");
    stall.set(false);
    let until = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(st) = run.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < until, "run did not finish");
        std::thread::sleep(Duration::from_millis(50));
    };
    let (mut out, mut err) = (String::new(), String::new());
    std::io::Read::read_to_string(run.stdout.as_mut().unwrap(), &mut out).unwrap();
    std::io::Read::read_to_string(run.stderr.as_mut().unwrap(), &mut err).unwrap();
    assert_eq!(status.code(), Some(0), "{out}{err}");
    assert!(err.contains("renewal failed, retrying: unavailable: no answer within 3000 ms"), "{err}");
    assert!(out.contains("finished"), "{out}");
    assert_eq!(s.state(&t).0, "done");
}

#[test]
fn usage_errors() {
    let s = Served::start();
    assert_eq!(s.mascc(&["task"]).code, 2);
    let o = s.mascc(&["task", "--help"]);
    assert!(o.code == 0 && o.stdout.starts_with("usage: mascc task"), "{}", o.stdout);
    let o = s.mascc(&["task", "bogus"]);
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("mascc task: usage") && o.stderr.contains("mascc task --help"), "{}", o.stderr);
    assert_eq!(s.mascc(&["task", "list", "--bogus", "x"]).code, 2);
    assert_eq!(s.mascc(&["task", "list", "--state", "nope"]).code, 2);
    let e = s.task_err(&["get", "nothing"], "not-found");
    assert!(!e["next"].as_str().unwrap_or("").is_empty());
}
