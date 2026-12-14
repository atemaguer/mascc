//! Shell-command analysis: what a Bash tool call reads, searches and writes. Codex reads and
//! searches through Bash (`sed -n '1,220p' f`, `rg -n pat .`), so this is its read set. Never fails: anything not
//! understood sets `opaque` rather than guessing. `lex` is also what the green-test judgement (`test-status`) uses.

use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize, Serializer};

use crate::js::{is_space, posix};

/// A number as the TypeScript build has it (JavaScript `Number`): integral values print as integers, NaN as null.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
pub struct JsNum(pub f64);

impl Serialize for JsNum {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let f = self.0;
        if !f.is_finite() {
            s.serialize_none()
        } else if f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
            s.serialize_i64(f as i64)
        } else {
            s.serialize_f64(f)
        }
    }
}

/// Which lines a read covers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReadRange {
    Whole,
    Lines([f64; 2]),
    Head(f64),
    Tail(f64),
}

impl Serialize for ReadRange {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            ReadRange::Whole => s.serialize_str("whole"),
            ReadRange::Lines([a, b]) => {
                let mut m = s.serialize_map(Some(1))?;
                m.serialize_entry("lines", &[JsNum(*a), JsNum(*b)])?;
                m.end()
            }
            ReadRange::Head(n) => {
                let mut m = s.serialize_map(Some(1))?;
                m.serialize_entry("head", &JsNum(*n))?;
                m.end()
            }
            ReadRange::Tail(n) => {
                let mut m = s.serialize_map(Some(1))?;
                m.serialize_entry("tail", &JsNum(*n))?;
                m.end()
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ShellRead {
    pub path: String,
    pub range: ReadRange,
    pub via: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShellSearch {
    /// `Grep` or `Glob`.
    pub tool: &'static str,
    pub pattern: String,
    pub paths: Vec<String>,
    pub glob: Option<String>,
    #[serde(rename = "type")]
    pub r#type: Option<String>,
    pub i: bool,
    pub fixed: bool,
    /// `content`, `files_with_matches` or `count`.
    pub output_mode: &'static str,
    pub via: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WriteKind {
    Modify,
    Create,
    Delete,
    Append,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShellWrite {
    pub path: String,
    pub kind: WriteKind,
    pub via: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ShellAnalysis {
    pub reads: Vec<ShellRead>,
    pub searches: Vec<ShellSearch>,
    pub writes: Vec<ShellWrite>,
    pub opaque: bool,
    pub commands: Vec<String>,
}

// ---------------------------------------------------------------- lexer

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Tok {
    /// A word, quotes removed, `$(…)` and backticks replaced by `$(…)`.
    Word { v: String, dynamic: bool },
    Op { v: String },
    Redir { op: String, target: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Lexed {
    pub toks: Vec<Tok>,
    /// Something not understood (a substitution, an unterminated quote).
    pub opaque: bool,
    /// The line doesn't parse (an unterminated quote, substitution or heredoc, a redirection without a target).
    pub malformed: bool,
}

const OPS: &[&str] = &["&&", "||", "|&", ";;", "|", ";", "&", "(", ")", "\n"];
const REDIRS: &[&str] = &["&>>", "&>", "<<<", "<<-", "<<", ">>", ">|", ">&", "<&", "<>", ">", "<"];

fn starts_with_at(src: &[char], i: usize, s: &str) -> bool {
    let mut k = i;
    for c in s.chars() {
        if src.get(k) != Some(&c) {
            return false;
        }
        k += 1;
    }
    true
}

fn index_of(src: &[char], c: char, from: usize) -> Option<usize> {
    src.get(from..)?.iter().position(|&x| x == c).map(|p| p + from)
}

fn collect(src: &[char], a: usize, b: usize) -> String {
    src[a.min(src.len())..b.min(src.len())].iter().collect()
}

/// Words, operators and redirections; heredoc bodies and comments are skipped.
pub fn lex(line: &str) -> Lexed {
    let src: Vec<char> = line.chars().collect();
    let n = src.len();
    let mut toks: Vec<Tok> = Vec::new();
    let mut opaque = false;
    let mut malformed = false;
    let mut cur = String::new();
    let mut in_word = false;
    let mut dynamic = false;
    let mut pending_heredocs: std::collections::VecDeque<(String, bool)> = Default::default();
    let mut pending_redir: Option<String> = None;

    macro_rules! flush {
        () => {
            if in_word {
                if let Some(op) = pending_redir.take() {
                    toks.push(Tok::Redir { op, target: Some(std::mem::take(&mut cur)) });
                } else {
                    toks.push(Tok::Word { v: std::mem::take(&mut cur), dynamic });
                }
                cur.clear();
                in_word = false;
                dynamic = false;
            }
        };
    }
    let skip_balanced = |i: usize, open: char, close: char, malformed: &mut bool| -> usize {
        let mut depth = 1;
        let mut j = i;
        while j < n && depth > 0 {
            let ch = src[j];
            if ch == '\\' {
                j += 1;
            } else if ch == '\'' {
                j = index_of(&src, '\'', j + 1).unwrap_or(n);
            } else if ch == open {
                depth += 1;
            } else if ch == close {
                depth -= 1;
            }
            j += 1;
        }
        if depth > 0 {
            *malformed = true;
        }
        j
    };
    let mut i = 0;
    while i < n {
        let c = src[i];
        if c == ' ' || c == '\t' || c == '\r' {
            flush!();
            i += 1;
            continue;
        }
        if c == '\n' {
            flush!();
            toks.push(Tok::Op { v: "\n".into() });
            i += 1;
            // Heredoc bodies start on the next line; skip them.
            while let Some((delim, strip)) = pending_heredocs.pop_front() {
                loop {
                    if i >= n {
                        malformed = true;
                        break;
                    }
                    let nl = index_of(&src, '\n', i);
                    let line_end = nl.unwrap_or(n);
                    let l = collect(&src, i, line_end);
                    i = nl.map_or(n, |x| x + 1);
                    let l = if strip { l.trim_start_matches('\t').to_string() } else { l };
                    if l == delim {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '#' && !in_word {
            i = index_of(&src, '\n', i).unwrap_or(n);
            continue;
        }
        if c == '\'' {
            match index_of(&src, '\'', i + 1) {
                None => {
                    opaque = true;
                    malformed = true;
                    cur.push_str(&collect(&src, i + 1, n));
                    in_word = true;
                    i = n;
                }
                Some(k) => {
                    cur.push_str(&collect(&src, i + 1, k));
                    in_word = true;
                    i = k + 1;
                }
            }
            continue;
        }
        if c == '"' {
            let mut j = i + 1;
            in_word = true;
            while j < n && src[j] != '"' {
                let ch = src[j];
                if ch == '\\' && j + 1 < n && "\"\\$`\n".contains(src[j + 1]) {
                    if src[j + 1] != '\n' {
                        cur.push(src[j + 1]);
                    }
                    j += 2;
                    continue;
                }
                if ch == '`' || (ch == '$' && src.get(j + 1) == Some(&'(')) {
                    opaque = true;
                    dynamic = true;
                    let end: Option<usize> = if ch == '`' {
                        index_of(&src, '`', j + 1)
                    } else {
                        Some(skip_balanced(j + 2, '(', ')', &mut malformed) - 1)
                    };
                    if end.is_none() {
                        malformed = true;
                    }
                    cur.push_str("$(…)");
                    j = end.unwrap_or(n) + 1;
                    continue;
                }
                if ch == '$' {
                    dynamic = true;
                }
                cur.push(ch);
                j += 1;
            }
            if j >= n {
                opaque = true;
                malformed = true;
            }
            i = j + 1;
            continue;
        }
        if c == '\\' {
            if src.get(i + 1) == Some(&'\n') {
                i += 2;
                continue;
            }
            if let Some(&x) = src.get(i + 1) {
                cur.push(x);
            }
            in_word = true;
            i += 2;
            continue;
        }
        if c == '`' || (c == '$' && src.get(i + 1) == Some(&'(')) {
            opaque = true;
            dynamic = true;
            let end: Option<usize> = if c == '`' { index_of(&src, '`', i + 1) } else { Some(skip_balanced(i + 2, '(', ')', &mut malformed) - 1) };
            if end.is_none() {
                malformed = true;
            }
            cur.push_str("$(…)");
            in_word = true;
            i = end.unwrap_or(n) + 1;
            continue;
        }
        if c == '$' {
            dynamic = true;
            cur.push(c);
            in_word = true;
            i += 1;
            continue;
        }
        // Redirections (optionally preceded by an fd number glued to them, e.g. 2>).
        if c == '>' || c == '<' || (c == '&' && src.get(i + 1) == Some(&'>')) {
            if in_word && !cur.is_empty() && cur.bytes().all(|b| b.is_ascii_digit()) {
                cur.clear();
                in_word = false;
            } else {
                flush!();
            }
            let op = REDIRS.iter().find(|r| starts_with_at(&src, i, r)).copied().unwrap_or("");
            i += op.chars().count();
            while i < n && (src[i] == ' ' || src[i] == '\t') {
                i += 1;
            }
            if op == "<<" || op == "<<-" {
                // Delimiter word (quotes stripped).
                let mut d = String::new();
                while i < n && !(is_space(src[i]) || ";&|<>()".contains(src[i])) {
                    if src[i] == '\'' || src[i] == '"' {
                        let q = src[i];
                        let k = index_of(&src, q, i + 1);
                        d.push_str(&collect(&src, i + 1, k.unwrap_or(n)));
                        i = k.map_or(n, |k| k + 1);
                    } else {
                        d.push(src[i]);
                        i += 1;
                    }
                }
                pending_heredocs.push_back((d, op == "<<-"));
                toks.push(Tok::Redir { op: op.into(), target: None });
                continue;
            }
            if (op == ">&" || op == "<&") && src.get(i).is_some_and(|c| c.is_ascii_digit() || *c == '-') {
                while src.get(i).is_some_and(|c| c.is_ascii_digit() || *c == '-') {
                    i += 1;
                }
                toks.push(Tok::Redir { op: op.into(), target: None });
                continue;
            }
            pending_redir = Some(op.into());
            continue;
        }
        if let Some(op) = OPS.iter().find(|o| starts_with_at(&src, i, o)) {
            flush!();
            toks.push(Tok::Op { v: (*op).into() });
            i += op.chars().count();
            continue;
        }
        cur.push(c);
        in_word = true;
        i += 1;
    }
    if in_word {
        match pending_redir.take() {
            Some(op) => toks.push(Tok::Redir { op, target: Some(cur) }),
            None => toks.push(Tok::Word { v: cur, dynamic }),
        }
    }
    if pending_redir.is_some() {
        opaque = true;
        malformed = true;
    }
    if !pending_heredocs.is_empty() {
        malformed = true;
    }
    Lexed { toks, opaque, malformed }
}

// ---------------------------------------------------------------- parser

#[derive(Clone, Debug)]
struct Word {
    v: String,
    dynamic: bool,
}

fn word(v: &str, dynamic: bool) -> Word {
    Word { v: v.to_string(), dynamic }
}

struct Simple {
    argv: Vec<Word>,
    redirs: Vec<(String, Option<String>)>,
    /// stdin comes from a pipe.
    piped: bool,
}

fn split_commands(toks: Vec<Tok>) -> (Vec<Simple>, bool) {
    let mut cmds = Vec::new();
    let mut cur = Simple { argv: Vec::new(), redirs: Vec::new(), piped: false };
    let mut subshell = false;
    for t in toks {
        match t {
            Tok::Op { v } => {
                if v == "(" || v == ")" {
                    subshell = true;
                }
                let next = Simple { argv: Vec::new(), redirs: Vec::new(), piped: v == "|" || v == "|&" };
                let done = std::mem::replace(&mut cur, next);
                if !done.argv.is_empty() || !done.redirs.is_empty() {
                    cmds.push(done);
                }
            }
            Tok::Redir { op, target } => cur.redirs.push((op, target)),
            Tok::Word { v, dynamic } => cur.argv.push(Word { v, dynamic }),
        }
    }
    if !cur.argv.is_empty() || !cur.redirs.is_empty() {
        cmds.push(cur);
    }
    (cmds, subshell)
}

const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh"];
const KEYWORDS: &[&str] = &["if", "then", "else", "elif", "fi", "do", "done", "while", "until", "for", "case", "esac", "function", "select", "{", "}", "!", "in"];
const IGNORE: &[&str] = &[
    "echo", "printf", "true", "false", "test", "[", "[[", "export", "set", "unset", "mkdir", "pwd", "which", "type", "sleep", "date", "clear", "exit",
    "return", "cd", "pushd", "popd", "alias", "read", "whoami", "uname", "hostname", "env", "stat", "ls", "chmod", "chown", "ln", "rmdir", "shift",
    "wait", "jobs", "kill", "trap", "history",
];
const WHOLE_READERS: &[&str] = &[
    "cat", "nl", "less", "more", "bat", "tac", "wc", "md5sum", "md5", "shasum", "sha1sum", "sha256sum", "cksum", "file", "od", "xxd", "hexdump", "strings",
];
const SEARCHERS: &[&str] = &["grep", "egrep", "fgrep", "rg", "ag", "ack"];
const INTERPRETERS: &[&str] = &[
    "python", "python3", "node", "ruby", "perl", "php", "deno", "bun", "Rscript", "lua", "source", ".", "eval", "xargs", "parallel", "watch", "fd", "patch",
];
const RUNNERS: &[&str] = &[
    "pytest", "npm", "npx", "pnpm", "yarn", "make", "cargo", "go", "tsc", "jest", "vitest", "mvn", "gradle", "pip", "pip3", "uv", "poetry", "tox", "ruff",
    "black", "eslint", "prettier", "mypy", "pyright", "docker", "kubectl", "gh", "curl", "wget", "brew", "apt", "apt-get", "claude", "codex",
];
const VALUE_OPTS: &[&str] = &[
    "-e", "--regexp", "-f", "--file", "-g", "--glob", "--iglob", "-t", "--type", "-T", "--type-not", "-A", "-B", "-C", "--context", "--after-context",
    "--before-context", "-m", "--max-count", "--max-depth", "-M", "--max-columns", "-j", "--threads", "--sort", "--sortr", "--colors", "--color",
    "--type-add", "--include", "--exclude", "--exclude-dir", "-d", "-D", "--encoding",
];

/// `/^[A-Za-z_][A-Za-z0-9_]*=/`.
fn is_assignment(w: &str) -> bool {
    let b = w.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return false;
    }
    let k = b.iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count();
    b.get(k) == Some(&b'=')
}

/// `p.replace(/^\.\/(?=.)/, '')`.
fn strip_dot_slash(p: &str) -> String {
    match p.strip_prefix("./") {
        Some(rest) if rest.chars().next().is_some_and(|c| !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')) => rest.to_string(),
        _ => p.to_string(),
    }
}

fn join_cwd(base: &str, p: &str) -> String {
    if p.is_empty() || p.starts_with('/') || p.starts_with('~') || base.is_empty() {
        return strip_dot_slash(p);
    }
    strip_dot_slash(&posix::normalize(&posix::join(&[base, p])))
}

fn has_glob(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

fn basename(p: &str) -> String {
    posix::basename(p)
}

/// JavaScript `Number(s)` for a string.
pub fn js_number(s: &str) -> f64 {
    let t = crate::js::trim(s);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(d) = t.strip_prefix(prefix) {
            if d.is_empty() || !d.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return d.chars().fold(0.0, |acc, c| acc * radix as f64 + c.to_digit(radix).unwrap() as f64);
        }
    }
    // [+-]? (digits [. digits?] | . digits) ([eE] [+-]? digits)?
    let b = t.as_bytes();
    let mut k = 0;
    if matches!(b.first(), Some(b'+' | b'-')) {
        k += 1;
    }
    let int = b[k..].iter().take_while(|c| c.is_ascii_digit()).count();
    k += int;
    let mut frac = 0;
    if b.get(k) == Some(&b'.') {
        k += 1;
        frac = b[k..].iter().take_while(|c| c.is_ascii_digit()).count();
        k += frac;
    }
    if int == 0 && frac == 0 {
        return f64::NAN;
    }
    if matches!(b.get(k), Some(b'e' | b'E')) {
        let mut e = k + 1;
        if matches!(b.get(e), Some(b'+' | b'-')) {
            e += 1;
        }
        let d = b[e..].iter().take_while(|c| c.is_ascii_digit()).count();
        if d == 0 {
            return f64::NAN;
        }
        k = e + d;
    }
    if k != b.len() {
        return f64::NAN;
    }
    t.parse().unwrap_or(f64::NAN)
}

/// A regex with JavaScript's `\s` (the patterns of src/shell.ts).
fn js_re(pattern: &str) -> Regex {
    let s = r"[\t\n\x0B\x0C\r \xA0\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";
    Regex::new(&pattern.replace(r"\s", s)).unwrap()
}

fn sed_print() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| js_re(r"^\s*([0-9]+)\s*(?:,\s*([0-9]+|\$))?\s*p\s*$"))
}

fn awk_between() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| js_re(r"NR\s*>=?\s*([0-9]+)\s*&&\s*NR\s*<=?\s*([0-9]+)"))
}

fn awk_eq() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| js_re(r"^\s*NR\s*==\s*([0-9]+)\s*$"))
}

/// `/^-[a-zA-Z]+$/`.
fn short_flags(a: &str) -> bool {
    a.len() > 1 && a.starts_with('-') && a[1..].bytes().all(|b| b.is_ascii_alphabetic())
}

struct Analyzer {
    out: ShellAnalysis,
    base: String,
}

impl Analyzer {
    fn analyze(&mut self, src: &str, depth: usize) {
        if depth > 4 {
            self.out.opaque = true;
            return;
        }
        let lexed = lex(src);
        if lexed.opaque {
            self.out.opaque = true;
        }
        let (cmds, subshell) = split_commands(lexed.toks);
        if subshell {
            self.out.opaque = true;
        }
        for c in cmds {
            self.command(c, depth);
        }
    }

    fn file(&mut self, p: &Word) -> Option<String> {
        if p.dynamic || has_glob(&p.v) {
            self.out.opaque = true;
            return None;
        }
        if p.v == "-" || p.v.is_empty() {
            return None;
        }
        Some(join_cwd(&self.base, &p.v))
    }

    fn read(&mut self, p: &Word, range: ReadRange, via: &str) {
        if let Some(f) = self.file(p) {
            self.out.reads.push(ShellRead { path: f, range, via: via.into() });
        }
    }

    fn write(&mut self, w: &Word, kind: WriteKind, via: &str) {
        if ["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"].contains(&w.v.as_str()) {
            return;
        }
        if let Some(f) = self.file(w) {
            self.out.writes.push(ShellWrite { path: f, kind, via: via.into() });
        }
    }

    fn glob_search(&mut self, pattern: &str, paths: Vec<String>, via: &str) {
        self.out.searches.push(ShellSearch {
            tool: "Glob",
            pattern: pattern.into(),
            paths,
            glob: None,
            r#type: None,
            i: false,
            fixed: false,
            output_mode: "files_with_matches",
            via: via.into(),
        });
    }

    fn command(&mut self, c: Simple, depth: usize) {
        let mut argv: &[Word] = &c.argv;
        // Redirection targets are writes/reads regardless of the command.
        let via0 = basename(argv.iter().find(|w| !is_assignment(&w.v)).map_or("sh", |w| w.v.as_str()));
        for (op, target) in &c.redirs {
            let Some(t) = target else { continue };
            let w = word(t, t.contains(['$', '`']));
            match op.as_str() {
                ">" | ">|" | "&>" => self.write(&w, WriteKind::Modify, &via0),
                ">>" | "&>>" => self.write(&w, WriteKind::Append, &via0),
                "<" => self.read(&w, ReadRange::Whole, &via0),
                _ => {}
            }
        }
        // Strip assignments, keywords and transparent wrappers.
        loop {
            while let Some(first) = argv.first() {
                if !(is_assignment(&first.v) || KEYWORDS.contains(&first.v.as_str())) {
                    break;
                }
                if ["for", "while", "until", "case", "select", "function"].contains(&first.v.as_str()) {
                    self.out.opaque = true;
                }
                if ["for", "case", "select"].contains(&first.v.as_str()) {
                    return;
                }
                argv = &argv[1..];
            }
            let head = argv.first().map(|w| w.v.as_str());
            match head {
                Some("env") => {
                    argv = &argv[1..];
                    while argv.first().is_some_and(|w| is_assignment(&w.v) || w.v.starts_with('-')) {
                        argv = &argv[1..];
                    }
                    continue;
                }
                Some("command" | "time" | "nohup" | "exec" | "builtin") => {
                    argv = &argv[1..];
                    continue;
                }
                Some("nice" | "timeout" | "stdbuf") => {
                    argv = &argv[1..];
                    while argv.first().is_some_and(|w| w.v.starts_with('-') || is_duration(&w.v)) {
                        argv = &argv[1..];
                    }
                    continue;
                }
                Some("sudo") => {
                    argv = &argv[1..];
                    while argv.first().is_some_and(|w| w.v.starts_with('-')) {
                        argv = &argv[1..];
                    }
                    continue;
                }
                _ => break,
            }
        }
        let Some(first) = argv.first() else { return };
        let cmd = basename(&first.v);
        self.out.commands.push(cmd.clone());
        let args: Vec<Word> = argv[1..].to_vec();
        let cmd = cmd.as_str();

        // Shell wrappers: bash -lc '<script>'.
        if SHELLS.contains(&cmd) {
            let ci = args.iter().position(|a| {
                let v = &a.v;
                v.len() > 1 && v.starts_with('-') && v[1..].bytes().all(|b| b.is_ascii_alphabetic()) && v[1..].contains('c')
            });
            if let Some(script) = ci.and_then(|ci| args.get(ci + 1)) {
                if script.dynamic {
                    self.out.opaque = true;
                }
                let s = script.v.clone();
                self.analyze(&s, depth + 1);
            } else if args.iter().any(|a| !a.v.starts_with('-')) {
                self.out.opaque = true; // bash script.sh
            }
            return;
        }
        if cmd == "cd" || cmd == "pushd" {
            let target = args.iter().find(|a| !a.v.starts_with('-'));
            match target {
                None => {}
                Some(t) if t.dynamic || t.v.starts_with('~') || t.v.starts_with('/') => {
                    if t.v.starts_with('/') {
                        self.base = t.v.clone();
                    } else {
                        self.out.opaque = true;
                    }
                }
                Some(t) => self.base = join_cwd(&self.base, &t.v),
            }
            return;
        }
        if WHOLE_READERS.contains(&cmd) {
            for a in &args {
                if !a.v.starts_with('-') || a.v == "-" {
                    self.read(a, ReadRange::Whole, cmd);
                }
            }
            return;
        }
        match cmd {
            "head" | "tail" => return self.head_tail(cmd, &args),
            "sed" => return self.sed(&args),
            "awk" | "gawk" => return self.awk(cmd, &args),
            "diff" | "cmp" | "comm" => {
                for a in &args {
                    if !a.v.starts_with('-') {
                        self.read(a, ReadRange::Whole, cmd);
                    }
                }
                return;
            }
            "tee" => {
                let append = args.iter().any(|x| x.v == "-a" || x.v == "--append");
                for a in &args {
                    if !a.v.starts_with('-') {
                        self.write(a, if append { WriteKind::Append } else { WriteKind::Modify }, cmd);
                    }
                }
                return;
            }
            "touch" => {
                for a in &args {
                    if !a.v.starts_with('-') {
                        self.write(a, WriteKind::Create, cmd);
                    }
                }
                return;
            }
            "rm" | "unlink" => {
                for a in &args {
                    if !a.v.starts_with('-') {
                        self.write(a, WriteKind::Delete, cmd);
                    }
                }
                return;
            }
            "truncate" => {
                let mut k = 0;
                while k < args.len() {
                    if args[k].v == "-s" || args[k].v == "--size" {
                        k += 1;
                    } else if !args[k].v.starts_with('-') {
                        let a = args[k].clone();
                        self.write(&a, WriteKind::Modify, cmd);
                    }
                    k += 1;
                }
                return;
            }
            "mv" | "cp" => return self.mvcp(cmd, &args),
            "find" => return self.find(&args),
            "ls" => {
                let dirs: Vec<Word> = args.iter().filter(|x| !x.v.starts_with('-')).cloned().collect();
                let dirs = if dirs.is_empty() { vec![word(".", false)] } else { dirs };
                for a in &dirs {
                    if let Some(d) = self.file(a) {
                        self.glob_search("*", vec![d], "ls");
                    }
                }
                return;
            }
            "tree" => {
                let mut roots = Vec::new();
                for a in args.iter().filter(|x| !x.v.starts_with('-')) {
                    if let Some(f) = self.file(a) {
                        roots.push(f);
                    }
                }
                self.glob_search("**/*", if roots.is_empty() { vec![".".into()] } else { roots }, "tree");
                return;
            }
            "git" => return self.git(&args, c.piped),
            _ => {}
        }
        if SEARCHERS.contains(&cmd) {
            return self.search(cmd, &args, c.piped);
        }
        if INTERPRETERS.contains(&cmd) {
            // Running code: what it reads is unknowable here — except test entry points.
            let test_entry = (cmd == "python" || cmd == "python3")
                && args.first().is_some_and(|a| a.v == "-m")
                && args.get(1).is_some_and(|a| ["pytest", "unittest", "pip"].contains(&a.v.as_str()));
            if !(test_entry || (cmd == "node" && args.iter().any(|a| a.v == "--test"))) {
                self.out.opaque = true;
            }
            return;
        }
        if IGNORE.contains(&cmd) || RUNNERS.contains(&cmd) {
            return;
        }
        // Unknown command: opaque if it plausibly takes file arguments.
        if args.iter().any(|a| !a.v.starts_with('-') && (a.v.contains('/') || a.v.contains('.'))) {
            self.out.opaque = true;
        }
    }

    fn head_tail(&mut self, cmd: &str, args: &[Word]) {
        let mut n = 10.0;
        let mut from_line: Option<f64> = None;
        let mut bytes = false;
        let mut files: Vec<Word> = Vec::new();
        let mut k = 0;
        while k < args.len() {
            let a = args[k].v.as_str();
            let mut val: Option<String> = None;
            if a == "-n" || a == "--lines" {
                k += 1;
                val = args.get(k).map(|w| w.v.clone());
            } else if let Some(v) = a.strip_prefix("--lines=") {
                val = Some(v.into());
            } else if is_n_flag(a) {
                val = Some(a[2..].into());
            } else if a.len() > 1 && a.starts_with('-') && a[1..].bytes().all(|b| b.is_ascii_digit()) {
                val = Some(a[1..].into());
            } else if a == "-c" || a == "--bytes" {
                bytes = true;
                k += 1;
            } else if a.starts_with("-c") || a.starts_with("--bytes=") {
                bytes = true;
            } else if ["-f", "-F", "-q", "-v"].contains(&a) {
                k += 1;
                continue;
            } else if !a.starts_with('-') || a == "-" {
                files.push(args[k].clone());
            }
            if let Some(v) = val {
                if let Some(rest) = v.strip_prefix('+') {
                    from_line = Some(js_number(rest));
                } else {
                    let x = js_number(&v).abs();
                    n = if x == 0.0 || x.is_nan() { 10.0 } else { x };
                }
            }
            k += 1;
        }
        for f in &files {
            if bytes {
                self.read(f, ReadRange::Whole, cmd);
            } else if cmd == "tail" && from_line.is_some() {
                self.read(f, ReadRange::Lines([from_line.unwrap(), 1_000_000_000.0]), cmd);
            } else {
                self.read(f, if cmd == "head" { ReadRange::Head(n) } else { ReadRange::Tail(n) }, cmd);
            }
        }
    }

    fn sed(&mut self, args: &[Word]) {
        let mut quiet = false;
        let mut in_place = false;
        let mut scripts: Vec<String> = Vec::new();
        let mut rest: Vec<Word> = Vec::new();
        let mut k = 0;
        while k < args.len() {
            let a = args[k].v.as_str();
            if a == "-e" || a == "--expression" {
                k += 1;
                scripts.push(args.get(k).map(|w| w.v.clone()).unwrap_or_default());
            } else if let Some(s) = a.strip_prefix("--expression=") {
                scripts.push(s.into());
            } else if a == "-f" || a == "--file" {
                self.out.opaque = true;
                k += 1;
            } else if a == "-n" || a == "--quiet" || a == "--silent" {
                quiet = true;
            } else if a == "-i" {
                in_place = true;
                if args.get(k + 1).is_some_and(|w| w.v.is_empty()) {
                    k += 1; // BSD/macOS: `sed -i '' …` — the empty backup suffix
                }
            } else if a.starts_with("-i") || a.starts_with("--in-place") {
                in_place = true;
            } else if short_flags(a) {
                if a.contains('n') {
                    quiet = true;
                }
                if a.contains('i') {
                    in_place = true;
                }
            } else {
                rest.push(args[k].clone());
            }
            k += 1;
        }
        if scripts.is_empty() && !rest.is_empty() {
            scripts.push(rest.remove(0).v);
        }
        if in_place {
            for f in &rest {
                self.write(f, WriteKind::Modify, "sed");
            }
            return;
        }
        let mut ranges: Vec<[f64; 2]> = Vec::new();
        let mut precise = quiet;
        for s in scripts.iter().flat_map(|x| x.split(';')) {
            if let Some(m) = sed_print().captures(s) {
                let a: f64 = js_number(&m[1]);
                let b = match m.get(2).map(|x| x.as_str()) {
                    None => a,
                    Some("$") => 1_000_000_000.0,
                    Some(x) => js_number(x),
                };
                ranges.push([a, b]);
            } else if !crate::js::trim(s).is_empty() {
                precise = false;
            }
        }
        for f in &rest {
            if precise && !ranges.is_empty() {
                for r in &ranges {
                    self.read(f, ReadRange::Lines(*r), "sed");
                }
            } else {
                self.read(f, ReadRange::Whole, "sed");
            }
        }
    }

    fn awk(&mut self, cmd: &str, args: &[Word]) {
        let mut script: Option<String> = None;
        let mut files: Vec<Word> = Vec::new();
        let mut k = 0;
        while k < args.len() {
            let a = args[k].v.as_str();
            if a == "-F" || a == "-v" || a == "-f" {
                if a == "-f" {
                    self.out.opaque = true;
                }
                k += 1;
            } else if (a.starts_with("-F") || a.starts_with("-v")) && a[2..].chars().next().is_some_and(|c| !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')) {
                // -Fx, -vx
            } else if script.is_none() {
                script = Some(a.into());
            } else {
                files.push(args[k].clone());
            }
            k += 1;
        }
        let mut range = ReadRange::Whole;
        if let Some(s) = &script {
            if let Some(m) = awk_between().captures(s) {
                range = ReadRange::Lines([js_number(&m[1]), js_number(&m[2])]);
            } else if let Some(m) = awk_eq().captures(s) {
                let x = js_number(&m[1]);
                range = ReadRange::Lines([x, x]);
            }
        }
        for f in &files {
            self.read(f, range, cmd);
        }
    }

    fn mvcp(&mut self, cmd: &str, args: &[Word]) {
        let paths: Vec<&Word> = args.iter().filter(|a| !a.v.starts_with('-')).collect();
        if paths.len() < 2 {
            return;
        }
        let dest = paths[paths.len() - 1].clone();
        let sources: Vec<Word> = paths[..paths.len() - 1].iter().map(|w| (*w).clone()).collect();
        let into_dir = sources.len() > 1 || dest.v.ends_with('/');
        for s in &sources {
            if cmd == "cp" {
                self.read(s, ReadRange::Whole, cmd);
            } else {
                self.write(s, WriteKind::Delete, cmd);
            }
            let target = if into_dir { format!("{}/{}", dest.v.strip_suffix('/').unwrap_or(&dest.v), posix::basename(&s.v)) } else { dest.v.clone() };
            self.write(&word(&target, dest.dynamic || s.dynamic), WriteKind::Create, cmd);
        }
    }

    fn find(&mut self, args: &[Word]) {
        let mut roots = Vec::new();
        let mut k = 0;
        while k < args.len() {
            let a = &args[k].v;
            if a.starts_with('-') || a == "(" || a == "!" {
                break;
            }
            if let Some(f) = self.file(&args[k]) {
                roots.push(f);
            }
            k += 1;
        }
        let mut name: Option<String> = None;
        while k < args.len() {
            let a = args[k].v.as_str();
            if (a == "-name" || a == "-iname") && k + 1 < args.len() {
                k += 1;
                name = Some(args[k].v.clone());
            } else if matches!(a, "-exec" | "-execdir" | "-delete" | "-ok") {
                self.out.opaque = true;
            }
            k += 1;
        }
        let pattern = name.map_or("**/*".to_string(), |n| format!("**/{n}"));
        self.glob_search(&pattern, if roots.is_empty() { vec![".".into()] } else { roots }, "find");
    }

    fn git(&mut self, args: &[Word], piped: bool) {
        // Skip global options (-C dir, -c k=v, --no-pager…).
        let mut k = 0;
        while k < args.len() && args[k].v.starts_with('-') {
            if args[k].v == "-C" || args[k].v == "-c" {
                k += 1;
            }
            k += 1;
        }
        let sub = args.get(k).map(|w| w.v.as_str());
        let rest: Vec<Word> = args.get(k + 1..).map(<[Word]>::to_vec).unwrap_or_default();
        match sub {
            Some("grep") => self.search("git grep", &rest, piped),
            Some("apply" | "am" | "stash" | "merge" | "rebase" | "cherry-pick" | "pull" | "reset") => {
                self.out.opaque = true; // rewrites the workspace: file set unknown here
            }
            Some(s @ ("checkout" | "restore")) => {
                let dd = rest.iter().position(|a| a.v == "--");
                let files: Vec<Word> = match dd {
                    Some(d) => rest[d + 1..].to_vec(),
                    None if s == "restore" => rest.iter().filter(|a| !a.v.starts_with('-')).cloned().collect(),
                    None => Vec::new(),
                };
                if dd.is_none() && s == "checkout" {
                    self.out.opaque = true; // switching branches
                }
                let via = format!("git {s}");
                for f in &files {
                    self.write(f, WriteKind::Modify, &via);
                }
            }
            // show / diff / log / status / blame / add / commit: no workspace reads or writes we can attribute.
            _ => {}
        }
    }

    fn search(&mut self, cmd: &str, args: &[Word], piped: bool) {
        let is_rg = cmd == "rg" || cmd == "ag" || cmd == "git grep";
        let mut pattern: Option<String> = None;
        let mut paths: Vec<Word> = Vec::new();
        let mut glob: Option<String> = None;
        let mut ty: Option<String> = None;
        let (mut i, mut fixed, mut recursive, mut invert) = (false, cmd == "fgrep", is_rg, false);
        let mut mode = "content";
        let mut k = 0;
        while k < args.len() {
            let w = &args[k];
            let a = w.v.as_str();
            if a == "--" {
                for x in &args[k + 1..] {
                    if pattern.is_none() {
                        pattern = Some(x.v.clone());
                    } else {
                        paths.push(x.clone());
                    }
                }
                break;
            }
            let eq = long_eq(a);
            let name = eq.map_or(a, |(n, _)| n);
            if VALUE_OPTS.contains(&name) {
                let val = match eq {
                    Some((_, v)) => v.to_string(),
                    None => {
                        k += 1;
                        args.get(k).map(|w| w.v.clone()).unwrap_or_default()
                    }
                };
                if name == "-e" || name == "--regexp" {
                    pattern.get_or_insert(val);
                } else if name == "-f" || name == "--file" {
                    self.out.opaque = true;
                } else if ["-g", "--glob", "--iglob", "--include"].contains(&name) && !val.starts_with('!') {
                    glob.get_or_insert(val);
                } else if name == "-t" || name == "--type" {
                    ty.get_or_insert(val);
                }
                k += 1;
                continue;
            }
            if a == "-i" || a == "--ignore-case" {
                i = true;
            } else if a == "-F" || a == "--fixed-strings" {
                fixed = true;
            } else if ["-l", "--files-with-matches", "-q", "--quiet"].contains(&a) {
                mode = "files_with_matches";
            } else if a == "-c" || a == "--count" {
                mode = "count";
            } else if ["-r", "-R", "--recursive"].contains(&a) {
                recursive = true;
            } else if a == "-v" || a == "--invert-match" {
                invert = true;
            } else if short_flags(a) && !a.starts_with("--") {
                if a.contains('i') {
                    i = true;
                }
                if a.contains('F') {
                    fixed = true;
                }
                if a.contains('l') {
                    mode = "files_with_matches";
                }
                if a.contains('c') {
                    mode = "count";
                }
                if a.contains('r') || a.contains('R') {
                    recursive = true;
                }
                if a.contains('v') {
                    invert = true;
                }
            } else if a.starts_with('-') {
            } else if pattern.is_none() {
                pattern = Some(a.into());
            } else {
                paths.push(w.clone());
            }
            k += 1;
        }
        let Some(pattern) = pattern else {
            self.out.opaque = true;
            return;
        };
        if invert {
            self.out.opaque = true; // "lines not matching": not a predicate we can re-evaluate faithfully
            return;
        }
        if paths.is_empty() && (piped || (!recursive && cmd != "git grep")) {
            return; // filtering stdin, not searching files
        }
        let mut roots = Vec::new();
        for p in &paths {
            if let Some(f) = self.file(p) {
                roots.push(f);
            }
        }
        if !paths.is_empty() && roots.is_empty() {
            return;
        }
        self.out.searches.push(ShellSearch {
            tool: "Grep",
            pattern,
            paths: if roots.is_empty() { vec![".".into()] } else { roots },
            glob,
            r#type: ty,
            i,
            fixed,
            output_mode: mode,
            via: if cmd == "git grep" { "git-grep".into() } else { cmd.into() },
        });
    }
}

/// `/^-n\+?\d+$/`.
fn is_n_flag(a: &str) -> bool {
    let Some(rest) = a.strip_prefix("-n") else { return false };
    let rest = rest.strip_prefix('+').unwrap_or(rest);
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

/// `/^\d+[smhd]?$/`.
fn is_duration(v: &str) -> bool {
    let d = v.bytes().take_while(u8::is_ascii_digit).count();
    d > 0 && (d == v.len() || (d + 1 == v.len() && matches!(v.as_bytes()[d], b's' | b'm' | b'h' | b'd')))
}

/// `/^(--[a-z-]+)=(.*)$/`: a long option with its value.
fn long_eq(a: &str) -> Option<(&str, &str)> {
    let rest = a.strip_prefix("--")?;
    let k = rest.bytes().take_while(|b| b.is_ascii_lowercase() || *b == b'-').count();
    if k == 0 || rest.as_bytes().get(k) != Some(&b'=') {
        return None;
    }
    let val = &rest[k + 1..];
    if val.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    Some((&a[..k + 2], val))
}

/// A command as the tool call gives it: a shell line (Claude Code, Codex) or an argv (Codex).
#[derive(Clone, Copy, Debug)]
pub enum Command<'a> {
    Line(&'a str),
    Argv(&'a [&'a str]),
}

/// What a shell command reads, searches and writes.
pub fn analyze_shell(command: Command) -> ShellAnalysis {
    let mut a = Analyzer { out: ShellAnalysis::default(), base: String::new() };
    match command {
        Command::Line(s) => a.analyze(s, 0),
        Command::Argv(argv) => {
            let words: Vec<Word> = argv.iter().map(|v| word(v, false)).collect();
            a.command(Simple { argv: words, redirs: Vec::new(), piped: false }, 0);
        }
    }
    a.out
}

/// ripgrep/grep output → path → matching (or context) line numbers. `single_root`: the one file searched, for output
/// without file names.
pub fn parse_search_output(stdout: &str, single_root: Option<&str>) -> IndexMap<String, Vec<usize>> {
    let mut out: IndexMap<String, Vec<usize>> = IndexMap::new();
    let mut add = |p: &str, n: usize| {
        let k = p.strip_prefix("./").unwrap_or(p).to_string();
        let v = out.entry(k).or_default();
        if !v.contains(&n) {
            v.push(n);
        }
    };
    let num = |s: &str| s.parse::<usize>().unwrap_or(usize::MAX);
    for line in stdout.split('\n') {
        if line.is_empty() || line == "--" {
            continue;
        }
        let first_ok = line.chars().next().is_some_and(|c| !is_space(c) && c != ':');
        // /^([^\s:][^:]*):(\d+):/
        if first_ok {
            if let Some(colon) = line.find(':') {
                let rest = &line[colon + 1..];
                let d = rest.bytes().take_while(u8::is_ascii_digit).count();
                if d > 0 && rest.as_bytes().get(d) == Some(&b':') {
                    add(&line[..colon], num(&rest[..d]));
                    continue;
                }
            }
        }
        // /^([^\s:][^:]*?)-(\d+)-/, then the path must have a / or .
        if first_ok {
            let mut hit = None;
            for (i, c) in line.char_indices().skip(1) {
                if c == ':' {
                    break;
                }
                if c == '-' {
                    let rest = &line[i + 1..];
                    let d = rest.bytes().take_while(u8::is_ascii_digit).count();
                    if d > 0 && rest.as_bytes().get(d) == Some(&b'-') {
                        hit = Some((i, d));
                        break;
                    }
                }
            }
            if let Some((i, d)) = hit {
                let p = &line[..i];
                if p.contains(['/', '.']) {
                    add(p, num(&line[i + 1..i + 1 + d]));
                    continue;
                }
            }
        }
        if let Some(root) = single_root {
            let d = line.bytes().take_while(u8::is_ascii_digit).count();
            if d > 0 && matches!(line.as_bytes().get(d), Some(b':' | b'-')) {
                add(root, num(&line[..d]));
            }
        }
    }
    for v in out.values_mut() {
        v.sort_unstable();
    }
    out
}
