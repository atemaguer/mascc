//! Running a process with a given environment, cwd and stdin, collecting its output.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// What a process did: its exit code (-1 when it couldn't start or was killed by a signal), stdout and stderr.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Run `argv` in `cwd`. `env`: the whole environment (`None`: this process's). `input`: stdin (`None`: empty).
pub fn spawn(argv: &[String], cwd: &Path, input: Option<&str>, env: Option<&BTreeMap<String, String>>) -> Run {
    let (cmd, args) = argv.split_first().expect("a command line");
    let mut c = Command::new(cmd);
    c.args(args).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(env) = env {
        c.env_clear().envs(env);
    }
    let mut child = match c.spawn() {
        Ok(child) => child,
        Err(e) => return Run { code: -1, stdout: String::new(), stderr: format!("cannot run {cmd} (in {}): {e}", cwd.display()) },
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    let data = input.unwrap_or("").as_bytes().to_vec();
    // A writer thread: a process that writes a lot before reading its stdin must not deadlock with us.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let out = child.wait_with_output();
    let _ = writer.join();
    match out {
        Ok(o) => Run {
            code: o.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        },
        Err(e) => Run { code: -1, stdout: String::new(), stderr: e.to_string() },
    }
}

/// This process's environment as a map (variables that aren't valid UTF-8 are left out).
pub fn current_env() -> BTreeMap<String, String> {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
}

/// Stop the detached mascc processes a test started under `base` (a sandbox's directory): the clones' background
/// publishers and forwarders, automation runners, the outer level's fetch. Each registers itself in a `procs`
/// directory of its state (`procs/<pid>.json`, mascc-stig-hooks `detached`): those found under `base` whose process still
/// runs, in a directory under `base`, are sent SIGTERM, then SIGKILL if they are still there after 2 s. Returns the
/// pids it stopped (and the groups they lead). A test that ends (or fails) leaves none behind; before, publishers outlived their sandboxes by days.
pub fn stop_detached(base: &Path) -> Vec<i64> {
    let Ok(base) = base.canonicalize() else { return vec![] };
    let mut pids: Vec<i64> = vec![];
    let mut dirs = vec![base.clone()];
    while let Some(d) = dirs.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            // No symbolic links followed: only what is under base.
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let p = e.path();
            if e.file_name() == "procs" {
                pids.extend(registered(&p, &base));
            } else {
                dirs.push(p);
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    if pids.is_empty() {
        return pids;
    }
    signal(&pids, "-TERM");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while pids.iter().any(|&p| alive(p)) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let left: Vec<i64> = pids.iter().copied().filter(|&p| alive(p)).collect();
    if !left.is_empty() {
        signal(&left, "-KILL");
    }
    pids
}

/// The pids registered in a `procs` directory that run, in a directory under `base`, a mascc program.
fn registered(procs: &Path, base: &Path) -> Vec<i64> {
    let Ok(rd) = std::fs::read_dir(procs) else { return vec![] };
    rd.flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
        .filter_map(|e| serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(e.path()).ok()?).ok())
        .filter_map(|v| {
            let pid = v["pid"].as_i64().filter(|&p| p > 1)?;
            let cwd = Path::new(v["cwd"].as_str()?);
            let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
            (cwd.starts_with(base) && alive(pid) && command_of(pid).contains("mascc")).then_some(pid)
        })
        .collect()
}

fn alive(pid: i64) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn command_of(pid: i64) -> String {
    Command::new("ps").args(["-o", "command=", "-p", &pid.to_string()]).stderr(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// Signal each process, and the process group it leads (the git it waits for) if it leads one.
fn signal(pids: &[i64], sig: &str) {
    let targets = pids.iter().flat_map(|&p| {
        let pgid = Command::new("ps").args(["-o", "pgid=", "-p", &p.to_string()]).stderr(Stdio::null()).output().ok().and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<i64>().ok());
        let group = (pgid == Some(p)).then(|| format!("-{p}"));
        std::iter::once(p.to_string()).chain(group)
    });
    let _ = Command::new("kill").arg(sig).arg("--").args(targets.collect::<Vec<_>>()).stderr(Stdio::null()).status();
}
