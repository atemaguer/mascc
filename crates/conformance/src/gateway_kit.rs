//! A simulated sandbox on one host (spec/grpc.md "Gateways"): the coordinator (the sandbox's
//! main checkout, its store and `mascc serve --listen` on localhost with TLS and tokens), `mascc gateway` outside the
//! sandboxes, and sandboxes: each its own HOME, no `MASCC_SERVER`, no token, no CA and no path to the shared remote;
//! only the gateway's socket, and `git-remote-mascc` on its PATH. Used by tests/gateway.rs and tests/sandboxes.rs.

use crate::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A child process stopped when dropped.
pub struct Proc {
    pub child: Child,
}

impl Drop for Proc {
    /// SIGTERM (the gateway removes its sockets then), and SIGKILL if it is still there after 10 s.
    fn drop(&mut self) {
        let _ = Command::new("kill").args(["-TERM", &self.child.id().to_string()]).status();
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start `args` (mascc's) in `cwd` and wait for a line of its stderr containing `marker`: the process and that line.
pub fn start(sb: &Sandbox, args: &[&str], cwd: &Path, env: &BTreeMap<String, String>, marker: &'static str) -> (Proc, String) {
    let (cmd, pre) = sb.bin.split_first().expect("a mascc command line");
    let mut child = Command::new(cmd)
        .args(pre)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start mascc");
    let err = child.stderr.take().expect("stderr");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut r = BufReader::new(err);
        let mut line = String::new();
        let mut all = String::new();
        while r.read_line(&mut line).unwrap_or(0) > 0 {
            all.push_str(&line);
            if line.contains(marker) {
                let _ = tx.send(Ok(line.clone()));
            }
            line.clear();
        }
        let _ = tx.send(Err(all));
    });
    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(line)) => (Proc { child }, line),
        other => panic!("mascc {} did not start: {other:?}", args.join(" ")),
    }
}

/// The identity of the sandbox the tests run, as the gateway's configuration names it.
pub const USER: &str = "carol";
pub const AGENT: &str = "agent-1";
pub const SANDBOX: &str = "sb-1";

/// The coordinator, the gateway's configuration and the sandbox's environment.
pub struct World {
    pub sb: Sandbox,
    /// The shared remote (a path on the coordinator's machine).
    pub remote: String,
    pub ca: String,
    /// The gateway's token (`role: gateway`) and a user's token (alice).
    pub gateway_token: String,
    pub user_token: String,
    pub port: u16,
    pub coordinator: Option<Proc>,
    /// The gateway's directory: its configuration, token file and log.
    pub gw: PathBuf,
}

impl Default for World {
    fn default() -> World {
        World::new()
    }
}

impl World {
    pub fn new() -> World {
        World::with(&[], |sb| sb)
    }

    /// A world whose coordinator has `coordinator_env` too, made from the sandbox `setup` gives (its options and its
    /// environment, before the coordinator starts).
    pub fn with(coordinator_env: &[(&str, &str)], setup: impl FnOnce(Sandbox) -> Sandbox) -> World {
        let sb = setup(Sandbox::with(RepoOptions::new().files(crate::scenario::FILES).workspaces(&[])));
        sb.set_env(env::MACHINE, "coord");
        let r = sb.mascc(&["serve", "--tls-init"], &sb.main);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let ca = r.stdout.trim().to_string();
        let t = sb.mascc(&["serve", "--token-add", "gw", "--gateway"], &sb.main);
        assert_eq!(t.code, 0, "{}", t.stderr);
        let gateway_token = t.stdout.trim().to_string();
        let t = sb.mascc(&["serve", "--token-add", "alice"], &sb.main);
        assert_eq!(t.code, 0, "{}", t.stderr);
        let user_token = t.stdout.trim().to_string();
        let remote = sb.mascc(&["workspace", "remote"], &sb.main);
        assert_eq!(remote.code, 0, "{}", remote.stderr);
        let gw = sb.base.join("gw");
        std::fs::create_dir_all(&gw).unwrap();
        let mut w = World { remote: remote.stdout.trim().to_string(), ca, gateway_token, user_token, port: 0, coordinator: None, gw, sb };
        w.serve(0, coordinator_env);
        w
    }

    /// Start the coordinator (`mascc serve --listen 127.0.0.1:<port>`, 0: any) with `extra` environment; its port is
    /// `self.port` from then on.
    pub fn serve(&mut self, port: u16, extra: &[(&str, &str)]) {
        let mut pairs = vec![(env::MACHINE, "coord")];
        pairs.extend_from_slice(extra);
        let env = self.sb.process_env(&pairs);
        let (coordinator, line) = start(&self.sb, &["serve", "--tick", "20", "--listen", &format!("127.0.0.1:{port}")], &self.sb.main.clone(), &env, "https://127.0.0.1:");
        let at = line.find("https://127.0.0.1:").unwrap();
        self.port = line[at + 18..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap();
        self.coordinator = Some(coordinator);
    }

    /// Stop the coordinator (SIGKILL: as a machine that goes away).
    pub fn stop_coordinator(&mut self) {
        if let Some(mut c) = self.coordinator.take() {
            let _ = c.child.kill();
            let _ = c.child.wait();
        }
    }

    /// The gRPC calls the coordinator served (`Status.grpc_calls`, asked on its own Unix socket: this call is one).
    pub fn grpc_calls(&self) -> i64 {
        let conn = GrpcConn::open(&grpc_socket(&self.sb));
        conn.ok("Status", |mut c| async move { c.status(pb::StatusRequest::default()).await }).grpc_calls
    }

    pub fn socket(&self, id: &str) -> PathBuf {
        self.gw.join(format!("{id}.sock"))
    }

    pub fn log_path(&self) -> PathBuf {
        self.gw.join("gateway.log")
    }

    /// Write the gateway's configuration (`sandboxes`: id, user, agent, whether it has git) with `token` in its token
    /// file, and start it.
    pub fn gateway(&self, token: &str, sandboxes: &[(&str, &str, &str, bool)]) -> Proc {
        use std::os::unix::fs::PermissionsExt;
        let token_file = self.gw.join("gateway.token");
        std::fs::write(&token_file, format!("{token}\n")).unwrap();
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let list: Vec<Value> = sandboxes
            .iter()
            .map(|(id, user, agent, git)| {
                let mut v = json!({ "id": id, "user": user, "agent": agent, "socket": format!("{id}.sock") });
                if *git {
                    v["remote"] = json!(self.remote);
                }
                v
            })
            .collect();
        let cfg = json!({
            "coordinator": format!("127.0.0.1:{}", self.port),
            "ca": self.ca,
            "token_file": "gateway.token",
            "log": "gateway.log",
            "sandboxes": list,
        });
        std::fs::write(self.gw.join("gateway.json"), serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        self.start_gateway()
    }

    /// Start the gateway with the configuration written last.
    pub fn start_gateway(&self) -> Proc {
        let cfg = self.gw.join("gateway.json");
        start(&self.sb, &["gateway", "--config", cfg.s()], &self.gw, &self.sb.process_env(&[]), "relaying for").0
    }

    /// The gateway's log: one record per line.
    pub fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.log_path()).unwrap_or_default().lines().map(|l| serde_json::from_str(l).expect("a JSON line")).collect()
    }

    /// The log's records that match `f`, once at least `n` do (or after 10 s): a record is written when its answer
    /// ends, which may come just after the client has it.
    pub fn logged(&self, n: usize, f: impl Fn(&Value) -> bool) -> Vec<Value> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let got: Vec<Value> = self.log().into_iter().filter(|r| f(r)).collect();
            if got.len() >= n || Instant::now() > until {
                return got;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A sandbox named `name`: its HOME, and a directory on its PATH with `git-remote-mascc`.
    pub fn sandbox(&self, name: &str) -> Inside {
        use std::os::unix::fs::PermissionsExt;
        let root = self.sb.base.join(name);
        let home = root.join("home");
        let bin = root.join("bin");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        // The helper: the mascc binary under git's name (a script, so that any MASCC_BIN command line works).
        let quoted: Vec<String> = self.sb.bin.iter().map(|a| format!("'{}'", a.replace('\'', "'\\''"))).collect();
        let helper = bin.join("git-remote-mascc");
        std::fs::write(&helper, format!("#!/bin/sh\nexec {} remote-helper \"$@\"\n", quoted.join(" "))).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        Inside { root, home, path: format!("{}:{}", bin.s(), safe_path()) }
    }

    /// The environment of a process in sandbox `s`: its HOME, a machine name it claims (which the gateway's tag
    /// overrides), its PATH, and nothing that names the coordinator, a token, a CA or the shared remote.
    pub fn env_in(&self, s: &Inside) -> BTreeMap<String, String> {
        let mut e = self.sb.process_env(&[]);
        for k in ["MASCC_SERVER", "MASCC_TOKEN", "MASCC_CA"] {
            e.remove(k);
        }
        e.insert("HOME".into(), s.home.s().into());
        e.insert(env::HOME.into(), s.home.join(".mascc").s().into());
        e.insert(env::MACHINE.into(), "claimed-machine".into());
        e.insert("PATH".into(), s.path.clone());
        e.insert("MASCC_FORWARD_LINGER_MS".into(), "5000".into());
        e
    }

    pub fn mascc_in(&self, s: &Inside, args: &[&str], cwd: &Path) -> Run {
        let argv: Vec<String> = self.sb.bin.iter().cloned().chain(args.iter().map(|a| a.to_string())).collect();
        process::spawn(&argv, cwd, None, Some(&self.env_in(s)))
    }

    pub fn git_in(&self, s: &Inside, args: &[&str], cwd: &Path) -> Run {
        let argv: Vec<String> = std::iter::once("git".to_string()).chain(args.iter().map(|a| a.to_string())).collect();
        process::spawn(&argv, cwd, None, Some(&self.env_in(s)))
    }

    /// `git fetch <args>` inside the sandbox, again while git refuses it for a ref lock: the sandbox's forwarding
    /// process fetches the target after each landing too, and two fetches may meet on a remote-tracking ref's lock.
    pub fn fetch_in(&self, s: &Inside, args: &[&str], cwd: &Path) -> Run {
        let argv: Vec<&str> = std::iter::once("fetch").chain(args.iter().copied()).collect();
        let mut r = self.git_in(s, &argv, cwd);
        for _ in 0..20 {
            if r.code == 0 || !r.stderr.contains("cannot lock ref") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
            r = self.git_in(s, &argv, cwd);
        }
        r
    }

    /// Make the sandbox's workspace with `mascc workspace new --kind sandbox <name> --gateway <socket>` in sandbox
    /// `s` (its directory `<s>/<name>`, branch `<name>`): its `--json`.
    pub fn new_sandbox(&self, s: &Inside, sock: &Path, name: &str) -> (PathBuf, Value) {
        let dir = s.root.join(name);
        let r = self.mascc_in(s, &["workspace", "new", "--kind", "sandbox", name, "--gateway", sock.s(), "--dir", dir.s(), "--json"], &s.root);
        assert_eq!(r.code, 0, "workspace new --kind sandbox: {}{}", r.stdout, r.stderr);
        let v: Value = serde_json::from_str(&r.stdout).expect("workspace new --json");
        assert_eq!(v["kind"], json!("sandbox"), "{v}");
        (std::fs::canonicalize(dir).unwrap(), v)
    }

    /// The sandbox's clone publishes and sends what its hooks queued, and takes the news (what its forwarding process
    /// does in the background, now).
    pub fn settle(&self, s: &Inside, clone: &Path) {
        let r = self.mascc_in(s, &["workspace", "publish"], clone);
        assert_eq!(r.code, 0, "publish: {}{}", r.stdout, r.stderr);
    }

    /// Join a clone in sandbox `s` through the gateway's socket: the remote is `mascc::<socket>`, the coordinator
    /// `unix:<socket>`.
    pub fn join(&self, s: &Inside, sock: &Path, name: &str) -> (PathBuf, Value) {
        let dir = s.root.join(name);
        let url = format!("mascc::{}", sock.s());
        let server = format!("unix:{}", sock.s());
        let r = self.mascc_in(s, &["workspace", "join", dir.s(), "--server", &server, "--remote", &url, "--branch", name, "--json"], &s.root);
        assert_eq!(r.code, 0, "join: {}{}", r.stdout, r.stderr);
        let v: Value = serde_json::from_str(&r.stdout).expect("join --json");
        (std::fs::canonicalize(dir).unwrap(), v)
    }

    /// An agent in sandbox `s`, in `clone`; it claims to be `claimed-agent` (MASCC_AGENT).
    pub fn agent<'a>(&'a self, s: &Inside, session: &str, clone: &Path) -> ClaudeAgent<'a> {
        let mut a = ClaudeAgent::new(&self.sb, session, clone);
        for (k, v) in self.env_in(s) {
            a = a.env(&k, &v);
        }
        a.env(env::AGENT, "claimed-agent")
    }
}

/// One sandbox's directories.
pub struct Inside {
    pub root: PathBuf,
    pub home: PathBuf,
    pub path: String,
}

