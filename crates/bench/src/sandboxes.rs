//! `--workspaces sandbox` (sim and live): every agent works in a simulated sandbox behind one gateway
//! (docs/sandboxes.md). The run's coordinator is `mascc serve --listen 127.0.0.1:<port>` (TLS, a gateway
//! token) in the main checkout; `mascc gateway` relays for a pool of sandboxes, one socket each; an agent's workspace
//! is made with `mascc workspace new --kind sandbox --gateway <socket>`, with the sandbox's own HOME and state
//! directory and `git-remote-mascc` on its PATH. The coordinator's address, its token and the shared remote's path are
//! never given to a sandbox: its git and its mascc calls go through its socket.
//!
//! The pool grows as agents are made: when it is used up, the gateway is restarted with twice as many sandboxes (the
//! sandboxes' forwarding processes reconnect by themselves).

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

/// The user every sandbox works as (the gateway names it).
pub const USER: &str = "bench";

/// The PATH of git commands in the current run: `git-remote-mascc` first, so that git reaches a sandbox's `mascc::`
/// remote (runs follow each other in one process: the last run with sandboxes sets it).
static HELPER_PATH: Mutex<Option<String>> = Mutex::new(None);

/// The environment git commands of the run add (PATH with the remote helper), once a run has sandboxes.
pub fn git_path() -> Option<(&'static str, String)> {
    helper_path().map(|p| ("PATH", p))
}

fn helper_path() -> Option<String> {
    HELPER_PATH.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// A child process killed when dropped.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = Command::new("kill").args(["-TERM", &self.0.id().to_string()]).status();
        for _ in 0..200 {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start `cmd` and wait (30 s at most) for a line of its stderr containing `marker`: that line.
fn start(mut cmd: Command, marker: &'static str) -> Result<(Proc, String), String> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|e| format!("start {cmd:?}: {e}"))?;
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
        Ok(Ok(line)) => Ok((Proc(child), line)),
        other => Err(format!("{cmd:?} did not start: {other:?}")),
    }
}

/// The run's command line: mascc's args and directory → (exit code, stdout, stderr).
pub type Cli<'a> = dyn Fn(&[&str], &Path) -> (i32, String, String) + 'a;

/// The environment of one process: (name, value) pairs.
pub type Env = Vec<(String, String)>;

/// The run's coordinator and gateway, and its sandboxes.
pub struct Gateways {
    /// The gateway's directory (its configuration, token, log and sockets) and the sandboxes' homes.
    pub dir: PathBuf,
    pub port: u16,
    remote: String,
    ca: String,
    slots: usize,
    bin: PathBuf,
    mascc_home: PathBuf,
    // Dropped in this order: the gateway first.
    gateway: Option<Proc>,
    _coordinator: Proc,
}

impl Drop for Gateways {
    /// The run is over: its git commands no longer need the helper.
    fn drop(&mut self) {
        *HELPER_PATH.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Gateways {
    /// The coordinator for the run whose main checkout is `main` (mascc set up, its state in `mascc_home`) and a
    /// gateway for `slots` sandboxes. `cli` runs mascc in a directory (the run's own command line).
    pub fn start(bin: &Path, main: &Path, mascc_home: &Path, root: &Path, slots: usize, cli: &Cli) -> Result<Gateways, String> {
        let ok = |args: &[&str]| -> Result<String, String> {
            let (code, out, err) = cli(args, main);
            if code != 0 {
                return Err(format!("mascc {}: {err}", args.join(" ")));
            }
            Ok(out.trim().to_string())
        };
        let ca = ok(&["serve", "--tls-init"])?;
        let token = ok(&["serve", "--token-add", "gateway", "--gateway"])?;
        let remote = ok(&["workspace", "remote"])?;
        let dir = root.join("gateway");
        fs::create_dir_all(dir.join("bin")).map_err(|e| e.to_string())?;
        // The remote helper: the mascc binary under git's name.
        let helper = dir.join("bin/git-remote-mascc");
        let _ = fs::remove_file(&helper);
        std::os::unix::fs::symlink(bin, &helper).map_err(|e| format!("{}: {e}", helper.display()))?;
        let path = format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap_or_default());
        *HELPER_PATH.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
        let token_file = dir.join("gateway.token");
        fs::write(&token_file, format!("{token}\n")).map_err(|e| e.to_string())?;
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
        let mut c = Command::new(bin);
        c.args(["serve", "--tick", "20", "--listen", "127.0.0.1:0"]).current_dir(main).env("MASCC_HOME", mascc_home).env("MASCC_DAEMON", "off").env("MASCC_TEST_TIERS", crate::tiers_env()).env("MASCC_MACHINE", "coordinator");
        let (coordinator, line) = start(c, "https://127.0.0.1:")?;
        let at = line.find("https://127.0.0.1:").expect("the address");
        let port: u16 = line[at + 18..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().map_err(|e| format!("the port: {e}"))?;
        let mut g = Gateways { dir, port, remote, ca, slots: 0, bin: bin.to_path_buf(), mascc_home: mascc_home.to_path_buf(), gateway: None, _coordinator: coordinator };
        g.grow(slots.max(1))?;
        Ok(g)
    }

    /// The id of the `n`-th sandbox (from 0).
    pub fn id(n: usize) -> String {
        format!("sb-{n}")
    }

    /// The socket of sandbox `n`, the pool grown to have it.
    pub fn socket(&mut self, n: usize) -> Result<PathBuf, String> {
        if n >= self.slots {
            self.grow((self.slots * 2).max(n + 1))?;
        }
        Ok(self.dir.join(format!("{}.sock", Self::id(n))))
    }

    /// The environment of the processes in sandbox `n`: its own HOME and state directory, the remote helper on its
    /// PATH, and nothing that names the coordinator.
    pub fn env(&self, n: usize) -> Vec<(String, String)> {
        let home = self.dir.join(Self::id(n));
        let _ = fs::create_dir_all(home.join(".mascc"));
        vec![
            ("HOME".into(), home.to_string_lossy().into_owned()),
            ("MASCC_HOME".into(), home.join(".mascc").to_string_lossy().into_owned()),
            ("PATH".into(), helper_path().unwrap_or_default()),
            ("MASCC_FORWARD_LINGER_MS".into(), "2000".into()),
            ("MASCC_TEST_TIERS".into(), crate::tiers_env().into()),
        ]
    }

    /// The shared remote, as the coordinator's machine has it (never given to a sandbox).
    pub fn remote(&self) -> &str {
        &self.remote
    }

    /// The gateway's log.
    pub fn log(&self) -> PathBuf {
        self.dir.join("gateway.log")
    }

    /// The records of the gateway's log.
    pub fn records(&self) -> Vec<Value> {
        fs::read_to_string(self.log()).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    /// (Re)start the gateway for `slots` sandboxes.
    fn grow(&mut self, slots: usize) -> Result<(), String> {
        self.gateway = None;
        let list: Vec<Value> = (0..slots).map(|n| json!({ "id": Self::id(n), "user": USER, "agent": format!("agent-{n}"), "socket": format!("{}.sock", Self::id(n)), "remote": self.remote })).collect();
        let cfg = json!({ "coordinator": format!("127.0.0.1:{}", self.port), "ca": self.ca, "token_file": "gateway.token", "log": "gateway.log", "sandboxes": list });
        let file = self.dir.join("gateway.json");
        fs::write(&file, serde_json::to_string_pretty(&cfg).expect("JSON")).map_err(|e| e.to_string())?;
        let mut c = Command::new(&self.bin);
        c.args(["gateway", "--config"]).arg(&file).current_dir(&self.dir).env("MASCC_HOME", &self.mascc_home).env("MASCC_TEST_TIERS", crate::tiers_env());
        let (p, _) = start(c, "relaying for")?;
        self.gateway = Some(p);
        self.slots = slots;
        Ok(())
    }
}
