//! Traced access (docs/tracing.md): an optional capability of a workspace kind.
//! A kind that has it ([`crate::workspace::WorkspaceKind::traced_access`]) can say which files the processes of one
//! tool call opened, read and wrote, as the operating system saw them: also through an interpreter, a script, a loop
//! or a test run, which the hook cannot follow from the command's text. Capture turns these into reads and writes of
//! workspace files and merges them with what the hook parsed (mascc-stig-lang `extract::traced_accesses`).
//!
//! This module has the contract ([`AccessTrace`], [`TracedCall`], [`TracedAccess`]) and a parser of `strace` output
//! ([`parse_strace`]), with no I/O. Running commands under `strace` and finding a call's trace is mascc-stig-git's
//! `trace` module.

use std::collections::{BTreeMap, HashMap};

/// What a process did to a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TraceOp {
    /// Read bytes of it (or mapped it, or ran it).
    Read,
    /// Wrote, created, truncated it, or renamed something onto it.
    Write,
    /// Removed it, or renamed it away.
    Remove,
}

impl TraceOp {
    pub fn as_str(self) -> &'static str {
        match self {
            TraceOp::Read => "read",
            TraceOp::Write => "write",
            TraceOp::Remove => "remove",
        }
    }
}

/// One file one tool call accessed in one way, all its processes together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TracedAccess {
    /// The absolute path, normalized (no `.` or `..`), as the process reached it.
    pub path: String,
    pub op: TraceOp,
    /// The byte ranges read, half-open `[start, end)`, sorted and merged. Meaningful only when `whole` is false.
    pub bytes: Vec<(u64, u64)>,
    /// The whole file: it was mapped or run, a read's offset was unknown, or (for writes) always.
    pub whole: bool,
    /// The first process that accessed it.
    pub pid: u32,
    /// The program the processes were running (the file name of their last `execve`), if known.
    pub program: Option<String>,
}

/// The tool call a trace is asked for.
#[derive(Debug, Clone, Default)]
pub struct TracedCall {
    /// The harness's id of the call (`tool_use_id`). A tracer that was given it (`MASCC_CALL`) matches on it.
    pub tool_use_id: Option<String>,
    /// The shell command of the call, as the tool input has it.
    pub command: String,
    /// The call's working directory.
    pub cwd: String,
    /// When the call started (wall clock, ms since the epoch), if known.
    pub since_ms: Option<i64>,
}

/// The traced-access capability of a kind: the file accesses of one tool call.
pub trait AccessTrace: Send + Sync {
    /// The accesses made by the processes of `call`, once (a call's trace is consumed). None: no trace of this call
    /// (it did not run under the tracer); Some(empty): it ran and touched no file.
    fn accesses(&self, call: &TracedCall) -> Option<Vec<TracedAccess>>;
}

// ------------------------------------------------------------------------------------------------ strace's output

/// The `-e trace=` set the tracer asks strace for: every syscall that names a file (opens, renames, removals, `execve`),
/// process events (for each process's cwd and program), and the descriptor calls that read, seek or map. Not the write
/// calls: a file opened for writing is a write candidate, recorded when its content changed, so tracing them would add
/// cost (every write to a pipe or a socket stops the process) and nothing else.
pub const STRACE_SYSCALLS: &str = "%file,%process,read,pread64,readv,preadv,preadv2,lseek,mmap,dup,dup2,dup3,close,fchdir";

/// The arguments strace is run with, before `-o <file> -- <command>`: follow children, stop only at the traced
/// syscalls (`--seccomp-bpf`: the others run at full speed), quiet, annotate descriptors with their paths (`-y`), no
/// buffer contents (`-s 0`).
pub fn strace_args() -> Vec<String> {
    ["-f", "--seccomp-bpf", "-qq", "-y", "-s", "0", "-e"].iter().map(|s| s.to_string()).chain([format!("trace={STRACE_SYSCALLS}")]).collect()
}

/// `path` without `.`, `..` and repeated slashes (lexically; absolute paths only).
pub fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

fn join(dir: &str, path: &str) -> String {
    if path.starts_with('/') {
        normalize(path)
    } else {
        normalize(&format!("{dir}/{path}"))
    }
}

/// A C string as strace prints it (`"a\"b\n\303\251"`): its bytes, as text (invalid UTF-8 replaced).
fn unquote(s: &str) -> Option<String> {
    let inner = s.strip_prefix('"')?;
    let mut out: Vec<u8> = Vec::new();
    let b = inner.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => return Some(String::from_utf8_lossy(&out).into_owned()),
            b'\\' if i + 1 < b.len() => {
                i += 1;
                match b[i] {
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    b'v' => out.push(0x0b),
                    b'f' => out.push(0x0c),
                    b'x' => {
                        let hex: String = inner[i + 1..].chars().take(2).take_while(|c| c.is_ascii_hexdigit()).collect();
                        out.push(u8::from_str_radix(&hex, 16).unwrap_or(b'?'));
                        i += hex.len();
                    }
                    b'0'..=b'7' => {
                        let oct: String = inner[i..].chars().take(3).take_while(|c| ('0'..='7').contains(c)).collect();
                        out.push(u8::from_str_radix(&oct, 8).unwrap_or(b'?'));
                        i += oct.len() - 1;
                    }
                    c => out.push(c),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    None // unterminated
}

/// The top-level arguments of a syscall's argument list (commas inside strings, `[…]`, `{…}`, `(…)` and `<…>`
/// descriptor annotations don't split).
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut in_ann = false;
    let mut chars = s.chars().peekable();
    let mut prev = ' ';
    while let Some(c) = chars.next() {
        if in_str {
            cur.push(c);
            if c == '\\' {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            } else if c == '"' {
                in_str = false;
            }
            prev = c;
            continue;
        }
        if in_ann {
            cur.push(c);
            if c == '>' {
                in_ann = false;
            }
            prev = c;
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                cur.push(c);
            }
            '<' if prev.is_ascii_digit() || prev == 'D' => {
                in_ann = true;
                cur.push(c);
            }
            '[' | '{' | '(' => {
                depth += 1;
                cur.push(c);
            }
            ']' | '}' | ')' => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
        prev = c;
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// A descriptor argument or result as `-y` prints it: `3</w/a.py>`, `AT_FDCWD</w>`, `1<pipe:[123]>`, `-1`. The
/// number (AT_FDCWD: -100) and the annotated path, when it is a file path.
fn fd_of(tok: &str) -> (Option<i64>, Option<String>) {
    let (num, ann) = match tok.find('<') {
        Some(i) => (&tok[..i], tok[i + 1..].strip_suffix('>')),
        None => (tok, None),
    };
    let n = if num == "AT_FDCWD" { Some(-100) } else { num.trim().parse::<i64>().ok() };
    let path = ann.filter(|p| p.starts_with('/')).map(|p| p.strip_suffix(" (deleted)").unwrap_or(p).to_string());
    (n, path)
}

/// A syscall's result: the number, and the annotated path of a returned descriptor.
fn result_of(ret: &str) -> (Option<i64>, Option<String>) {
    let tok = ret.split_whitespace().next().unwrap_or("");
    if let Some(hex) = tok.strip_prefix("0x") {
        return (i64::from_str_radix(hex, 16).ok(), None);
    }
    fd_of(tok)
}

/// One finished syscall line: pid, name, arguments, result.
struct Call {
    pid: u32,
    name: String,
    args: Vec<String>,
    ret: String,
}

type Key = (String, TraceOp, Option<String>);

/// The byte ranges read, whether the whole file, the first pid.
type Seen = (Vec<(u64, u64)>, bool, u32);

/// The access table being built, and what is known about each process.
#[derive(Default)]
struct State {
    cwd: HashMap<u32, String>,
    program: HashMap<u32, String>,
    /// The offset of each open descriptor, with the path it was opened as.
    offsets: HashMap<(u32, i64), (String, u64)>,
    /// (path, op, program) → ranges, whole, first pid.
    acc: BTreeMap<Key, Seen>,
    order: Vec<Key>,
}

impl State {
    fn cwd(&self, pid: u32, default: &str) -> String {
        self.cwd.get(&pid).cloned().unwrap_or_else(|| default.to_string())
    }

    fn add(&mut self, pid: u32, path: &str, op: TraceOp, range: Option<(u64, u64)>) {
        let key = (normalize(path), op, self.program.get(&pid).cloned());
        if !self.acc.contains_key(&key) {
            self.order.push(key.clone());
        }
        let e = self.acc.entry(key).or_insert((Vec::new(), false, pid));
        match range {
            Some(r) if op == TraceOp::Read => e.0.push(r), // may be empty: a read at the end, or of an empty file
            _ => e.1 = true,
        }
    }

    /// A path argument of a `*at` call: relative to the directory descriptor (annotated), else to the cwd.
    fn at_path(&self, pid: u32, dirfd: Option<&String>, path: Option<&String>, cwd: &str) -> Option<String> {
        let p = unquote(path?)?;
        if p.is_empty() {
            return dirfd.and_then(|d| fd_of(d).1); // AT_EMPTY_PATH: the descriptor itself
        }
        let dir = dirfd.and_then(|d| fd_of(d).1).unwrap_or_else(|| self.cwd(pid, cwd));
        Some(join(&dir, &p))
    }
}

fn has_flag(flags: &str, f: &str) -> bool {
    flags.split(['|', ' ', '{', '}', ',', '=']).any(|x| x == f)
}

/// Parse a trace written by `strace` with [`strace_args`] (pid-prefixed lines, descriptors annotated with paths)
/// into the files the traced processes accessed, one entry per file, way and program, in the order first seen. `cwd`: the directory the traced command
/// started in. Lines strace split (`<unfinished ...>` / `<... resumed>`) are joined; lines it couldn't decode are
/// skipped. A read whose offset isn't known (a descriptor inherited from a parent, shared by a thread) counts as a
/// read of the whole file: when unsure, more is read, never less.
pub fn parse_strace(text: &str, cwd: &str) -> Vec<TracedAccess> {
    let mut st = State::default();
    let mut pending: HashMap<u32, String> = HashMap::new();
    for raw in text.lines() {
        let line = raw.trim_end();
        let (pid, rest) = match line.split_once(char::is_whitespace) {
            Some((p, r)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => (p.parse::<u32>().unwrap_or(0), r.trim_start()),
            _ => (0, line),
        };
        if rest.starts_with("---") || rest.starts_with("+++") {
            continue;
        }
        let full = if let Some(head) = rest.strip_suffix("<unfinished ...>") {
            pending.insert(pid, head.trim_end().to_string());
            continue;
        } else if let Some(after) = rest.strip_prefix("<... ") {
            let Some(i) = after.find(" resumed>") else { continue };
            let Some(head) = pending.remove(&pid) else { continue };
            let tail = &after[i + " resumed>".len()..];
            let sep = if head.ends_with('(') || tail.starts_with(')') || tail.starts_with(',') { "" } else { ", " };
            format!("{head}{sep}{tail}")
        } else {
            rest.to_string()
        };
        let Some(call) = split_call(pid, &full) else { continue };
        apply(&mut st, &call, cwd);
    }
    st.order
        .iter()
        .map(|key| {
            let (mut ranges, whole, pid) = st.acc[key].clone();
            ranges.sort();
            let mut merged: Vec<(u64, u64)> = Vec::new();
            for r in ranges {
                match merged.last_mut() {
                    Some(last) if r.0 <= last.1 => last.1 = last.1.max(r.1),
                    _ => merged.push(r),
                }
            }
            let whole = whole || key.1 != TraceOp::Read;
            TracedAccess {
                path: key.0.clone(),
                op: key.1,
                bytes: if whole { Vec::new() } else { merged },
                whole,
                pid,
                program: key.2.clone(),
            }
        })
        .collect()
}

fn split_call(pid: u32, s: &str) -> Option<Call> {
    let open = s.find('(')?;
    let name = s[..open].trim();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    // `name(args) = ret`, strace pads the result to a column: `close(3)          = 0`.
    let eq = s.rfind(" = ")?;
    let head = s[..eq].trim_end();
    let close = head.strip_suffix(')').map(str::len)?;
    let args = split_args(&s[open + 1..close]);
    Some(Call { pid, name: name.to_string(), args, ret: s[eq + 3..].trim().to_string() })
}

fn apply(st: &mut State, c: &Call, cwd0: &str) {
    let pid = c.pid;
    // Any `AT_FDCWD</dir>` names the process's cwd.
    for a in &c.args {
        if let Some(rest) = a.strip_prefix("AT_FDCWD<") {
            if let Some(d) = rest.strip_suffix('>') {
                st.cwd.insert(pid, d.to_string());
            }
        }
    }
    let (ret, ret_path) = result_of(&c.ret);
    let ok = ret.is_some_and(|r| r >= 0);
    let cwd = st.cwd(pid, cwd0);
    let arg = |i: usize| c.args.get(i);
    let fd_path = |i: usize| arg(i).and_then(|a| fd_of(a).1);
    let fd_num = |i: usize| arg(i).and_then(|a| fd_of(a).0);
    match c.name.as_str() {
        "clone" | "clone3" | "fork" | "vfork" => {
            if let Some(child) = ret.filter(|r| *r > 0) {
                let child = child as u32;
                st.cwd.entry(child).or_insert(cwd.clone());
                if let Some(p) = st.program.get(&pid).cloned() {
                    st.program.entry(child).or_insert(p);
                }
            }
        }
        "execve" | "execveat" if ok => {
            let path = if c.name == "execve" { st.at_path(pid, None, arg(0), cwd0) } else { st.at_path(pid, arg(0), arg(1), cwd0) };
            if let Some(p) = path {
                let base = p.rsplit('/').next().unwrap_or(&p).to_string();
                st.program.insert(pid, base);
                st.add(pid, &p, TraceOp::Read, None);
            }
        }
        "chdir" if ok => {
            if let Some(p) = arg(0).and_then(|a| unquote(a)) {
                st.cwd.insert(pid, join(&cwd, &p));
            }
        }
        "fchdir" if ok => {
            if let Some(p) = fd_path(0) {
                st.cwd.insert(pid, p);
            }
        }
        "open" | "openat" | "openat2" | "creat" if ok => {
            let (path_i, flags_i) = match c.name.as_str() {
                "open" => (0, Some(1)),
                "creat" => (0, None),
                _ => (1, Some(2)),
            };
            let dirfd = if c.name.starts_with("openat") { arg(0) } else { None };
            let path = ret_path.clone().or_else(|| st.at_path(pid, dirfd, arg(path_i), cwd0));
            let Some(path) = path else { return };
            let flags = flags_i.and_then(arg).map(String::as_str).unwrap_or("O_WRONLY|O_CREAT|O_TRUNC");
            if has_flag(flags, "O_DIRECTORY") {
                return;
            }
            if let Some(fd) = ret {
                st.offsets.insert((pid, fd), (normalize(&path), 0));
            }
            // Opened for writing: a write, if its content changed (capture compares the versions before and after).
            // So the write calls themselves need not be traced.
            if has_flag(flags, "O_WRONLY") || has_flag(flags, "O_RDWR") {
                st.add(pid, &path, TraceOp::Write, None);
            }
        }
        "read" | "readv" | "pread64" | "preadv" | "preadv2" if ok => {
            let Some(path) = fd_path(0) else { return };
            let n = ret.unwrap_or(0) as u64;
            let fd = fd_num(0).unwrap_or(-1);
            let start = match c.name.as_str() {
                "pread64" => arg(3).and_then(|a| a.parse::<u64>().ok()),
                "preadv" | "preadv2" => arg(3).and_then(|a| a.parse::<u64>().ok()),
                _ => match st.offsets.get_mut(&(pid, fd)) {
                    Some((p, off)) if *p == normalize(&path) => {
                        let s = *off;
                        *off += n;
                        Some(s)
                    }
                    _ => None,
                },
            };
            st.add(pid, &path, TraceOp::Read, start.map(|s| (s, s + n)));
        }
        "lseek" if ok => {
            if let (Some(path), Some(fd), Some(r)) = (fd_path(0), fd_num(0), ret) {
                st.offsets.insert((pid, fd), (normalize(&path), r as u64));
            }
        }
        "write" | "writev" | "pwrite64" | "pwritev" | "pwritev2" | "ftruncate" if ok => {
            if let Some(path) = fd_path(0) {
                st.add(pid, &path, TraceOp::Write, None);
            }
        }
        "mmap" if ok => {
            if let Some(path) = fd_path(4) {
                let prot = arg(2).map(String::as_str).unwrap_or("");
                let flags = arg(3).map(String::as_str).unwrap_or("");
                let op = if has_flag(prot, "PROT_WRITE") && has_flag(flags, "MAP_SHARED") { TraceOp::Write } else { TraceOp::Read };
                st.add(pid, &path, op, None);
            }
        }
        "dup" | "dup2" | "dup3" if ok => {
            if let (Some(old), Some(new)) = (fd_num(0), ret) {
                if let Some(v) = st.offsets.get(&(pid, old)).cloned() {
                    st.offsets.insert((pid, new), v);
                }
            }
        }
        "close" => {
            if let Some(fd) = fd_num(0) {
                st.offsets.remove(&(pid, fd));
            }
        }
        "truncate" if ok => {
            if let Some(p) = st.at_path(pid, None, arg(0), cwd0) {
                st.add(pid, &p, TraceOp::Write, None);
            }
        }
        "unlink" if ok => {
            if let Some(p) = st.at_path(pid, None, arg(0), cwd0) {
                st.add(pid, &p, TraceOp::Remove, None);
            }
        }
        "unlinkat" if ok => {
            if arg(2).is_some_and(|f| has_flag(f, "AT_REMOVEDIR")) {
                return;
            }
            if let Some(p) = st.at_path(pid, arg(0), arg(1), cwd0) {
                st.add(pid, &p, TraceOp::Remove, None);
            }
        }
        "rename" if ok => {
            let (from, to) = (st.at_path(pid, None, arg(0), cwd0), st.at_path(pid, None, arg(1), cwd0));
            rename(st, pid, from, to);
        }
        "renameat" | "renameat2" if ok => {
            let (from, to) = (st.at_path(pid, arg(0), arg(1), cwd0), st.at_path(pid, arg(2), arg(3), cwd0));
            rename(st, pid, from, to);
        }
        "link" | "symlink" if ok => {
            if let Some(p) = st.at_path(pid, None, arg(1), cwd0) {
                st.add(pid, &p, TraceOp::Write, None);
            }
        }
        "linkat" if ok => {
            if let Some(p) = st.at_path(pid, arg(2), arg(3), cwd0) {
                st.add(pid, &p, TraceOp::Write, None);
            }
        }
        "symlinkat" if ok => {
            if let Some(p) = st.at_path(pid, arg(1), arg(2), cwd0) {
                st.add(pid, &p, TraceOp::Write, None);
            }
        }
        _ => {}
    }
}

fn rename(st: &mut State, pid: u32, from: Option<String>, to: Option<String>) {
    if let Some(f) = from {
        st.add(pid, &f, TraceOp::Remove, None);
    }
    if let Some(t) = to {
        st.add(pid, &t, TraceOp::Write, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(v: &'a [TracedAccess], path: &str, op: TraceOp) -> Option<&'a TracedAccess> {
        v.iter().find(|a| a.path == path && a.op == op)
    }

    /// Recorded with strace 6.1 on Linux (aarch64): `bash -c "python3 - <<EOF … EOF; cat data.txt"` in /w.
    const PY: &str = r#"12    execve("/usr/bin/bash", ["bash", "-c", ""...], 0xffffd1c0 /* 9 vars */) = 0
12    newfstatat(AT_FDCWD</w>, ".", {st_mode=S_IFDIR|0755, st_size=22, ...}, 0) = 0
12    clone(child_stack=NULL, flags=CLONE_CHILD_CLEARTID|CLONE_CHILD_SETTID|SIGCHLD, child_tidptr=0xffffaf36d0f0) = 13
12    wait4(-1,  <unfinished ...>
13    execve("/usr/bin/python3", ["python3", "-"], 0xaaaae /* 9 vars */) = 0
13    openat(AT_FDCWD</w>, "/usr/lib/python3.11/os.py", O_RDONLY|O_CLOEXEC) = 3</usr/lib/python3.11/os.py>
13    read(3</usr/lib/python3.11/os.py>, ""..., 8192) = 8192
13    close(3</usr/lib/python3.11/os.py>) = 0
13    read(0<pipe:[9174892]>, ""..., 4096) = 166
13    openat(AT_FDCWD</w>, "data.txt", O_RDONLY|O_CLOEXEC) = 3</w/data.txt>
13    newfstatat(3</w/data.txt>, "", {st_mode=S_IFREG|0644, st_size=6, ...}, AT_EMPTY_PATH) = 0
13    lseek(3</w/data.txt>, 0, SEEK_CUR) = 0
13    lseek(3</w/data.txt>, 2, SEEK_SET) = 2
13    read(3</w/data.txt>, ""..., 8192) = 4
13    openat(AT_FDCWD</w>, "out.txt", O_WRONLY|O_CREAT|O_TRUNC|O_CLOEXEC, 0666) = 4</w/out.txt>
13    write(4</w/out.txt>, ""..., 2)    = 2
13    close(4</w/out.txt>)              = 0
13    chdir("sub")                      = 0
13    openat(AT_FDCWD</w/sub>, "s.py", O_RDONLY|O_CLOEXEC) = 4</w/sub/s.py>
13    read(4</w/sub/s.py>, ""..., 3)    = 2
13    read(4</w/sub/s.py>, "", 1)       = 0
13    close(4</w/sub/s.py>)             = 0
13    renameat(AT_FDCWD</w/sub>, "/w/out.txt", AT_FDCWD</w/sub>, "/w/o2.txt") = 0
13    openat(AT_FDCWD</w/sub>, "missing.py", O_RDONLY|O_CLOEXEC) = -1 ENOENT (No such file or directory)
13    write(1<pipe:[9179658]>, ""..., 3) = 3
13    exit_group(0)                     = ?
12    <... wait4 resumed>[{WIFEXITED(s) && WEXITSTATUS(s) == 0}], 0, NULL) = 13
12    --- SIGCHLD {si_signo=SIGCHLD, si_code=CLD_EXITED, si_pid=13, si_uid=0, si_status=0} ---
12    clone(child_stack=NULL, flags=CLONE_CHILD_CLEARTID|CLONE_CHILD_SETTID|SIGCHLD, child_tidptr=0xffffaf36d0f0) = 14
14    execve("/usr/bin/cat", ["cat", "data.txt"], 0xaaaaf /* 9 vars */) = 0
14    openat(AT_FDCWD</w>, "data.txt", O_RDONLY) = 3</w/data.txt>
14    mmap(NULL, 139264, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0) = 0xffffa883e000
14    read(3</w/data.txt>, ""..., 131072) = 6
14    read(3</w/data.txt>, "", 131072)  = 0
14    close(3</w/data.txt>)             = 0
14    +++ exited with 0 +++
"#;

    #[test]
    fn a_python_heredoc_and_a_cat_read_write_and_rename_files() {
        let v = parse_strace(PY, "/w");
        // python read bytes 2..6; cat read all 6 bytes later: one entry per program.
        let d: Vec<_> = v.iter().filter(|a| a.path == "/w/data.txt").map(|a| (a.op, a.whole, a.bytes.clone(), a.pid, a.program.clone().unwrap())).collect();
        assert_eq!(d, vec![(TraceOp::Read, false, vec![(2, 6)], 13, "python3".to_string()), (TraceOp::Read, false, vec![(0, 6)], 14, "cat".into())]);
        let s = find(&v, "/w/sub/s.py", TraceOp::Read).unwrap_or_else(|| panic!("a relative path after chdir: {v:#?}"));
        assert_eq!(s.bytes, vec![(0, 2)]);
        assert!(find(&v, "/w/out.txt", TraceOp::Write).is_some_and(|a| a.whole));
        assert!(find(&v, "/w/out.txt", TraceOp::Remove).is_some(), "renamed away");
        assert!(find(&v, "/w/o2.txt", TraceOp::Write).is_some(), "renamed onto");
        assert!(find(&v, "/usr/lib/python3.11/os.py", TraceOp::Read).is_some(), "the toolchain is reported; capture filters it");
        assert!(find(&v, "/usr/bin/python3", TraceOp::Read).is_some_and(|a| a.whole), "a program run is read whole");
        assert!(v.iter().all(|a| !a.path.contains("missing") && !a.path.contains("pipe")), "{v:?}");
    }

    #[test]
    fn resumed_lines_pread_unknown_offsets_and_x86_syscalls() {
        let t = r#"20 read(5</r/a.txt>,  <unfinished ...>
21 openat(AT_FDCWD</r>, "b.txt", O_RDONLY) = 4</r/b.txt>
20 <... read resumed>""..., 100) = 100
21 pread64(4</r/b.txt>, ""..., 10, 50) = 10
21 unlink("gone.txt") = 0
21 open("c.txt", O_RDWR|O_CREAT, 0644) = 6</r/c.txt>
21 rename("x y.txt", "dir/z.txt") = 0
21 unlinkat(AT_FDCWD</r>, "d", AT_REMOVEDIR) = 0
21 mmap(NULL, 4096, PROT_READ|PROT_WRITE, MAP_SHARED, 6</r/c.txt>, 0) = 0xffff0000
21 openat(AT_FDCWD</r>, "q\"uote\303\251.txt", O_RDONLY) = 7</r/q"uoteé.txt>
21 read(7</r/q"uoteé.txt>, ""..., 64) = 64
"#;
        let v = parse_strace(t, "/r");
        assert!(find(&v, "/r/a.txt", TraceOp::Read).is_some_and(|a| a.whole), "inherited descriptor: offset unknown");
        assert_eq!(find(&v, "/r/b.txt", TraceOp::Read).unwrap().bytes, vec![(50, 60)]);
        assert!(find(&v, "/r/gone.txt", TraceOp::Remove).is_some());
        assert!(find(&v, "/r/c.txt", TraceOp::Write).is_some());
        assert!(find(&v, "/r/x y.txt", TraceOp::Remove).is_some() && find(&v, "/r/dir/z.txt", TraceOp::Write).is_some());
        assert!(!v.iter().any(|a| a.path == "/r/d"), "a directory removed is not a file");
        assert_eq!(find(&v, "/r/q\"uoteé.txt", TraceOp::Read).unwrap().bytes, vec![(0, 64)]);
    }

    #[test]
    fn helpers() {
        assert_eq!(normalize("/a/./b/../c//d/"), "/a/c/d");
        assert_eq!(unquote(r#""a\"b\n\101\x42""#).as_deref(), Some("a\"b\nAB"));
        assert_eq!(split_args(r#"3</a, b>, "x, y", [{iov_base=""..., iov_len=1}], 2"#), vec!["3</a, b>", "\"x, y\"", "[{iov_base=\"\"..., iov_len=1}]", "2"]);
        assert_eq!(fd_of("AT_FDCWD</w>"), (Some(-100), Some("/w".into())));
        assert_eq!(fd_of("1<pipe:[9]>"), (Some(1), None));
        assert!(strace_args().iter().any(|a| a.starts_with("trace=%file")));
    }
}
