//! File-access tracing with `strace` (Linux), for a kind that has traced access (mascc-stig-core `trace`).
//!
//! Two halves meet in one directory, the **trace directory** (one per workspace):
//! - [`exec`] (`mascc trace exec -- <command>`, what the harness runs each shell command through, e.g. as Claude
//!   Code's `CLAUDE_CODE_SHELL_PREFIX`) runs the command under `strace -f --seccomp-bpf`, so every process it starts is traced, and
//!   writes `<id>.json` (the command, its cwd, its start, `MASCC_CALL` when the harness sets it), `<id>.strace` (the
//!   trace) and, when the command ends, `<id>.done`.
//! - [`StraceDir`] (the [`AccessTrace`] a kind returns) finds the trace of one tool call at its PostToolUse, claims it
//!   (a rename: two hooks never take the same trace), parses it and removes it.
//!
//! **Attribution.** The trace of a call is (1) the one whose `MASCC_CALL` is the call's `tool_use_id`; else (2) the
//! oldest unclaimed one whose command contains the call's command (whitespace-insensitive), started at or after the
//! call's PreToolUse (2 s of slack); else (3) when exactly one unclaimed trace started since the call's PreToolUse (no
//! slack), that one. Else
//! none: nothing is guessed. All the processes of one trace are the call's: `strace -f` follows exactly the
//! command's process tree.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use mascc_stig_core::trace::{parse_strace, strace_args, AccessTrace, TracedAccess, TracedCall};
use serde_json::{json, Value};

/// Traces older than this, never claimed, are removed by the next look (a command whose PostToolUse never came).
const STALE_MS: i64 = 24 * 3600 * 1000;

/// A trace whose command matches may have started this much before the call's PreToolUse was recorded.
const CLOCK_SLACK_MS: i64 = 2000;

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// The strace program: `MASCC_STRACE`, else `strace` on the PATH.
fn strace_program() -> String {
    std::env::var("MASCC_STRACE").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "strace".into())
}

/// Can strace trace a child here? Asked once per trace directory (`.probe` keeps the answer): `Ok` or why not
/// (strace missing; ptrace refused by the container's seccomp profile or by a Yama policy).
fn probe(dir: &Path, strace: &str) -> Result<(), String> {
    let file = dir.join(".probe");
    if let Ok(t) = fs::read_to_string(&file) {
        return if t.trim() == "ok" { Ok(()) } else { Err(t.trim().to_string()) };
    }
    let out = Command::new(strace).args(strace_args()).args(["-o", "/dev/null", "--", "true"]).output();
    let res = match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(format!("strace cannot trace here: {}", String::from_utf8_lossy(&o.stderr).trim())),
        Err(e) => Err(format!("strace cannot be run: {e}")),
    };
    let _ = fs::write(&file, match &res {
        Ok(()) => "ok".to_string(),
        Err(e) => e.clone(),
    });
    res
}

/// The argv a command line is run as: one argument is a shell command line (`bash -c`, else `sh -c`), several are a
/// program and its arguments.
fn argv_of(args: &[String]) -> Vec<String> {
    if args.len() == 1 {
        let sh = if Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" };
        return vec![sh.into(), "-c".into(), args[0].clone()];
    }
    args.to_vec()
}

/// A new trace id: start time, process id, a counter.
fn new_id() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!("{}-{}-{}", now_ms(), std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

/// Run `args` (see [`argv_of`]) under strace, its trace in `dir`, and return its exit code (128 + the signal when a
/// signal ended it). When strace can't trace here, the command runs untraced, and its `<id>.json` says why: the
/// command always runs, tracing never fails it.
pub fn exec(dir: &Path, args: &[String]) -> io::Result<i32> {
    exec_with(dir, args, &strace_program())
}

/// [`exec`] with this strace program.
fn exec_with(dir: &Path, args: &[String], strace: &str) -> io::Result<i32> {
    fs::create_dir_all(dir)?;
    let argv = argv_of(args);
    if argv.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no command"));
    }
    let id = new_id();
    let cwd = std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let call = std::env::var("MASCC_CALL").ok().filter(|s| !s.is_empty());
    let traced = probe(dir, strace);
    let header = json!({
        "v": 1, "id": id, "argv": argv, "command": args.join(" "), "cwd": cwd, "call": call, "started_ms": now_ms(),
        "untraced": traced.as_ref().err(),
    });
    let tmp = dir.join(format!("{id}.json.tmp"));
    fs::write(&tmp, serde_json::to_vec(&header).unwrap_or_default())?;
    fs::rename(&tmp, dir.join(format!("{id}.json")))?;
    let status = match traced {
        Ok(()) => {
            let out = dir.join(format!("{id}.strace"));
            Command::new(strace).args(strace_args()).arg("-o").arg(&out).arg("--").args(&argv).status()?
        }
        Err(_) => Command::new(&argv[0]).args(&argv[1..]).status()?,
    };
    let code = status.code().unwrap_or_else(|| {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            128 + status.signal().unwrap_or(0)
        }
        #[cfg(not(unix))]
        {
            1
        }
    });
    let _ = fs::write(dir.join(format!("{id}.done")), json!({"code": code, "ended_ms": now_ms()}).to_string());
    Ok(code)
}

/// One trace's header.
#[derive(Debug, Clone)]
struct Header {
    id: String,
    command: String,
    call: Option<String>,
    cwd: String,
    started_ms: i64,
}

fn read_header(path: &Path) -> Option<Header> {
    let v: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    Some(Header {
        id: v.get("id")?.as_str()?.to_string(),
        command: v.get("command").and_then(Value::as_str).unwrap_or("").to_string(),
        call: v.get("call").and_then(Value::as_str).map(str::to_string),
        cwd: v.get("cwd").and_then(Value::as_str).unwrap_or("/").to_string(),
        started_ms: v.get("started_ms").and_then(Value::as_i64).unwrap_or(0),
    })
}

/// Text without its whitespace, for comparing a command as the tool input has it with the command line the tracer
/// was given (a harness may re-indent or wrap it).
fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The trace of `call` among `headers` (see the module's attribution rule).
fn choose<'a>(headers: &'a [Header], call: &TracedCall) -> Option<&'a Header> {
    if let Some(id) = call.tool_use_id.as_deref().filter(|s| !s.is_empty()) {
        if let Some(h) = headers.iter().find(|h| h.call.as_deref() == Some(id)) {
            return Some(h);
        }
    }
    let since = call.since_ms.map(|s| s - CLOCK_SLACK_MS).unwrap_or(i64::MIN);
    let mut fresh: Vec<&Header> = headers.iter().filter(|h| h.started_ms >= since && h.call.is_none()).collect();
    fresh.sort_by_key(|h| (h.started_ms, h.id.clone()));
    let want = squash(&call.command);
    if !want.is_empty() {
        if let Some(h) = fresh.iter().find(|h| squash(&h.command).contains(&want)) {
            return Some(h);
        }
    }
    // One trace only, by time: started after the call's PreToolUse with no slack (the hook and the tracer read the
    // same machine's clock), so that a trace an earlier call left (its PostToolUse never came) is not taken.
    let since = call.since_ms?;
    let after: Vec<&Header> = fresh.into_iter().filter(|h| h.started_ms >= since).collect();
    (after.len() == 1).then(|| after[0])
}

/// The traced access of one workspace: its trace directory.
#[derive(Debug, Clone)]
pub struct StraceDir {
    pub dir: PathBuf,
}

impl StraceDir {
    pub fn new(dir: impl Into<PathBuf>) -> StraceDir {
        StraceDir { dir: dir.into() }
    }

    fn headers(&self) -> Vec<Header> {
        let Ok(rd) = fs::read_dir(&self.dir) else { return Vec::new() };
        let now = now_ms();
        let mut out = Vec::new();
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("json") {
                continue;
            }
            match read_header(&p) {
                Some(h) if now - h.started_ms > STALE_MS => self.remove(&h.id),
                Some(h) => out.push(h),
                None => {}
            }
        }
        out
    }

    fn remove(&self, id: &str) {
        for ext in ["json", "claimed", "strace", "done"] {
            let _ = fs::remove_file(self.dir.join(format!("{id}.{ext}")));
        }
    }
}

impl AccessTrace for StraceDir {
    fn accesses(&self, call: &TracedCall) -> Option<Vec<TracedAccess>> {
        let mut headers = self.headers();
        loop {
            let h = choose(&headers, call)?.clone();
            // Claim it: of two hooks that chose the same trace, one rename wins.
            if fs::rename(self.dir.join(format!("{}.json", h.id)), self.dir.join(format!("{}.claimed", h.id))).is_err() {
                headers.retain(|x| x.id != h.id);
                continue;
            }
            let text = fs::read(self.dir.join(format!("{}.strace", h.id))).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
            self.remove(&h.id);
            return Some(parse_strace(&text, &h.cwd));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(dir: &Path, id: &str, command: &str, call: Option<&str>, started: i64, trace: &str) {
        fs::write(dir.join(format!("{id}.json")), json!({"v": 1, "id": id, "command": command, "cwd": "/w", "call": call, "started_ms": started}).to_string()).unwrap();
        fs::write(dir.join(format!("{id}.strace")), trace).unwrap();
    }

    const READ_A: &str = "5 openat(AT_FDCWD</w>, \"a.py\", O_RDONLY) = 3</w/a.py>\n5 read(3</w/a.py>, \"\"..., 10) = 10\n";
    const READ_B: &str = "6 openat(AT_FDCWD</w>, \"b.py\", O_RDONLY) = 3</w/b.py>\n6 read(3</w/b.py>, \"\"..., 10) = 10\n";

    fn paths(v: Option<Vec<TracedAccess>>) -> Vec<String> {
        v.unwrap_or_default().into_iter().map(|a| a.path).collect()
    }

    #[test]
    fn a_call_gets_its_own_trace_once() {
        let d = tempfile::tempdir().unwrap();
        let t = now_ms();
        header(d.path(), "1", "/bin/bash -c python3 - <<EOF\nopen('a.py')\nEOF", None, t, READ_A);
        header(d.path(), "2", "/bin/bash -c cat   b.py", None, t + 1, READ_B);
        let s = StraceDir::new(d.path());
        let call = |cmd: &str| TracedCall { command: cmd.into(), since_ms: Some(t), ..Default::default() };
        // By command (whitespace-insensitive), not by order.
        assert_eq!(paths(s.accesses(&call("cat b.py"))), vec!["/w/b.py"]);
        assert_eq!(paths(s.accesses(&call("python3 - <<EOF\n  open('a.py')\nEOF"))), vec!["/w/a.py"]);
        assert!(s.accesses(&call("cat b.py")).is_none(), "consumed");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0, "removed");
    }

    #[test]
    fn the_call_id_wins_and_nothing_is_guessed_between_two() {
        let d = tempfile::tempdir().unwrap();
        let t = now_ms();
        header(d.path(), "1", "x", Some("toolu_1"), t, READ_A);
        header(d.path(), "2", "y", None, t, READ_B);
        header(d.path(), "3", "z", None, t, READ_B);
        let s = StraceDir::new(d.path());
        let by_id = TracedCall { tool_use_id: Some("toolu_1".into()), command: "y".into(), since_ms: Some(t), ..Default::default() };
        assert_eq!(paths(s.accesses(&by_id)), vec!["/w/a.py"]);
        let other = TracedCall { command: "unrelated".into(), since_ms: Some(t), ..Default::default() };
        assert!(s.accesses(&other).is_none(), "two candidates: no guess");
        assert_eq!(paths(s.accesses(&TracedCall { command: "z".into(), since_ms: Some(t), ..Default::default() })), vec!["/w/b.py"]);
        assert_eq!(paths(s.accesses(&other)), vec!["/w/b.py"], "one candidate since the call began: it");
        // A trace that started before the call (by more than the slack) is not this call's.
        header(d.path(), "4", "y", None, t - 60_000, READ_A);
        assert!(s.accesses(&TracedCall { command: "y".into(), since_ms: Some(t), ..Default::default() }).is_none());
    }

    #[test]
    fn stale_traces_are_removed() {
        let d = tempfile::tempdir().unwrap();
        header(d.path(), "old", "x", None, now_ms() - STALE_MS - 1, READ_A);
        assert!(StraceDir::new(d.path()).accesses(&TracedCall { command: "x".into(), ..Default::default() }).is_none());
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
    }

    #[test]
    fn one_argument_is_a_shell_command_line() {
        assert_eq!(argv_of(&["echo a | cat".into()])[1..], ["-c".to_string(), "echo a | cat".into()]);
        assert_eq!(argv_of(&["ls".into(), "-l".into()]), vec!["ls".to_string(), "-l".into()]);
    }

    /// strace for real (Linux; scripts/trace/container-test.sh): a pipeline's processes, their reads and writes, the
    /// exit code; then the hook's side finds the trace by its command.
    #[test]
    #[ignore = "Linux with strace: scripts/trace/container-test.sh"]
    fn exec_traces_every_process_of_a_command() {
        let d = tempfile::tempdir().unwrap();
        let w = tempfile::tempdir().unwrap();
        let w = fs::canonicalize(w.path()).unwrap();
        fs::write(w.join("in.txt"), "a\nb\nc\n").unwrap();
        let command = format!("cd {} && cat in.txt | sed -n 2p > out.txt; exit 7", w.display());
        let t = now_ms();
        assert_eq!(exec(d.path(), std::slice::from_ref(&command)).unwrap(), 7);
        let got = StraceDir::new(d.path()).accesses(&TracedCall { command, since_ms: Some(t), ..Default::default() }).expect("its trace");
        let find = |p: &str, op: mascc_stig_core::trace::TraceOp| got.iter().find(|a| a.path == w.join(p).to_string_lossy() && a.op == op).cloned();
        let read = find("in.txt", mascc_stig_core::trace::TraceOp::Read).expect("cat read in.txt");
        assert_eq!((read.bytes, read.program.as_deref()), (vec![(0, 6)], Some("cat")));
        assert!(find("out.txt", mascc_stig_core::trace::TraceOp::Write).is_some(), "the shell's redirection: {got:?}");
    }

    /// Without a working strace (here: a program that fails), the command still runs, untraced, with its exit code.
    #[cfg(unix)]
    #[test]
    fn without_strace_the_command_runs_untraced() {
        let d = tempfile::tempdir().unwrap();
        let code = exec_with(d.path(), &["exit 3".into()], "/nonexistent/strace").unwrap();
        assert_eq!(code, 3);
        let h = fs::read_dir(d.path()).unwrap().flatten().find(|e| e.path().extension().is_some_and(|x| x == "json")).unwrap();
        let v: Value = serde_json::from_slice(&fs::read(h.path()).unwrap()).unwrap();
        assert!(v["untraced"].as_str().unwrap().contains("strace cannot be run"), "{v}");
    }
}
