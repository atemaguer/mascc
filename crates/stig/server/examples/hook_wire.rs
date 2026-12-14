//! The hook's event sent to `mascc serve` from a fresh process each time: cold start to answer, median and p95.
//!
//! ```text
//! cargo build --release -j 4 -p mascc-cli
//! cargo build --release -j 4 -p mascc-stig-server --example hook_wire
//! target/release/examples/hook_wire [--n 200] [--bin target/release/mascc] [--before <an older mascc>]
//! ```
//!
//! It makes a throwaway repository under the temp dir (with its own HOME and MASCC_HOME), enables mascc there, starts
//! `mascc serve` in it, and times, each N times, a process started for one PreToolUse event that:
//!
//! - `hook`: sends it as the hook does (mascc-stig-hooks `hook_via_server`: connect, the server's first bytes within
//!   50 ms, then the call `Hook`);
//! - `grpc`: sends it as the call `Hook` alone (connect, HTTP/2 handshake, one unary call): the least a gRPC call costs;
//!
//! both in this program's process, so only what is sent differs. For reference it also times `mascc hook` itself with
//! the server and without one (the store in the hook's process), and with `--before`, an older binary's `mascc hook`
//! without a server (the cold start a change must not make worse).
//!
//! With `--kinds`, it times `mascc hook` (no server) by kind of workspace instead: in a git worktree and in a clone
//! (`mascc workspace new --kind clone`), each with a peer of the same kind that has written a file, `--n` events in
//! turn a PreToolUse of an Edit and, after the file is written, its PostToolUse (the event after which a clone
//! publishes its state). The default publish interval (`workspaces.publish_interval`, 1 s) unless `--interval-ms`.
//! `--gap-ms`: a pause between events (not timed), as an agent's tool calls have; without it the events come back to
//! back and the clone's background process works at the same time as the hooks.
//!
//! The third kind, `remote`, is a clone on a machine without the coordinator: one host plays
//! three machines (separate HOME, state directory and `MASCC_MACHINE`): the coordinator (`mascc serve --listen` on
//! localhost, TLS, tokens) and two machines each with a clone joined to it (`mascc workspace join`). Its hook never
//! reaches the network: it queues the event and answers from the clone's cache, and the clone's forwarding process
//! sends the events in the background.
//!
//! The fourth, `sandbox`, is a sandbox's workspace: the coordinator (TLS, a gateway token),
//! `mascc gateway` for two sandboxes, and in each sandbox (its own HOME and state directory, `git-remote-mascc` on its
//! PATH, no address, token or remote path of the coordinator) a workspace made with `mascc workspace new --kind
//! sandbox --gateway <socket>`. Its hook is a remote clone's: everything goes through the gateway in the background.
//!
//! ```text
//! target/release/examples/hook_wire --kinds [--n 200] [--interval-ms 1000] [--gap-ms 0]
//! ```

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn git(cwd: &Path, a: &[&str]) {
    let ok = Command::new("git").args(a).current_dir(cwd).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
    assert!(ok, "git {a:?}");
}

fn payload(repo: &Path, i: usize) -> String {
    serde_json::json!({
        "session_id": "bench", "hook_event_name": "PreToolUse", "tool_name": "Read", "tool_use_id": format!("tu-{i}"),
        "tool_input": { "file_path": repo.join("src/app.py").to_string_lossy() }, "cwd": repo.to_string_lossy(),
        "transcript_path": repo.join(".t.jsonl").to_string_lossy(),
    })
    .to_string()
}

/// The child: one event over one wire. Prints the hook's exit code.
fn one(mode: &str, data_dir: &Path, repo: &Path, input: &str) -> i32 {
    let args: Vec<String> = vec!["--agent".into(), "claude-code".into()];
    match mode {
        "hook" => match mascc_stig_hooks::serve::hook_via_server(data_dir, &args, input, repo, 0.0, Duration::from_secs(9)) {
            Some(o) => o.code,
            None => 90,
        },
        "grpc" => {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
            let sock = mascc_stig_hooks::serve::socket_path(data_dir);
            rt.block_on(async move {
                let connect = move || mascc_stig_hooks::serve::connect(&sock);
                let Ok(ch) = mascc_proto::connect_unix(mascc_proto::unix_endpoint(), connect).await else { return 91 };
                let mut c = mascc_proto::v1::mascc_client::MasccClient::new(ch);
                let req = mascc_proto::v1::HookRequest { args, input: input.into(), cwd: repo.to_string_lossy().into_owned(), env: mascc_stig_hooks::serve::env_digest(), elapsed: 0.0, ..Default::default() };
                match c.hook(req).await {
                    Ok(r) => r.into_inner().exit,
                    Err(_) => 92,
                }
            })
        }
        _ => 93,
    }
}

struct Stats {
    median: f64,
    p95: f64,
    failed: usize,
}

fn stats(mut ms: Vec<f64>, failed: usize) -> Stats {
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let at = |q: f64| ms[((ms.len() as f64 - 1.0) * q).round() as usize];
    Stats { median: at(0.5), p95: at(0.95), failed }
}

/// Time `n` runs of `cmd` (a fresh process each), the event on stdin.
fn time(n: usize, repo: &Path, mut cmd: impl FnMut() -> Command) -> Stats {
    let mut ms = vec![];
    let mut failed = 0;
    for i in 0..n {
        let mut c = cmd();
        c.current_dir(repo).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        let t = Instant::now();
        let mut child = c.spawn().expect("spawn");
        {
            use std::io::Write;
            let _ = child.stdin.take().unwrap().write_all(payload(repo, i).as_bytes());
        }
        let ok = child.wait().map(|s| s.success()).unwrap_or(false);
        ms.push(t.elapsed().as_secs_f64() * 1000.0);
        if !ok {
            failed += 1;
        }
    }
    stats(ms, failed)
}

/// What a hook of one `--kinds` workspace runs with: its directory, the environment of its machine, and the
/// coordinator's server when it is on another machine (killed when dropped).
struct KindsWs {
    dir: PathBuf,
    env: Vec<(String, String)>,
    server: Option<std::process::Child>,
    /// `sandbox`: the gateway (killed when dropped, before the server).
    gateway: Option<std::process::Child>,
}

impl Drop for KindsWs {
    fn drop(&mut self) {
        for c in [self.gateway.as_mut(), self.server.as_mut()].into_iter().flatten() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// The environment of a simulated machine `name` under `base`.
fn machine_env(base: &Path, name: &str) -> Vec<(String, String)> {
    let home = base.join(name).join("home");
    std::fs::create_dir_all(&home).unwrap();
    vec![
        ("HOME".into(), home.to_string_lossy().into_owned()),
        ("MASCC_HOME".into(), home.join(".mascc").to_string_lossy().into_owned()),
        ("MASCC_MACHINE".into(), name.into()),
    ]
}

/// `--kinds remote`: a coordinator (this process's environment) serving TCP with TLS, and two machines with a clone
/// joined to it; the second one's agent has written a file. Returns the first clone, with its machine's environment.
fn remote_repo(bin: &Path, base: &Path) -> KindsWs {
    let repo = base.join("repo-remote");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("src/app.py"), "def foo(a):\n    return a\n").unwrap();
    std::fs::write(repo.join("src/util.py"), "def bar(b):\n    return b\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    let out = |args: &[&str]| -> String {
        let o = Command::new(bin).args(args).current_dir(&repo).stderr(Stdio::null()).output().unwrap();
        assert!(o.status.success(), "mascc {args:?}");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    out(&["setup", "--no-hooks"]);
    let ca = out(&["serve", "--tls-init"]);
    let token = out(&["serve", "--token-add", "me"]);
    let remote = out(&["workspace", "remote"]);
    let mut server = Command::new(bin).args(["serve", "--listen", "127.0.0.1:0"]).current_dir(&repo).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let mut r = std::io::BufReader::new(server.stderr.take().unwrap());
    let mut line = String::new();
    let at = loop {
        line.clear();
        assert!(std::io::BufRead::read_line(&mut r, &mut line).unwrap() > 0, "mascc serve ended");
        if let Some(i) = line.find("https://127.0.0.1:") {
            break format!("127.0.0.1:{}", line[i + 18..].chars().take_while(char::is_ascii_digit).collect::<String>());
        }
    };
    std::thread::spawn(move || std::io::copy(&mut r, &mut std::io::sink()));
    let mut found = vec![];
    for (machine, name) in [("m1", "one"), ("m2", "two")] {
        let env = machine_env(base, machine);
        let dir = base.join(machine).join(name);
        let ok = Command::new(bin)
            .args(["workspace", "join", &dir.to_string_lossy(), "--server", &at, "--remote", &remote, "--token", &token, "--ca", &ca, "--branch", name, "--agent", "none"])
            .current_dir(base)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "mascc workspace join on {machine}");
        found.push((std::fs::canonicalize(dir).unwrap(), env));
    }
    let (peer, peer_env) = &found[1];
    let file = peer.join("src/util.py");
    for (event, write) in [("PreToolUse", false), ("PostToolUse", true)] {
        if write {
            std::fs::write(&file, "def bar(b, c):\n    return b + c\n").unwrap();
        }
        hook_once_env(bin, peer, &edit_payload(peer, "peer", event, &file, 0), peer_env);
    }
    std::thread::sleep(Duration::from_millis(1500)); // the peer's events are forwarded, its state published
    let (dir, env) = found.swap_remove(0);
    KindsWs { dir, env, server: Some(server), gateway: None }
}

/// Wait for a line of `child`'s stderr containing `marker` (then drain the rest): that line.
fn wait_line(child: &mut std::process::Child, marker: &str) -> String {
    let mut r = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(std::io::BufRead::read_line(&mut r, &mut line).unwrap() > 0, "the process ended before {marker:?}");
        if line.contains(marker) {
            break;
        }
    }
    std::thread::spawn(move || std::io::copy(&mut r, &mut std::io::sink()));
    line
}

/// `--kinds sandbox`: a coordinator (TLS, a gateway token), `mascc gateway` for two sandboxes, and in each sandbox (its
/// own HOME and state directory, `git-remote-mascc` on its PATH, nothing that names the coordinator) a workspace made
/// with `mascc workspace new --kind sandbox`; the second one's agent has written a file. Returns the first.
fn sandbox_repo(bin: &Path, base: &Path) -> KindsWs {
    use std::os::unix::fs::PermissionsExt;
    let repo = base.join("repo-sandbox");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("src/app.py"), "def foo(a):\n    return a\n").unwrap();
    std::fs::write(repo.join("src/util.py"), "def bar(b):\n    return b\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    let out = |args: &[&str]| -> String {
        let o = Command::new(bin).args(args).current_dir(&repo).stderr(Stdio::null()).output().unwrap();
        assert!(o.status.success(), "mascc {args:?}");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    out(&["setup", "--no-hooks"]);
    let ca = out(&["serve", "--tls-init"]);
    let token = out(&["serve", "--token-add", "gw", "--gateway"]);
    let remote = out(&["workspace", "remote"]);
    let mut server = Command::new(bin).args(["serve", "--listen", "127.0.0.1:0"]).current_dir(&repo).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let line = wait_line(&mut server, "https://127.0.0.1:");
    let i = line.find("https://127.0.0.1:").unwrap();
    let at = format!("127.0.0.1:{}", line[i + 18..].chars().take_while(char::is_ascii_digit).collect::<String>());
    let gw = base.join("gw");
    std::fs::create_dir_all(gw.join("bin")).unwrap();
    std::os::unix::fs::symlink(bin, gw.join("bin/git-remote-mascc")).unwrap();
    std::fs::write(gw.join("gw.token"), format!("{token}\n")).unwrap();
    std::fs::set_permissions(gw.join("gw.token"), std::fs::Permissions::from_mode(0o600)).unwrap();
    let boxes: Vec<serde_json::Value> =
        ["sb1", "sb2"].iter().map(|id| serde_json::json!({"id": id, "user": "me", "agent": format!("agent-{id}"), "socket": format!("{id}.sock"), "remote": remote})).collect();
    let cfg = serde_json::json!({"coordinator": at, "ca": ca, "token_file": "gw.token", "log": "gw.log", "sandboxes": boxes});
    std::fs::write(gw.join("gw.json"), cfg.to_string()).unwrap();
    let mut gateway = Command::new(bin).args(["gateway", "--config", "gw.json"]).current_dir(&gw).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    wait_line(&mut gateway, "relaying for");
    let path = format!("{}:{}", gw.join("bin").display(), std::env::var("PATH").unwrap_or_default());
    let mut found = vec![];
    for (id, name) in [("sb1", "one"), ("sb2", "two")] {
        let mut env = machine_env(base, id);
        env.retain(|(k, _)| k != "MASCC_MACHINE");
        env.push(("PATH".into(), path.clone()));
        let dir = base.join(id).join(name);
        let sock = gw.join(format!("{id}.sock"));
        let ok = Command::new(bin)
            .args(["workspace", "new", "--kind", "sandbox", name, "--gateway", &sock.to_string_lossy(), "--dir", &dir.to_string_lossy(), "--agent", "none"])
            .current_dir(base)
            .env_remove("MASCC_SERVER")
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "mascc workspace new --kind sandbox in {id}");
        found.push((std::fs::canonicalize(dir).unwrap(), env));
    }
    let (peer, peer_env) = &found[1];
    let file = peer.join("src/util.py");
    for (event, write) in [("PreToolUse", false), ("PostToolUse", true)] {
        if write {
            std::fs::write(&file, "def bar(b, c):\n    return b + c\n").unwrap();
        }
        hook_once_env(bin, peer, &edit_payload(peer, "peer", event, &file, 0), peer_env);
    }
    std::thread::sleep(Duration::from_millis(1500)); // the peer's events are forwarded, its state published
    let (dir, env) = found.swap_remove(0);
    KindsWs { dir, env, server: Some(server), gateway: Some(gateway) }
}

/// One repository for `--kinds`: two workspaces of `kind` made by mascc, the second one's agent having written a
/// file. Returns the first workspace.
fn kinds_repo(bin: &Path, base: &Path, kind: &str) -> PathBuf {
    let repo = base.join(format!("repo-{kind}"));
    std::fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("src/app.py"), "def foo(a):\n    return a\n").unwrap();
    std::fs::write(repo.join("src/util.py"), "def bar(b):\n    return b\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    let setup = Command::new(bin).args(["setup", "--no-hooks"]).current_dir(&repo).stdout(Stdio::null()).status().unwrap();
    assert!(setup.success(), "mascc setup");
    let mut dirs = vec![];
    for name in ["one", "two"] {
        let dir = base.join(format!("{kind}-{name}"));
        let d = dir.to_string_lossy().into_owned();
        let args: Vec<&str> = if kind == "clone" { vec!["workspace", "new", "--kind", "clone", name, "--dir", &d] } else { vec!["worktree", "new", name, "--dir", &d] };
        let ok = Command::new(bin).args(&args).current_dir(&repo).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success();
        assert!(ok, "mascc {args:?}");
        dirs.push(dir);
    }
    // The peer writes src/util.py through its hooks: an open transaction with an uncommitted write.
    let peer = &dirs[1];
    let file = peer.join("src/util.py");
    for (event, write) in [("PreToolUse", false), ("PostToolUse", true)] {
        if write {
            std::fs::write(&file, "def bar(b, c):\n    return b + c\n").unwrap();
        }
        let p = edit_payload(peer, "peer", event, &file, 0);
        hook_once(bin, peer, &p);
    }
    std::thread::sleep(Duration::from_millis(1500)); // the peer's state is published (the interval's background publish)
    dirs.swap_remove(0)
}

fn edit_payload(cwd: &Path, session: &str, event: &str, file: &Path, i: usize) -> String {
    serde_json::json!({
        "session_id": session, "hook_event_name": event, "tool_name": "Edit", "tool_use_id": format!("tu-{session}-{i}"),
        "tool_input": { "file_path": file.to_string_lossy(), "old_string": "a", "new_string": "a" }, "cwd": cwd.to_string_lossy(),
        "tool_response": { "filePath": file.to_string_lossy() }, "transcript_path": cwd.join(".t.jsonl").to_string_lossy(),
    })
    .to_string()
}

fn hook_once(bin: &Path, cwd: &Path, input: &str) -> bool {
    hook_once_env(bin, cwd, input, &[])
}

fn hook_once_env(bin: &Path, cwd: &Path, input: &str, env: &[(String, String)]) -> bool {
    let mut child = Command::new(bin)
        .args(["hook", "--agent", "claude-code"])
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    {
        use std::io::Write;
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

/// `--kinds`: `n` hook events in a workspace of each kind (see the module's notes).
fn kinds(bin: &Path, base: &Path, n: usize, gap: Duration, load: impl Fn() -> f64) {
    let mut rows: Vec<(String, Stats)> = vec![];
    for kind in ["worktree", "clone", "remote", "sandbox"] {
        let w = match kind {
            "remote" => remote_repo(bin, base),
            "sandbox" => sandbox_repo(bin, base),
            _ => KindsWs { dir: kinds_repo(bin, base, kind), env: vec![], server: None, gateway: None },
        };
        let ws = w.dir.clone();
        let file = ws.join("src/app.py");
        let (mut pre, mut post, mut all) = (vec![], vec![], vec![]);
        let mut failed = 0;
        for i in 0..n + 10 {
            let event = if i % 2 == 0 { "PreToolUse" } else { "PostToolUse" };
            if event == "PostToolUse" {
                std::fs::write(&file, format!("def foo(a):\n    return a + {i}\n")).unwrap();
            }
            let input = edit_payload(&ws, "me", event, &file, i / 2);
            std::thread::sleep(gap);
            let t = Instant::now();
            let ok = hook_once_env(bin, &ws, &input, &w.env);
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            if i < 10 {
                continue; // warm-up
            }
            if !ok {
                failed += 1;
            }
            all.push(ms);
            if event == "PreToolUse" { pre.push(ms) } else { post.push(ms) }
        }
        rows.push((format!("{kind}: every event"), stats(all, failed)));
        rows.push((format!("{kind}: PreToolUse"), stats(pre, 0)));
        rows.push((format!("{kind}: PostToolUse after a write"), stats(post, 0)));
    }
    println!("mascc hook (no server) by kind of workspace, {n} events each, load average {:.1} at the end", load());
    println!("| workspace and event | median ms | p95 ms | failed |");
    println!("|---|---|---|---|");
    for (name, s) in &rows {
        println!("| {name} | {:.2} | {:.2} | {} |", s.median, s.p95, s.failed);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(mode) = arg(&args, "--one") {
        let mut input = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut input).unwrap();
        let data_dir = PathBuf::from(arg(&args, "--data-dir").unwrap());
        let code = one(&mode, &data_dir, &std::env::current_dir().unwrap(), &input);
        std::process::exit(code);
    }
    let n: usize = arg(&args, "--n").map(|v| v.parse().expect("--n")).unwrap_or(200);
    let bin = std::fs::canonicalize(arg(&args, "--bin").unwrap_or_else(|| "target/release/mascc".into())).expect("--bin: the mascc binary");
    let before = arg(&args, "--before").map(|b| std::fs::canonicalize(b).expect("--before"));
    let tmp = tempfile::Builder::new().prefix("mascc-hook-wire-").tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    // Everything below (the server, the hooks, the children) runs with this environment.
    for (k, v) in [("HOME", base.join("home")), ("MASCC_HOME", base.join("home/.mascc"))] {
        std::fs::create_dir_all(&v).unwrap();
        std::env::set_var(k, v);
    }
    for (k, v) in [("GIT_AUTHOR_NAME", "b"), ("GIT_AUTHOR_EMAIL", "b@example.com"), ("GIT_COMMITTER_NAME", "b"), ("GIT_COMMITTER_EMAIL", "b@example.com"), ("MASCC_DAEMON", "off"), ("GIT_CONFIG_NOSYSTEM", "1")] {
        std::env::set_var(k, v);
    }
    std::env::remove_var("MASCC_SERVE");
    std::env::set_var("MASCC_HOOK", "1");
    if args.iter().any(|a| a == "--kinds") {
        if let Some(ms) = arg(&args, "--interval-ms") {
            std::env::set_var("MASCC_TEST_PUBLISH_INTERVAL_MS", ms);
        }
        let load = || {
            let mut l = [0f64; 3];
            // SAFETY: getloadavg writes 3 doubles.
            unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
            l[0]
        };
        let gap = Duration::from_millis(arg(&args, "--gap-ms").map(|v| v.parse().expect("--gap-ms")).unwrap_or(0));
        kinds(&bin, &base, n, gap, load);
        return;
    }
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("src/app.py"), "def foo(a):\n    return a\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    let setup = Command::new(&bin).args(["setup", "--no-hooks"]).current_dir(&repo).stdout(Stdio::null()).status().unwrap();
    assert!(setup.success(), "mascc setup");
    let out = Command::new(&bin).args(["store", "path", "--dir"]).current_dir(&repo).output().unwrap();
    let data_dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let me = std::env::current_exe().unwrap();
    let hook = |b: &Path| {
        let b = b.to_path_buf();
        move || {
            let mut c = Command::new(&b);
            c.args(["hook", "--agent", "claude-code"]);
            c
        }
    };
    let wire = |mode: &'static str| {
        let (me, d) = (me.clone(), data_dir.clone());
        move || {
            let mut c = Command::new(&me);
            c.args(["--one", mode, "--data-dir"]).arg(&d);
            c
        }
    };
    let load = || {
        let mut l = [0f64; 3];
        // SAFETY: getloadavg writes 3 doubles.
        unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
        l[0]
    };
    let mut rows: Vec<(String, Stats)> = vec![];
    let warm = |c: &mut dyn FnMut() -> Command| {
        time(5, &repo, c);
    };
    // Without a server.
    let mut h = hook(&bin);
    warm(&mut h);
    rows.push(("mascc hook, no server".into(), time(n, &repo, &mut h)));
    if let Some(b) = &before {
        let mut h = hook(b);
        warm(&mut h);
        rows.push(("mascc hook (--before), no server".into(), time(n, &repo, &mut h)));
    }
    // With a server.
    let mut server = Command::new(&bin).arg("serve").current_dir(&repo).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while !mascc_stig_hooks::serve::socket_path(&data_dir).exists() {
        assert!(Instant::now() < until, "mascc serve did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    for (name, mode) in [("hook_via_server", "hook"), ("grpc (Hook alone)", "grpc")] {
        let mut w = wire(mode);
        warm(&mut w);
        rows.push((name.into(), time(n, &repo, &mut w)));
    }
    let mut h = hook(&bin);
    rows.push(("mascc hook, with the server".into(), time(n, &repo, &mut h)));
    let _ = server.kill();
    let _ = server.wait();
    println!("hook cold start to answer, {n} runs each, load average {:.1} at the end", load());
    println!("| process | median ms | p95 ms | failed |");
    println!("|---|---|---|---|");
    for (name, s) in &rows {
        println!("| {name} | {:.2} | {:.2} | {} |", s.median, s.p95, s.failed);
    }
}
