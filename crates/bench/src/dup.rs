//! Counts how often parallel works duplicated each other, in a copy of a stig store (offline measurement before
//! building duplicate detection; nothing here runs in stig). A work is a transaction, or a session when its calls
//! have none. Its change is what the store recorded of its writes: the added lines of each write hunk (the access's
//! `text`), else the Write tool's content or the Edit tool's `new_string`. Writes made by tools (git, cargo, package
//! managers) and lock files are left out. Between every two works open at the same time, three detectors look for:
//!
//! 1. the same new name: both define a function, method, type, constant or key with the same name, which neither's base
//!    defined at that path (and whether the signatures match);
//! 2. similar changes: the added lines of a work in a file (a "unit"), normalised, as hashed token shingles, compared
//!    by Jaccard and containment, exactly and by a MinHash estimate;
//! 3. identical edits: hunks of the same file with the same added lines (in the same place: their old ranges near).
//!
//! Each finding says whether stig told either work about the other at the time (any notification, a `ww`, one on that
//! path), and whether it mattered later: a side was aborted, a side's duplicated lines did not survive into its landed
//! commit (reworked, or already there when it landed), a landing state had a conflict on that path. The command line is
//! examples/dup_count.rs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;

// The definitions, lines and paths as stig's detector reads them (mascc-stig-live dup.rs): one copy of the rules.
pub use mascc_stig_live::dup::{defs, lang, lock_file, norm_line, Def, GENERIC, TOOL_WRITERS};

// ---------------------------------------------------------------------------------------------------------------
// Text: normalisation, shingles, MinHash

const KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod",
    "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while", "dyn", "function",
    "class", "interface", "export", "import", "from", "def", "var", "new", "this", "null", "undefined", "None", "True", "False", "and", "or", "not", "is", "with",
    "try", "catch", "except", "finally", "throw", "raise", "yield", "lambda", "pass", "func", "package", "go", "defer", "chan", "select", "case", "switch", "default",
    "Some", "Ok", "Err", "Option", "Result", "Vec", "String", "str", "bool", "u8", "u16", "u32", "u64", "usize", "i32", "i64", "f64", "string", "number", "void",
];

/// The tokens of a text: words, numbers, string literals and single punctuation characters. With `idents`, a word
/// that is not a keyword becomes `I`, a number `N` and a string literal `S`.
pub fn tokens(text: &str, idents: bool) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines().filter_map(norm_line) {
        let cs: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < cs.len() {
            let c = cs[i];
            if c.is_whitespace() {
                i += 1;
            } else if c.is_alphabetic() || c == '_' {
                let s = i;
                while i < cs.len() && (cs[i].is_alphanumeric() || cs[i] == '_') {
                    i += 1;
                }
                let w: String = cs[s..i].iter().collect();
                out.push(if idents && !KEYWORDS.contains(&w.as_str()) { "I".into() } else { w });
            } else if c.is_ascii_digit() {
                let s = i;
                while i < cs.len() && (cs[i].is_alphanumeric() || cs[i] == '_' || cs[i] == '.') {
                    i += 1;
                }
                out.push(if idents { "N".into() } else { cs[s..i].iter().collect() });
            } else if c == '"' || c == '\'' || c == '`' {
                let s = i;
                i += 1;
                while i < cs.len() && cs[i] != c {
                    i += if cs[i] == '\\' { 2 } else { 1 };
                }
                i = (i + 1).min(cs.len());
                out.push(if idents { "S".into() } else { cs[s..i].iter().collect() });
            } else {
                out.push(c.to_string());
                i += 1;
            }
        }
    }
    out
}

fn h64<T: Hash + ?Sized>(t: &T) -> u64 {
    // SipHash with fixed keys: the same value hashes the same in every run.
    #[allow(deprecated)]
    let mut h = std::hash::SipHasher::new();
    t.hash(&mut h);
    h.finish()
}

/// The sorted, distinct hashes of a text's `k`-token shingles (one shingle of all tokens when there are fewer).
pub fn shingles(text: &str, k: usize, idents: bool) -> Vec<u64> {
    let t = tokens(text, idents);
    let mut out: Vec<u64> = if t.len() < k { if t.is_empty() { vec![] } else { vec![h64(&t[..])] } } else { t.windows(k).map(h64).collect() };
    out.sort_unstable();
    out.dedup();
    out
}

/// The size of the intersection of two sorted, distinct lists.
pub fn common(a: &[u64], b: &[u64]) -> usize {
    let (mut i, mut j, mut n) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                n += 1;
                i += 1;
                j += 1;
            }
        }
    }
    n
}

/// Jaccard and containment (the intersection over the smaller set) of two shingle sets.
pub fn similarity(a: &[u64], b: &[u64]) -> (f64, f64) {
    if a.is_empty() || b.is_empty() {
        return (0.0, 0.0);
    }
    let c = common(a, b) as f64;
    (c / (a.len() as f64 + b.len() as f64 - c), c / a.len().min(b.len()) as f64)
}

pub const MINHASH: usize = 64;

/// A MinHash signature: per seeded hash function, the least hash of the set.
pub fn minhash(set: &[u64]) -> [u64; MINHASH] {
    let mut sig = [u64::MAX; MINHASH];
    for &x in set {
        for (i, s) in sig.iter_mut().enumerate() {
            // a cheap seeded mix (splitmix64 of x ^ seed)
            let mut z = x ^ (0x9E37_79B9_7F4A_7C15u64.wrapping_mul(i as u64 + 1));
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            *s = (*s).min(z);
        }
    }
    sig
}

/// The Jaccard estimate of two MinHash signatures.
pub fn minhash_est(a: &[u64; MINHASH], b: &[u64; MINHASH]) -> f64 {
    a.iter().zip(b).filter(|(x, y)| x == y).count() as f64 / MINHASH as f64
}

// ---------------------------------------------------------------------------------------------------------------
// Definitions

// ---------------------------------------------------------------------------------------------------------------
// The store

/// One write hunk: the added lines of a write.
#[derive(Clone, Debug)]
pub struct Hunk {
    pub access: i64,
    pub work: usize,
    pub ts: i64,
    pub path: String,
    pub old: Option<(i64, i64)>,
    pub text: String,
}

/// A transaction, or a session's calls outside any.
#[derive(Clone, Debug, Serialize)]
pub struct Work {
    pub key: String,
    /// The workspace's name, else its branch, else the session.
    pub label: String,
    pub workspace: Option<String>,
    pub sessions: BTreeSet<String>,
    pub start: i64,
    pub end: i64,
    /// `committed`, `aborted`, `open`, or `session`.
    pub status: String,
    pub base: Option<String>,
    /// (target tip, candidate) of its landing.
    pub landed: Option<(String, String)>,
    pub rejected: usize,
    /// Paths of the units its states said would not merge.
    #[serde(skip)]
    pub conflict_paths: HashSet<String>,
    /// Its span is that of its calls (a session's work, or its share of a shared transaction).
    #[serde(skip)]
    pub span_from_calls: bool,
}

/// A notification, mapped to works.
#[derive(Clone, Debug)]
pub struct Told {
    pub to: usize,
    pub from: Option<usize>,
    pub kind: String,
    pub path: Option<String>,
    pub created: i64,
}

pub struct Store {
    pub name: String,
    pub works: Vec<Work>,
    pub hunks: Vec<Hunk>,
    pub told: Vec<Told>,
    /// Writes skipped: (made by a tool, lock files, no text recorded, outside the repository).
    pub skipped: (usize, usize, usize, usize),
    /// The writes skipped for having no text: a hunk without it ([`Store::fill_from_commits`] gives it one).
    pub textless: Vec<Hunk>,
}

/// The session a subagent belongs to.
pub fn root(session: &str) -> &str {
    session.split('/').next().unwrap_or(session)
}

fn open(db: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.execute_batch("PRAGMA query_only = 1;")?;
    Ok(c)
}

impl Store {
    /// Opens a copy of a store read-only (never a live store: copy it with `sqlite3 <db> ".backup <copy>"`).
    pub fn load(name: &str, db: &Path) -> rusqlite::Result<Store> {
        let c = open(db)?;
        let mut ws_name: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
        let mut st = c.prepare("SELECT id, name, branch FROM workspace")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))? {
            let (id, n, b) = r?;
            ws_name.insert(id, (n, b));
        }
        let mut sess_ws: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
        let mut st = c.prepare("SELECT id, workspace_id, base_commit FROM session")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))? {
            let (id, w, b): (String, Option<String>, Option<String>) = r?;
            let e = sess_ws.entry(root(&id).to_string()).or_default();
            e.0 = e.0.take().or(w);
            e.1 = e.1.take().or(b);
        }
        let mut works: Vec<Work> = Vec::new();
        let mut by_key: HashMap<String, usize> = HashMap::new();
        let mut st = c.prepare("SELECT id, branch, status, began_at, ended_at, workspace_id, base_commit FROM txn ORDER BY id")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, Option<i64>>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, Option<String>>(6)?)))? {
            let (id, branch, status, began, ended, ws, base) = r?;
            let label = ws.as_ref().and_then(|w| ws_name.get(w)).and_then(|(n, _)| n.clone()).or(branch.clone()).unwrap_or_else(|| format!("txn {id}"));
            by_key.insert(format!("t{id}"), works.len());
            works.push(Work {
                key: format!("t{id}"),
                label,
                workspace: ws,
                sessions: BTreeSet::new(),
                start: began.unwrap_or(0),
                end: ended.unwrap_or(i64::MIN),
                status,
                base,
                landed: None,
                rejected: 0,
                conflict_paths: HashSet::new(),
                span_from_calls: false,
            });
        }
        let mut st = c.prepare("SELECT txn_id, result, target_tip, candidate FROM commit_rec ORDER BY id")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?)))? {
            let (t, res, tip, cand) = r?;
            if let Some(&w) = by_key.get(&format!("t{t}")) {
                if res == "landed" {
                    if let (Some(a), Some(b)) = (tip, cand) {
                        works[w].landed = Some((a, b));
                    }
                } else {
                    works[w].rejected += 1;
                }
            }
        }
        let mut st = c.prepare("SELECT txn_id, detail_json FROM txn_event WHERE kind = 'state'")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))? {
            let (t, d) = r?;
            let d: Value = d.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null);
            if d["fits"]["clean"] != Value::Bool(false) {
                continue;
            }
            if let Some(&w) = by_key.get(&format!("t{t}")) {
                for u in d["fits"]["units"].as_array().into_iter().flatten() {
                    if let Some(p) = u["path"].as_str() {
                        works[w].conflict_paths.insert(p.to_string());
                    }
                }
            }
        }
        // Calls: assign each to its work; a session's calls outside transactions form a work of their own, and a
        // transaction several sessions wrote in (a shared checkout) is a work per session.
        let mut shared: HashSet<i64> = HashSet::new();
        let mut st = c.prepare(
            "SELECT c.txn_id FROM call c JOIN access a ON a.call_id = c.id WHERE a.mode = 'write' AND c.txn_id IS NOT NULL \
             GROUP BY c.txn_id HAVING count(DISTINCT substr(c.session_id || '/', 1, instr(c.session_id || '/', '/') - 1)) > 1",
        )?;
        for r in st.query_map([], |r| r.get::<_, i64>(0))? {
            shared.insert(r?);
        }
        let key_of = |t: Option<i64>, s: &str| match t {
            Some(t) if shared.contains(&t) => format!("t{t}:{s}"),
            Some(t) => format!("t{t}"),
            None => format!("s{s}"),
        };
        let mut call_work: HashMap<i64, usize> = HashMap::new();
        let mut st = c.prepare("SELECT id, session_id, txn_id, ts_pre FROM call WHERE session_id IS NOT NULL ORDER BY ts_pre")?;
        for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<i64>>(3)?)))? {
            let (id, s, t, ts) = r?;
            let s = root(&s).to_string();
            let key = key_of(t, &s);
            let template = t.and_then(|t| by_key.get(&format!("t{t}"))).map(|&w| works[w].clone());
            let w = *by_key.entry(key.clone()).or_insert_with(|| {
                if let Some(mut w) = template {
                    w.label = format!("{} ({})", w.label, &s[..s.len().min(8)]);
                    w.key = key;
                    w.start = i64::MAX;
                    w.end = i64::MIN;
                    w.span_from_calls = true;
                    works.push(w);
                    return works.len() - 1;
                }
                let (ws, base) = sess_ws.get(&s).cloned().unwrap_or_default();
                let label = ws.as_ref().and_then(|w| ws_name.get(w)).and_then(|(n, _)| n.clone()).unwrap_or_else(|| format!("session {}", &s[..s.len().min(8)]));
                works.push(Work {
                    key,
                    label,
                    workspace: ws,
                    sessions: BTreeSet::new(),
                    start: i64::MAX,
                    end: i64::MIN,
                    status: "session".into(),
                    base,
                    landed: None,
                    rejected: 0,
                    conflict_paths: HashSet::new(),
                    span_from_calls: true,
                });
                works.len() - 1
            });
            let wk = &mut works[w];
            wk.sessions.insert(s);
            if let Some(ts) = ts {
                if wk.span_from_calls {
                    wk.start = wk.start.min(ts);
                }
                if wk.span_from_calls || wk.status == "open" || wk.end == i64::MIN {
                    wk.end = wk.end.max(ts);
                }
            }
            call_work.insert(id, w);
        }
        for w in &mut works {
            if w.end == i64::MIN {
                w.end = w.start;
            }
        }
        // Writes.
        let mut hunks = Vec::new();
        let mut skipped = (0, 0, 0, 0);
        let mut textless = Vec::new();
        let mut st = c.prepare(
            "SELECT a.id, a.call_id, c.ts_pre, r.path, a.old_start, a.old_end, a.detail_json, c.tool_name, c.input_json FROM access a \
             JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id WHERE a.mode = 'write' AND r.kind = 'file' ORDER BY c.ts_pre, a.id",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })? {
            let (id, call, ts, path, os, oe, d, tool, input) = r?;
            let Some(&w) = call_work.get(&call) else { continue };
            let d: Value = d.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null);
            let cmd = d["cmd"].as_str().unwrap_or("");
            if TOOL_WRITERS.contains(&cmd) {
                skipped.0 += 1;
                continue;
            }
            if lock_file(&path) {
                skipped.1 += 1;
                continue;
            }
            if path.starts_with('/') {
                skipped.3 += 1;
                continue;
            }
            let input: Value = input.and_then(|i| serde_json::from_str(&i).ok()).unwrap_or(Value::Null);
            let text = d["text"].as_str().map(str::to_string).or_else(|| match tool.as_deref() {
                Some("Write") => input["content"].as_str().map(str::to_string),
                Some("Edit") => input["new_string"].as_str().map(str::to_string),
                _ => None,
            });
            let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
                skipped.2 += 1;
                textless.push(Hunk { access: id, work: w, ts: ts.unwrap_or(0), path, old: os.map(|a| (a, oe.unwrap_or(a))), text: String::new() });
                continue;
            };
            hunks.push(Hunk { access: id, work: w, ts: ts.unwrap_or(0), path, old: os.map(|a| (a, oe.unwrap_or(a))), text });
        }
        // Notifications.
        let mut sess_works: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, w) in works.iter().enumerate() {
            for s in &w.sessions {
                sess_works.entry(s.clone()).or_default().push(i);
            }
        }
        let at = |s: &str, t: Option<i64>, ts: i64| -> Option<usize> {
            if let Some(t) = t {
                if let Some(&w) = by_key.get(&key_of(Some(t), root(s))).or_else(|| by_key.get(&format!("t{t}"))) {
                    return Some(w);
                }
            }
            let ws = sess_works.get(root(s))?;
            ws.iter().copied().find(|&w| works[w].start <= ts && ts <= works[w].end).or_else(|| ws.first().copied())
        };
        let mut told = Vec::new();
        let mut st = c.prepare("SELECT recipient_session, recipient_txn, source_session, source_txn, kind, path, created_at FROM notification ORDER BY created_at")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, i64>(6)?)))? {
            let (rs, rt, ss, stx, kind, path, created) = r?;
            let Some(to) = at(&rs, rt, created) else { continue };
            let from = match (&ss, stx) {
                (None, None) => None,
                (s, t) => at(s.as_deref().unwrap_or(""), t, created),
            };
            told.push(Told { to, from, kind, path, created });
        }
        Ok(Store { name: name.to_string(), works, hunks, told, skipped, textless })
    }

    /// Replaces the recorded writes with the works' own commits: per landed work, the hunks of `git diff
    /// <candidate>^1...<candidate>^2` (from where the branch last met main to its tip, so main merged in by a sync is
    /// not counted), dated at the landing. Works that did not land have no change in this view.
    pub fn use_commits(&mut self, repo: &Path) {
        self.hunks.clear();
        self.skipped = (0, 0, 0, 0);
        for (w, work) in self.works.iter().enumerate() {
            let Some((_, cand)) = &work.landed else { continue };
            let out = diff(repo, &[&format!("{cand}^1...{cand}^2")]);
            let (mut path, mut old, mut text) = (String::new(), None, String::new());
            let flush = |path: &str, old: Option<(i64, i64)>, text: &mut String, hunks: &mut Vec<Hunk>| {
                if !text.trim().is_empty() && !lock_file(path) {
                    hunks.push(Hunk { access: 0, work: w, ts: work.end, path: path.to_string(), old, text: std::mem::take(text) });
                }
                text.clear();
            };
            for l in out.lines() {
                if let Some(p) = l.strip_prefix("+++ ") {
                    flush(&path, old, &mut text, &mut self.hunks);
                    path = p.strip_prefix("b/").unwrap_or(p).to_string();
                } else if let Some(h) = l.strip_prefix("@@ -") {
                    flush(&path, old, &mut text, &mut self.hunks);
                    let a = h.split([',', ' ']).next().and_then(|a| a.parse().ok()).unwrap_or(0);
                    old = Some((a, a));
                } else if let Some(t) = l.strip_prefix('+') {
                    text.push_str(t);
                    text.push('\n');
                }
            }
            flush(&path, old, &mut text, &mut self.hunks);
        }
    }

    /// Gives the writes recorded without text the lines their work's landing added to that file (`git diff
    /// <candidate>^1...<candidate>^2 -- <path>`), at the write's time: the first such write of a work and path gets
    /// them. What the runtime reads from the file instead (mascc-stig-live dup.rs); works that never landed stay without.
    pub fn fill_from_commits(&mut self, repo: &Path) -> usize {
        let mut seen: HashSet<(usize, String)> = HashSet::new();
        let mut filled = 0;
        for h in std::mem::take(&mut self.textless) {
            if !seen.insert((h.work, h.path.clone())) {
                continue;
            }
            let Some((_, cand)) = &self.works[h.work].landed else { continue };
            let out = diff(repo, &[&format!("{cand}^1...{cand}^2"), "--", &h.path]);
            let text: String = out.lines().filter(|l| l.starts_with('+') && !l.starts_with("+++")).map(|l| format!("{}\n", &l[1..])).collect();
            if !text.trim().is_empty() {
                filled += 1;
                self.hunks.push(Hunk { text, ..h });
            }
        }
        self.hunks.sort_by_key(|h| (h.ts, h.access));
        filled
    }

    pub fn overlapping(&self, a: usize, b: usize) -> bool {
        let (x, y) = (&self.works[a], &self.works[b]);
        x.start <= y.end && y.start <= x.end
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Git (read-only): files at a commit, a landing's added lines

/// Reads files at commits from a repository, with one `git cat-file --batch`.
pub struct Git {
    child: Option<std::process::Child>,
    cache: HashMap<String, Option<String>>,
    repo: Option<std::path::PathBuf>,
}

impl Git {
    pub fn new(repo: Option<&Path>) -> Git {
        let child = repo.map(|r| Command::new("git").arg("-C").arg(r).args(["cat-file", "--batch"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().expect("git cat-file"));
        Git { child, cache: HashMap::new(), repo: repo.map(Path::to_path_buf) }
    }

    /// The file at `commit:path`, or `None` (no such file, or no repository).
    pub fn show(&mut self, commit: &str, path: &str) -> Option<String> {
        let key = format!("{commit}:{path}");
        if let Some(v) = self.cache.get(&key) {
            return v.clone();
        }
        let v = (|| {
            let child = self.child.as_mut()?;
            writeln!(child.stdin.as_mut()?, "{key}").ok()?;
            let out = child.stdout.as_mut()?;
            let mut header = Vec::new();
            let mut b = [0u8; 1];
            loop {
                out.read_exact(&mut b).ok()?;
                if b[0] == b'\n' {
                    break;
                }
                header.push(b[0]);
            }
            let header = String::from_utf8_lossy(&header).to_string();
            if header.ends_with("missing") || header.ends_with("ambiguous") {
                return None;
            }
            let size: usize = header.rsplit(' ').next()?.parse().ok()?;
            let mut body = vec![0u8; size + 1];
            out.read_exact(&mut body).ok()?;
            body.pop();
            Some(String::from_utf8_lossy(&body).to_string())
        })();
        self.cache.insert(key, v.clone());
        v
    }

    /// The normalised added lines, per path, of `git diff from to`.
    pub fn added(&self, from: &str, to: &str) -> Option<HashMap<String, HashSet<String>>> {
        let repo = self.repo.as_ref()?;
        let mut out: HashMap<String, HashSet<String>> = HashMap::new();
        let mut path = String::new();
        for l in diff(repo, &[from, to]).lines() {
            if let Some(p) = l.strip_prefix("+++ ") {
                path = p.strip_prefix("b/").unwrap_or(p).to_string();
            } else if let Some(t) = l.strip_prefix('+') {
                if let Some(n) = norm_line(t) {
                    out.entry(path.clone()).or_default().insert(n);
                }
            }
        }
        Some(out)
    }
}

/// How many of `lines` (normalised) occur in the repository at either work's base, by `git grep -F` (read-only).
fn base_has(git: &Git, works: [&Work; 2], lines: &[&str]) -> usize {
    let Some(repo) = &git.repo else { return 0 };
    let mut found: HashSet<String> = HashSet::new();
    for base in works.iter().filter_map(|w| w.base.as_deref()).collect::<BTreeSet<_>>() {
        let mut c = Command::new("git");
        c.arg("-C").arg(repo).args(["grep", "-h", "-o", "-F", "-I"]);
        for l in lines {
            c.arg("-e").arg(l);
        }
        c.arg(base);
        let out = c.output().unwrap_or_else(|e| panic!("git grep in {}: {e}", repo.display()));
        // 0: found, 1: none; anything else is an error.
        assert!(out.status.code().is_some_and(|c| c <= 1), "git grep in {}: {}", repo.display(), String::from_utf8_lossy(&out.stderr));
        // With -h, each line is just the matched text.
        found.extend(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string));
    }
    lines.iter().filter(|l| found.contains(**l)).count()
}

/// `git diff -U0` in a repository (read-only); a failure is fatal, so that a busy machine can't quietly empty a count.
fn diff(repo: &Path, range: &[&str]) -> String {
    match Command::new("git").arg("-C").arg(repo).args(["diff", "--no-color", "--no-renames", "-U0"]).args(range).output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => panic!("git diff {range:?} in {}: {}", repo.display(), String::from_utf8_lossy(&o.stderr)),
        Err(e) => panic!("git diff in {}: {e}", repo.display()),
    }
}

impl Drop for Git {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            drop(c.stdin.take());
            let _ = c.wait();
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The detectors

#[derive(Clone, Debug, Default, Serialize)]
pub struct Context {
    /// Notifications between the two works, either way.
    pub told: usize,
    /// Of which `ww`.
    pub told_ww: usize,
    /// Of which on a path of the finding.
    pub told_path: usize,
    /// Told before the later of the two duplicated writes (in time to save work).
    pub told_before: bool,
    /// A side was aborted.
    pub aborted: bool,
    /// Per side, the share of the duplicated lines that are in its landed change (`None`: not landed, or unknown).
    pub survived: [Option<f64>; 2],
    /// A side's landing states had a conflict on a path of the finding.
    pub conflict: bool,
    /// A side was rejected at landing (any reason).
    pub rejected: bool,
    /// The later write came after the other work had landed (it could have seen the code on main).
    pub after_land: bool,
}

impl Context {
    /// It mattered later: an abort, a side's duplicated lines gone from its landing (reworked or already there), or a
    /// landing conflict on the path.
    pub fn mattered(&self) -> bool {
        self.aborted || self.conflict || self.survived.iter().flatten().any(|&s| s < 0.5)
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Finding {
    /// `symbol`, `similar`, `identical`.
    pub detector: &'static str,
    pub works: [String; 2],
    pub labels: [String; 2],
    pub paths: [String; 2],
    pub same_file: bool,
    /// The two paths are in the same language.
    pub same_lang: bool,
    /// Symbol: the name and kind; similar: the levels; identical: whether in the same place.
    pub what: String,
    /// Symbol: the signatures match. Identical: in the same place.
    pub flag: bool,
    pub jaccard: f64,
    pub containment: f64,
    /// Identifier-normalised Jaccard and containment.
    pub jaccard_i: f64,
    pub containment_i: f64,
    pub minhash: f64,
    /// Similar: the best Jaccard between a hunk of each side.
    pub hunk_jaccard: f64,
    /// Similar: distinct lines (normalised, of at least 10 characters, in fewer than `common_works` works) in both.
    pub shared_lines: usize,
    /// Similar: of the shared lines, those already somewhere in the repository at either work's base (a template both
    /// copied, not each other's work).
    pub shared_in_base: usize,
    /// Similar: the best pair of hunks is at the same old lines of the same file (the same lines edited by both: a
    /// conflict, not duplicated work). Identical: in the same place.
    pub same_place: bool,
    /// Similar: the best pair of hunks, and the shared lines (quoted only on request).
    #[serde(skip)]
    pub detail: [String; 3],
    /// Size of each side, in shingles (similar) or lines.
    pub sizes: [usize; 2],
    /// The text compared, one per side (quoted only on request).
    #[serde(skip)]
    pub texts: [String; 2],
    pub ctx: Context,
}

#[derive(Clone, Debug)]
pub struct Opts {
    pub k: usize,
    /// Least shingles of each unit for the similarity detector.
    pub min_shingles: usize,
    /// Least Jaccard or containment (raw or identifier-normalised) to report a similar pair.
    pub floor: f64,
    /// A name defined by this many works or more is common, not a duplicate.
    pub common_works: usize,
    /// Least significant lines of an identical hunk.
    pub min_lines: usize,
    /// Old ranges within this many lines are "the same place".
    pub near: i64,
    /// Compare only what is not in the work's base file (needs the repository).
    pub subtract_base: bool,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts { k: 5, min_shingles: 15, floor: 0.3, common_works: 4, min_lines: 2, near: 40, subtract_base: true }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Cost {
    pub work_pairs: usize,
    pub unit_pairs: usize,
    pub exact_ns: f64,
    pub minhash_ns: f64,
    pub symbol_pairs: usize,
    pub symbol_ns: f64,
    pub identical_pairs: usize,
    pub identical_ns: f64,
    pub hunk_pairs: usize,
    pub hunk_ns: f64,
    pub lines_ns: f64,
    /// Mean absolute error of the MinHash estimate on pairs with Jaccard ≥ 0.1.
    pub minhash_err: f64,
}

/// A distinct hunk of a unit: its text, shingles, old range.
pub type UnitHunk = (String, Vec<u64>, Option<(i64, i64)>);

/// A definition with the path that has it and when it was written.
type Placed = (Def, String, i64);

/// Per landed work, its landing's added lines per path (`None`: unknown).
type Landed = HashMap<usize, Option<HashMap<String, HashSet<String>>>>;

pub struct Unit {
    pub work: usize,
    pub path: String,
    pub text: String,
    pub first: i64,
    pub last: i64,
    pub sh: Vec<u64>,
    pub sh_i: Vec<u64>,
    pub mh: [u64; MINHASH],
    /// Each distinct hunk's text and shingles (hunks of at least `min_shingles`).
    pub hunks: Vec<UnitHunk>,
    /// The distinct normalised lines of at least 10 characters, sorted.
    pub lines: Vec<String>,
}

/// Each work's added lines per path, in time order, the same hunk text once. `base` gives the file at the work's base
/// (`None`: unknown, or new): when `o.subtract_base`, what the base already had (shingles, lines) is left out, so that
/// two works editing the same existing line don't look alike for what neither wrote.
pub fn units(s: &Store, o: &Opts, base: &mut dyn FnMut(usize, &str) -> Option<String>) -> Vec<Unit> {
    type Texts = Vec<(String, Option<(i64, i64)>)>;
    let mut m: BTreeMap<(usize, String), (Texts, i64, i64)> = BTreeMap::new();
    for h in &s.hunks {
        let e = m.entry((h.work, h.path.clone())).or_insert_with(|| (Vec::new(), h.ts, h.ts));
        if !e.0.iter().any(|(t, _)| *t == h.text) {
            e.0.push((h.text.clone(), h.old));
        }
        e.1 = e.1.min(h.ts);
        e.2 = e.2.max(h.ts);
    }
    m.into_iter()
        .map(|((work, path), (texts, first, last))| {
            let text = texts.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join("\n");
            let b = if o.subtract_base { base(work, &path) } else { None };
            let (bs, bi, bl): (HashSet<u64>, HashSet<u64>, HashSet<String>) = match &b {
                Some(b) => (shingles(b, o.k, false).into_iter().collect(), shingles(b, o.k, true).into_iter().collect(), b.lines().filter_map(norm_line).collect()),
                None => Default::default(),
            };
            let new = |mut v: Vec<u64>, base: &HashSet<u64>| {
                v.retain(|x| !base.contains(x));
                v
            };
            let sh = new(shingles(&text, o.k, false), &bs);
            let sh_i = new(shingles(&text, o.k, true), &bi);
            let mh = minhash(&sh);
            let hunks = texts.iter().map(|(t, old)| (t.clone(), new(shingles(t, o.k, false), &bs), *old)).filter(|(_, h, _)| h.len() >= o.min_shingles).collect();
            let mut lines: Vec<String> = text.lines().filter_map(norm_line).filter(|l| l.len() >= 10 && !bl.contains(l)).collect();
            lines.sort();
            lines.dedup();
            Unit { work, path, text, first, last, sh, sh_i, mh, hunks, lines }
        })
        .collect()
}

fn context(s: &Store, git: &Git, landed: &mut Landed, (a, b): (usize, usize), paths: [&str; 2], texts: [&str; 2], later: i64) -> Context {
    let pair = |t: &Told| t.from == Some(a) && t.to == b || t.from == Some(b) && t.to == a;
    let between: Vec<&Told> = s.told.iter().filter(|t| pair(t)).collect();
    let (wa, wb) = (&s.works[a], &s.works[b]);
    let mut survived = [None, None];
    for (i, (w, idx)) in [(wa, a), (wb, b)].into_iter().enumerate() {
        let Some((from, to)) = &w.landed else { continue };
        let added = landed.entry(idx).or_insert_with(|| git.added(from, to));
        let Some(added) = added else { continue };
        let lines: Vec<String> = texts[i].lines().filter_map(norm_line).collect();
        if lines.is_empty() {
            continue;
        }
        let there = added.get(paths[i]);
        // A line survives when the landing added it, or (a signature) a line that begins with it.
        let kept = |l: &String| there.is_some_and(|t| t.contains(l) || t.iter().any(|x| x.starts_with(l.as_str())));
        survived[i] = Some(lines.iter().filter(|l| kept(l)).count() as f64 / lines.len() as f64);
    }
    let first_land = [wa, wb].iter().filter(|w| w.status == "committed").map(|w| w.end).min();
    Context {
        told: between.len(),
        told_ww: between.iter().filter(|t| t.kind == "ww").count(),
        told_path: between.iter().filter(|t| t.path.as_deref().is_some_and(|p| paths.contains(&p))).count(),
        told_before: between.iter().any(|t| t.created <= later),
        aborted: wa.status == "aborted" || wb.status == "aborted",
        survived,
        conflict: paths.iter().any(|p| wa.conflict_paths.contains(*p) || wb.conflict_paths.contains(*p)),
        rejected: wa.rejected + wb.rejected > 0,
        after_land: [(wa, b), (wb, a)].iter().any(|(w, _)| w.status == "committed" && w.end < later) && first_land.is_some_and(|f| f < later),
    }
}

/// The whole analysis of one store: the findings of the three detectors, and what the comparisons cost.
pub fn analyse(s: &Store, repo: Option<&Path>, o: &Opts) -> (Vec<Finding>, Cost) {
    let mut git = Git::new(repo);
    let mut landed: Landed = HashMap::new();
    let mut out = Vec::new();
    let mut cost = Cost::default();
    let n = s.works.len();
    let pairs: Vec<(usize, usize)> = (0..n).flat_map(|a| (a + 1..n).map(move |b| (a, b))).filter(|&(a, b)| s.overlapping(a, b)).collect();
    let pairs: Vec<(usize, usize)> = pairs.into_iter().filter(|&(a, b)| s.hunks.iter().any(|h| h.work == a) && s.hunks.iter().any(|h| h.work == b)).collect();
    cost.work_pairs = pairs.len();

    // 1. Same new name.
    let mut wdefs: Vec<BTreeMap<String, Vec<Placed>>> = vec![BTreeMap::new(); n];
    for h in &s.hunks {
        for d in defs(&h.path, &h.text) {
            let e = wdefs[h.work].entry(d.name.clone()).or_default();
            if !e.iter().any(|(x, p, _)| x == &d && p == &h.path) {
                e.push((d, h.path.clone(), h.ts));
            }
        }
    }
    let mut defined_by: HashMap<&str, usize> = HashMap::new();
    for m in &wdefs {
        for k in m.keys() {
            *defined_by.entry(k.as_str()).or_default() += 1;
        }
    }
    let existed = |git: &mut Git, w: &Work, path: &str, d: &Def| -> bool {
        let Some(base) = &w.base else { return false };
        let Some(text) = git.show(base, path) else { return false };
        defs(path, &text).iter().any(|x| x.name == d.name && x.kind == d.kind)
    };
    let t0 = std::time::Instant::now();
    let mut candidates = Vec::new();
    for &(a, b) in &pairs {
        for (name, da) in &wdefs[a] {
            cost.symbol_pairs += 1;
            let Some(db) = wdefs[b].get(name) else { continue };
            if GENERIC.contains(&name.as_str()) || name.len() < 3 || defined_by.get(name.as_str()).copied().unwrap_or(0) >= o.common_works {
                continue;
            }
            candidates.push((a, b, name.clone(), da.clone(), db.clone()));
        }
    }
    cost.symbol_ns = t0.elapsed().as_nanos() as f64 / cost.symbol_pairs.max(1) as f64;
    for (a, b, name, da, db) in candidates {
        // The best matching pair of definitions: same path and kind first, then same kind.
        let mut best: Option<(&Placed, &Placed)> = None;
        for x in &da {
            for y in &db {
                let score = |p: &(&Placed, &Placed)| (p.0 .1 == p.1 .1) as u8 * 2 + (p.0 .0.kind == p.1 .0.kind) as u8 + (p.0 .0.sig == p.1 .0.sig) as u8;
                if best.is_none_or(|bb| score(&(x, y)) > score(&bb)) {
                    best = Some((x, y));
                }
            }
        }
        let Some((x, y)) = best else { continue };
        if x.0.kind != y.0.kind && !(matches!(x.0.kind, "fn" | "method") && matches!(y.0.kind, "fn" | "method")) {
            continue;
        }
        if existed(&mut git, &s.works[a], &x.1, &x.0) || existed(&mut git, &s.works[b], &y.1, &y.0) {
            continue;
        }
        let later = x.2.max(y.2);
        let ctx = context(s, &git, &mut landed, (a, b), [&x.1, &y.1], [&x.0.sig, &y.0.sig], later);
        out.push(Finding {
            detector: "symbol",
            works: [s.works[a].key.clone(), s.works[b].key.clone()],
            labels: [s.works[a].label.clone(), s.works[b].label.clone()],
            paths: [x.1.clone(), y.1.clone()],
            same_file: x.1 == y.1,
            same_lang: lang(&x.1) == lang(&y.1),
            what: format!("{} {name}", x.0.kind),
            flag: x.0.sig == y.0.sig,
            jaccard: 0.0,
            containment: 0.0,
            jaccard_i: 0.0,
            containment_i: 0.0,
            minhash: 0.0,
            hunk_jaccard: 0.0,
            shared_lines: 0,
            shared_in_base: 0,
            same_place: false,
            detail: Default::default(),
            sizes: [1, 1],
            texts: [x.0.sig.clone(), y.0.sig.clone()],
            ctx,
        });
    }

    // 2. Similar changes.
    let us = units(s, o, &mut |w, p| s.works[w].base.as_deref().and_then(|b| git.show(b, p)));
    let mut by_work: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, u) in us.iter().enumerate() {
        if u.sh.len() >= o.min_shingles {
            by_work[u.work].push(i);
        }
    }
    let unit_pairs: Vec<(usize, usize)> = pairs.iter().flat_map(|&(a, b)| by_work[a].iter().flat_map(|&x| by_work[b].iter().map(move |&y| (x, y))).collect::<Vec<_>>()).collect();
    cost.unit_pairs = unit_pairs.len();
    let t0 = std::time::Instant::now();
    let exact: Vec<(f64, f64)> = unit_pairs.iter().map(|&(x, y)| similarity(&us[x].sh, &us[y].sh)).collect();
    cost.exact_ns = t0.elapsed().as_nanos() as f64 / unit_pairs.len().max(1) as f64;
    let t0 = std::time::Instant::now();
    let est: Vec<f64> = unit_pairs.iter().map(|&(x, y)| minhash_est(&us[x].mh, &us[y].mh)).collect();
    cost.minhash_ns = t0.elapsed().as_nanos() as f64 / unit_pairs.len().max(1) as f64;
    // Hunk against hunk: the best pair of each pair of units.
    let t0 = std::time::Instant::now();
    let best: Vec<(f64, usize, usize)> = unit_pairs
        .iter()
        .map(|&(x, y)| {
            let mut b = (0.0, 0, 0);
            for (i, (_, hx, _)) in us[x].hunks.iter().enumerate() {
                for (j, (_, hy, _)) in us[y].hunks.iter().enumerate() {
                    cost.hunk_pairs += 1;
                    let (jj, _) = similarity(hx, hy);
                    if jj > b.0 {
                        b = (jj, i, j);
                    }
                }
            }
            b
        })
        .collect();
    cost.hunk_ns = t0.elapsed().as_nanos() as f64 / cost.hunk_pairs.max(1) as f64;
    // Shared lines, leaving out lines common in the store (imports, boilerplate).
    let mut line_works: HashMap<&str, HashSet<usize>> = HashMap::new();
    for u in &us {
        for l in &u.lines {
            line_works.entry(l.as_str()).or_default().insert(u.work);
        }
    }
    let t0 = std::time::Instant::now();
    let shared: Vec<Vec<&str>> = unit_pairs
        .iter()
        .map(|&(x, y)| {
            let ly: HashSet<&str> = us[y].lines.iter().map(String::as_str).collect();
            us[x].lines.iter().map(String::as_str).filter(|l| ly.contains(l) && line_works[l].len() < o.common_works).collect()
        })
        .collect();
    cost.lines_ns = t0.elapsed().as_nanos() as f64 / unit_pairs.len().max(1) as f64;
    let (mut err, mut errn) = (0.0, 0);
    for (i, &(x, y)) in unit_pairs.iter().enumerate() {
        let (j, c) = exact[i];
        if j >= 0.1 {
            err += (est[i] - j).abs();
            errn += 1;
        }
        let (ji, ci) = similarity(&us[x].sh_i, &us[y].sh_i);
        let (hj, bx, by) = best[i];
        let big = us[x].sh.len().min(us[y].sh.len()) >= 30;
        if j.max(ji).max(hj).max(if big { c } else { 0.0 }) < o.floor && shared[i].len() < 3 {
            continue;
        }
        let (ux, uy) = (&us[x], &us[y]);
        let near = |a: Option<(i64, i64)>, b: Option<(i64, i64)>| matches!((a, b), (Some(p), Some(q)) if p.0 <= q.1 + o.near && q.0 <= p.1 + o.near);
        let same_place = ux.path == uy.path && hj > 0.0 && near(ux.hunks.get(bx).and_then(|h| h.2), uy.hunks.get(by).and_then(|h| h.2));
        // The shared lines the repository already had somewhere at either base: a template both copied.
        let in_base = if shared[i].len() >= 3 { base_has(&git, [&s.works[ux.work], &s.works[uy.work]], &shared[i]) } else { 0 };
        let detail = [
            ux.hunks.get(bx).map(|h| h.0.clone()).unwrap_or_default(),
            uy.hunks.get(by).map(|h| h.0.clone()).unwrap_or_default(),
            shared[i].join("\n"),
        ];
        let later = ux.last.max(uy.last);
        let ctx = context(s, &git, &mut landed, (ux.work, uy.work), [&ux.path, &uy.path], [&ux.text, &uy.text], later);
        out.push(Finding {
            detector: "similar",
            works: [s.works[ux.work].key.clone(), s.works[uy.work].key.clone()],
            labels: [s.works[ux.work].label.clone(), s.works[uy.work].label.clone()],
            paths: [ux.path.clone(), uy.path.clone()],
            same_file: ux.path == uy.path,
            same_lang: lang(&ux.path) == lang(&uy.path),
            what: String::new(),
            flag: false,
            jaccard: j,
            containment: c,
            jaccard_i: ji,
            containment_i: ci,
            minhash: est[i],
            hunk_jaccard: hj,
            shared_lines: shared[i].len(),
            shared_in_base: in_base,
            same_place,
            detail,
            sizes: [ux.sh.len(), uy.sh.len()],
            texts: [ux.text.clone(), uy.text.clone()],
            ctx,
        });
    }
    cost.minhash_err = if errn > 0 { err / errn as f64 } else { 0.0 };

    // 3. Identical edits.
    let norm = |t: &str| t.lines().filter_map(norm_line).collect::<Vec<_>>();
    let mut wh: Vec<Vec<(usize, Vec<String>)>> = vec![Vec::new(); n];
    for (i, h) in s.hunks.iter().enumerate() {
        let lines = norm(&h.text);
        if lines.iter().filter(|l| l.len() >= 10).count() >= o.min_lines && !wh[h.work].iter().any(|(j, l)| s.hunks[*j].path == h.path && *l == lines) {
            wh[h.work].push((i, lines));
        }
    }
    let t0 = std::time::Instant::now();
    let mut same = Vec::new();
    for &(a, b) in &pairs {
        for (i, la) in &wh[a] {
            for (j, lb) in &wh[b] {
                cost.identical_pairs += 1;
                if la == lb {
                    same.push((*i, *j));
                }
            }
        }
    }
    cost.identical_ns = t0.elapsed().as_nanos() as f64 / cost.identical_pairs.max(1) as f64;
    for (i, j) in same {
        let (x, y) = (&s.hunks[i], &s.hunks[j]);
        let near = x.path == y.path && matches!((x.old, y.old), (Some(p), Some(q)) if (p.0 - q.0).abs() <= o.near);
        let ctx = context(s, &git, &mut landed, (x.work, y.work), [&x.path, &y.path], [&x.text, &y.text], x.ts.max(y.ts));
        out.push(Finding {
            detector: "identical",
            works: [s.works[x.work].key.clone(), s.works[y.work].key.clone()],
            labels: [s.works[x.work].label.clone(), s.works[y.work].label.clone()],
            paths: [x.path.clone(), y.path.clone()],
            same_file: x.path == y.path,
            same_lang: lang(&x.path) == lang(&y.path),
            what: if near { "same place".into() } else if x.path == y.path { "same file elsewhere".into() } else { "other file".into() },
            flag: near,
            jaccard: 1.0,
            containment: 1.0,
            jaccard_i: 1.0,
            containment_i: 1.0,
            minhash: 1.0,
            hunk_jaccard: 1.0,
            shared_lines: 0,
            shared_in_base: 0,
            same_place: near,
            detail: Default::default(),
            sizes: [norm(&x.text).len(), norm(&y.text).len()],
            texts: [x.text.clone(), y.text.clone()],
            ctx,
        });
    }
    (out, cost)
}

// ---------------------------------------------------------------------------------------------------------------
// The detectors as built (mascc-stig-live dup.rs), replayed on a store

/// A finding of the built detectors: the pair (the work whose write found it first), when, and its tier.
#[derive(Clone, Debug, Serialize)]
pub struct Built {
    /// `names` or `lines`.
    pub detector: &'static str,
    pub works: [usize; 2],
    pub labels: [String; 2],
    /// The write that made it.
    pub at: i64,
    pub same_file: bool,
    /// The names, or how many lines.
    pub what: String,
    pub paths: [String; 2],
    /// Its tier: interrupt (the same names in the same file, before either landed) or the digest.
    pub interrupt: bool,
}

/// Replays the writes of a store, in time order, through the detectors stig runs (mascc_stig_live::dup: the same index,
/// the same rules, the same `git grep` of each base in `repo`): one finding per pair of works open together and
/// detector, as stig would queue them. Works in one workspace are not compared (stig doesn't). Needs the repository
/// (without it, no new code can be told from the starting code).
pub fn built(s: &Store, repo: Option<&Path>) -> Vec<Built> {
    use mascc_stig_live::dup as d;
    let Some(cwd) = repo.and_then(Path::to_str) else { return Vec::new() };
    let n = s.works.len();
    let mut ix: Vec<d::Index> = vec![d::Index::default(); n];
    let mut texts: Vec<HashMap<u64, String>> = vec![HashMap::new(); n];
    let mut done: HashSet<(usize, usize, &str)> = HashSet::new();
    let mut names_known: HashMap<(String, String, String), bool> = HashMap::new();
    let mut lines_known: HashMap<(String, u64), bool> = HashMap::new();
    let mut order: Vec<usize> = (0..s.hunks.len()).collect();
    order.sort_by_key(|&i| (s.hunks[i].ts, s.hunks[i].access));
    let mut out = Vec::new();
    for i in order {
        let h = &s.hunks[i];
        let w = h.work;
        let mut fresh = d::Fresh::default();
        ix[w].add(&h.path, &h.text, &mut fresh);
        for l in h.text.lines().filter_map(d::norm_line) {
            texts[w].entry(d::line_hash(&l)).or_insert(l);
        }
        if fresh.is_empty() {
            continue;
        }
        let ws = &s.works[w];
        let open: Vec<usize> = (0..n)
            .filter(|&o| o != w && s.works[o].start <= h.ts && h.ts <= s.works[o].end && (ws.workspace.is_none() || s.works[o].workspace != ws.workspace))
            .filter(|&o| !ix[o].defs.is_empty() || !ix[o].lines.is_empty())
            .collect();
        if open.is_empty() {
            continue;
        }
        let (name_works, line_works) = d::counts(open.iter().map(|&o| &ix[o]).chain(std::iter::once(&ix[w])));
        let common_name = |x: &str| name_works.get(x).copied().unwrap_or(0) >= d::COMMON_WORKS;
        let common_line = |x: u64| line_works.get(&x).copied().unwrap_or(0) >= d::COMMON_WORKS;
        for o in open {
            if !ix[o].touched_by(&fresh) {
                continue;
            }
            let bases: BTreeSet<&str> = [ws.base.as_deref(), s.works[o].base.as_deref()].into_iter().flatten().collect();
            if bases.is_empty() {
                continue;
            }
            let key = (w.min(o), w.max(o));
            let labels = [ws.label.clone(), s.works[o].label.clone()];
            let their_names = ix[o].names();
            if !done.contains(&(key.0, key.1, "names")) && fresh.names.iter().any(|x| their_names.contains(x.as_str())) {
                let mut pairs = d::same_names(&ix[w], &ix[o], &common_name);
                let wanted: Vec<(String, String)> = pairs.iter().map(|(m, _)| (d::lang(&m.path).to_string(), m.def.name.clone())).collect::<BTreeSet<_>>().into_iter().collect();
                for b in &bases {
                    let ask: Vec<(String, String)> = wanted.iter().filter(|(l, x)| !names_known.contains_key(&(b.to_string(), l.clone(), x.clone()))).cloned().collect();
                    if !ask.is_empty() {
                        let found = d::defined_at(cwd, b, &ask).unwrap_or_else(|| ask.iter().cloned().collect());
                        for (l, x) in ask {
                            let there = found.contains(&(l.clone(), x.clone()));
                            names_known.insert((b.to_string(), l, x), there);
                        }
                    }
                }
                pairs.retain(|(m, _)| !bases.iter().any(|b| names_known.get(&(b.to_string(), d::lang(&m.path).to_string(), m.def.name.clone())) == Some(&true)));
                if !pairs.is_empty() {
                    done.insert((key.0, key.1, "names"));
                    let same_file = pairs.iter().any(|(m, t)| m.path == t.path);
                    let (m, t) = pairs.iter().find(|(m, t)| m.path == t.path).unwrap_or(&pairs[0]);
                    out.push(Built {
                        detector: "names",
                        works: [w, o],
                        labels: labels.clone(),
                        at: h.ts,
                        same_file,
                        what: pairs.iter().map(|(m, _)| m.def.name.as_str()).collect::<Vec<_>>().join(", "),
                        paths: [m.path.clone(), t.path.clone()],
                        interrupt: same_file,
                    });
                }
            }
            if !done.contains(&(key.0, key.1, "lines")) && fresh.lines.iter().any(|x| ix[o].lines.values().any(|v| v.contains(x))) {
                let mut shared = d::shared_lines(&ix[w], &ix[o], &common_line);
                if shared.len() < d::MIN_SHARED_LINES {
                    continue;
                }
                for b in &bases {
                    let ask: Vec<&str> = shared.iter().filter(|(x, _, _)| !lines_known.contains_key(&(b.to_string(), *x))).filter_map(|(x, _, _)| texts[w].get(x).map(String::as_str)).collect();
                    if !ask.is_empty() {
                        let found = d::present_at(cwd, b, &ask).unwrap_or_else(|| ask.iter().map(|l| l.to_string()).collect());
                        for l in ask {
                            lines_known.insert((b.to_string(), d::line_hash(l)), found.contains(l));
                        }
                    }
                }
                shared.retain(|(x, _, _)| !bases.iter().any(|b| lines_known.get(&(b.to_string(), *x)) != Some(&false)));
                if shared.len() >= d::MIN_SHARED_LINES {
                    done.insert((key.0, key.1, "lines"));
                    out.push(Built {
                        detector: "lines",
                        works: [w, o],
                        labels,
                        at: h.ts,
                        same_file: false,
                        what: format!("{} lines", shared.len()),
                        paths: [shared[0].1.clone(), shared[0].2.clone()],
                        interrupt: false,
                    });
                }
            }
        }
    }
    out
}

/// How much of a finding's duplicate is still in both files at `rev` (a commit of the repository `git` reads): for a
/// name, 1 when both files still define it, else 0; for similar changes, how many of the shared lines both files still
/// have; for identical edits, how many of the hunk's lines. 0 when either file is gone. The findings are of the past
/// (the store, the landings); this tells whether the duplication was since removed.
pub fn still_in_both(git: &mut Git, rev: &str, f: &Finding) -> usize {
    let (Some(a), Some(b)) = (git.show(rev, &f.paths[0]), git.show(rev, &f.paths[1])) else { return 0 };
    match f.detector {
        "symbol" => {
            let name = f.what.split_once(' ').map_or(f.what.as_str(), |(_, n)| n);
            let has = |path: &str, text: &str| defs(path, text).iter().any(|d| d.name == name);
            usize::from(has(&f.paths[0], &a) && has(&f.paths[1], &b))
        }
        _ => {
            let lines = |t: &str| t.lines().filter_map(norm_line).collect::<HashSet<String>>();
            let (la, lb) = (lines(&a), lines(&b));
            let wanted: Vec<String> = if f.detector == "similar" { f.detail[2].lines().map(str::to_string).collect() } else { f.texts[0].lines().filter_map(norm_line).filter(|l| l.len() >= 10).collect() };
            wanted.iter().filter(|l| la.contains(*l) && lb.contains(*l)).count()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn still_in_both_reads_the_files_at_a_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(repo).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        let shared = "pub const CHANNEL_CREATED: &str = \"mascc.board.channel.created.v1\";\npub const ITEM_POSTED: &str = \"mascc.board.item.posted.v1\";\n";
        std::fs::write(repo.join("a.rs"), shared).unwrap();
        std::fs::write(repo.join("b.rs"), shared).unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "both"]);
        let both = git(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("b.rs"), "include!(\"spec.rs\");\n").unwrap();
        git(&["commit", "-q", "-am", "one"]);
        let one = git(&["rev-parse", "HEAD"]);
        let paths = ["a.rs".to_string(), "b.rs".to_string()];
        let name = Finding { detector: "symbol", paths: paths.clone(), what: "const CHANNEL_CREATED".into(), ..Default::default() };
        let lines = Finding { detector: "similar", paths, detail: [String::new(), String::new(), shared.lines().map(|l| norm_line(l).unwrap()).collect::<Vec<_>>().join("\n")], ..Default::default() };
        let mut g = Git::new(Some(repo));
        assert_eq!((still_in_both(&mut g, &both, &name), still_in_both(&mut g, &both, &lines)), (1, 2));
        assert_eq!((still_in_both(&mut g, &one, &name), still_in_both(&mut g, &one, &lines)), (0, 0));
        assert_eq!(still_in_both(&mut g, &one, &Finding { paths: ["a.rs".into(), "gone.rs".into()], ..name }), 0);
    }

    #[test]
    fn lines_and_tokens() {
        assert_eq!(norm_line("   let  x =\t1; "), Some("let x = 1;".into()));
        assert_eq!(norm_line("  });"), None);
        assert_eq!(tokens("let foo = bar(1, \"x y\");", false), ["let", "foo", "=", "bar", "(", "1", ",", "\"x y\"", ")", ";"]);
        assert_eq!(tokens("let foo = bar(1, \"x y\");", true), ["let", "I", "=", "I", "(", "N", ",", "S", ")", ";"]);
    }

    #[test]
    fn similarity_of_texts() {
        let a = shingles("fn grant_id(g: &Grant) -> String {\n    let mut h = 0xcbf2_9ce4_8422_2325u64;\n    for b in g.channel.bytes() { h ^= b as u64; }\n}", 5, false);
        let b = shingles("pub fn grant_id(g: &Grant) -> String {\n  let mut h = 0xcbf2_9ce4_8422_2325u64;\n  for b in g.channel.bytes() {\n h ^= b as u64;\n }\n}", 5, false);
        let (j, c) = similarity(&a, &b);
        assert!(j > 0.8 && c > 0.9, "{j} {c}");
        let z = shingles("struct Other { field: u32, more: String, again: bool }", 5, false);
        assert!(similarity(&a, &z).0 < 0.1);
        // Renamed identifiers: low raw, high normalised.
        let r = shingles("fn hash_of(x: &Item) -> String {\n let mut s = 0xcbf2_9ce4_8422_2325u64;\n for c in x.name.bytes() { s ^= c as u64; }\n}", 5, false);
        let ri = shingles("fn hash_of(x: &Item) -> String {\n let mut s = 0xcbf2_9ce4_8422_2325u64;\n for c in x.name.bytes() { s ^= c as u64; }\n}", 5, true);
        let ai = shingles("fn grant_id(g: &Grant) -> String {\n    let mut h = 0xcbf2_9ce4_8422_2325u64;\n    for b in g.channel.bytes() { h ^= b as u64; }\n}", 5, true);
        assert!(similarity(&a, &r).0 < 0.3);
        assert!(similarity(&ai, &ri).0 > 0.9);
        // MinHash tracks Jaccard.
        let big_a: Vec<u64> = (0..400).collect();
        let big_b: Vec<u64> = (200..600).collect();
        let e = minhash_est(&minhash(&big_a), &minhash(&big_b));
        assert!((e - 1.0 / 3.0).abs() < 0.15, "{e}");
        assert_eq!(minhash_est(&minhash(&big_a), &minhash(&big_a)), 1.0);
    }

    #[test]
    fn definitions() {
        let d = defs("a.rs", "pub fn grant_id(g: &Grant) -> String {\n    x\n}\nimpl A {\n    pub(crate) fn go(&self,\n        n: u32) -> u32 {\n}\npub struct Explanation {\npub const MAX_LEN: usize = 128;\n");
        let got: Vec<(&str, &str, &str)> = d.iter().map(|d| (d.name.as_str(), d.kind, d.sig.as_str())).collect();
        assert_eq!(
            got,
            [
                ("grant_id", "fn", "pub fn grant_id(g: &Grant) -> String"),
                ("go", "method", "pub(crate) fn go(&self, n: u32) -> u32"),
                ("Explanation", "type", "pub struct Explanation"),
                ("MAX_LEN", "const", "pub const MAX_LEN: usize"),
            ]
        );
        let d = defs("x.ts", "export function wait(ms: number): Promise<void> {\nexport interface Event {\nexport const LIMIT = 5;\n  async open(path: string): Promise<void> {\n  if (x) {\n");
        let names: Vec<(&str, &str)> = d.iter().map(|d| (d.name.as_str(), d.kind)).collect();
        assert_eq!(names, [("wait", "fn"), ("Event", "type"), ("LIMIT", "const"), ("open", "method")]);
        let d = defs("x.py", "def emit(self, kind):\n    pass\nclass Board:\nEVENT_KINDS = (\n    def inner(self):\n");
        let names: Vec<(&str, &str)> = d.iter().map(|d| (d.name.as_str(), d.kind)).collect();
        assert_eq!(names, [("emit", "fn"), ("Board", "type"), ("EVENT_KINDS", "const"), ("inner", "method")]);
        let d = defs("Cargo.toml", "[dependencies]\nregex = \"1\"\n  nested = 1\n");
        assert_eq!(d.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["dependencies", "regex"]);
        assert!(defs("x.md", "fn a() {}").is_empty());
    }

    /// Two works editing the same existing line look alike for what the base had; less the base, they don't, while
    /// new code both wrote still does.
    #[test]
    fn units_less_the_base() {
        let base = "let g = Ground { o, board, stig_rt, source: String::new(), source_key: String::new(), tasks: HashMap::new(), out: Box::new(out) };\n";
        let a = "let g = Ground { o, board, stig_rt, source: String::new(), source_key: String::new(), tasks: HashMap::new(), scope: Default::default(), out: Box::new(out) };\n";
        let b = "let g = Ground { o, board, stig_rt, source: String::new(), source_key: String::new(), tasks: HashMap::new(), deps: Default::default(), out: Box::new(out) };\n";
        let new = "pub fn grant_id(g: &Grant) -> String {\n    let mut h: u64 = 0xcbf2_9ce4_8422_2325;\n    for b in g.channel.bytes() {\n        h ^= b as u64;\n    }\n    format!(\"{h:016x}\")\n}\n";
        let work = |key: &str| Work {
            key: key.into(),
            label: key.into(),
            workspace: None,
            sessions: BTreeSet::new(),
            start: 0,
            end: 10,
            status: "open".into(),
            base: Some("b".into()),
            landed: None,
            rejected: 0,
            conflict_paths: HashSet::new(),
            span_from_calls: false,
        };
        let hunk = |work: usize, path: &str, text: &str| Hunk { access: 0, work, ts: 1, path: path.into(), old: Some((5, 5)), text: text.into() };
        let s = Store { name: "t".into(), works: vec![work("a"), work("b")], hunks: vec![hunk(0, "l.rs", a), hunk(1, "l.rs", b), hunk(0, "n.rs", new), hunk(1, "n.rs", new)], told: vec![], skipped: (0, 0, 0, 0), textless: vec![] };
        for subtract in [false, true] {
            let o = Opts { subtract_base: subtract, min_shingles: 3, ..Opts::default() };
            let us = units(&s, &o, &mut |_, p| (p == "l.rs").then(|| base.to_string()));
            let (j, _) = similarity(&us[0].sh, &us[2].sh);
            assert_eq!((us[0].path.as_str(), us[2].path.as_str()), ("l.rs", "l.rs"));
            // What stays is the new tokens around both insertions ("…: Default::default(), out").
            assert!(if subtract { j < 0.5 } else { j > 0.7 }, "{subtract} {j}");
            assert_eq!(similarity(&us[1].sh, &us[3].sh).0, 1.0);
        }
    }

    /// A small store: two works open at the same time define the same function in the same file with the same code,
    /// one is told by a `ww`; a third work, later, does the same and is not a pair.
    #[test]
    fn detects_on_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.db");
        let c = Connection::open(&db).unwrap();
        let code = "pub fn grant_id(g: &Grant) -> String {\n    let mut h: u64 = 0xcbf2_9ce4_8422_2325;\n    for b in g.channel.bytes() {\n        h ^= b as u64;\n        h = h.wrapping_mul(0x0000_0100_0000_01b3);\n    }\n    format!(\"{h:016x}\")\n}\n";
        let other = code.replace("grant_id", "grant_key").replace("h ^= b as u64;", "h ^= u64::from(b);");
        c.execute_batch(
            "CREATE TABLE workspace (id TEXT, name TEXT, branch TEXT);
             CREATE TABLE session (id TEXT, workspace_id TEXT, base_commit TEXT);
             CREATE TABLE txn (id INTEGER, branch TEXT, status TEXT, began_at INTEGER, ended_at INTEGER, workspace_id TEXT, base_commit TEXT);
             CREATE TABLE commit_rec (id INTEGER, txn_id INTEGER, result TEXT, target_tip TEXT, candidate TEXT);
             CREATE TABLE txn_event (id INTEGER, txn_id INTEGER, kind TEXT, ts INTEGER, detail_json TEXT);
             CREATE TABLE call (id INTEGER, session_id TEXT, txn_id INTEGER, ts_pre INTEGER, tool_name TEXT, input_json TEXT);
             CREATE TABLE resource (id INTEGER, kind TEXT, path TEXT);
             CREATE TABLE access (id INTEGER, call_id INTEGER, resource_id INTEGER, mode TEXT, old_start INTEGER, old_end INTEGER, detail_json TEXT);
             CREATE TABLE notification (recipient_session TEXT, recipient_txn INTEGER, source_session TEXT, source_txn INTEGER, kind TEXT, path TEXT, created_at INTEGER);
             INSERT INTO workspace VALUES ('w1', 'serve', 'b1'), ('w2', 'align', 'b2'), ('w3', 'late', 'b3');
             INSERT INTO session VALUES ('s1', 'w1', NULL), ('s2', 'w2', NULL), ('s3', 'w3', NULL);
             INSERT INTO txn VALUES (1, 'b1', 'committed', 0, 100, 'w1', NULL), (2, 'b2', 'aborted', 10, 90, 'w2', NULL), (3, 'b3', 'committed', 200, 300, 'w3', NULL);
             INSERT INTO txn_event VALUES (1, 2, 'state', 50, '{\"fits\":{\"clean\":false,\"units\":[{\"path\":\"src/access.rs\"}]}}');
             INSERT INTO call VALUES (1, 's1', 1, 20, 'Bash', '{}'), (2, 's2/sub', 2, 30, 'Bash', '{}'), (3, 's3', 3, 250, 'Bash', '{}'), (5, 's1', 1, 41, 'Bash', '{}');
             INSERT INTO resource VALUES (1, 'file', 'src/access.rs'), (2, 'file', 'src/other.rs'), (3, 'file', 'Cargo.lock');
             INSERT INTO access VALUES (4, 4, 2, 'write', NULL, NULL, '{}'), (6, 5, 1, 'read', 1, 1, '{}');
             INSERT INTO notification VALUES ('s2', 2, 's1', 1, 'ww', 'src/access.rs', 25);"
        )
        .unwrap();
        c.execute("INSERT INTO call VALUES (4, 's2', 2, 40, 'Write', ?1)", [serde_json::json!({"content": other}).to_string()]).unwrap();
        let text = |t: &str| serde_json::json!({"text": t}).to_string();
        for (id, call, res, old, t) in [(1, 1, 1, 70, text(code)), (2, 2, 1, 72, text(code)), (3, 3, 1, 70, text(code)), (5, 5, 3, 1, text("x = 1\ny = 2"))] {
            c.execute("INSERT INTO access VALUES (?1, ?2, ?3, 'write', ?4, ?4, ?5)", rusqlite::params![id, call, res, old, t]).unwrap();
        }
        drop(c);
        let s = Store::load("t", &db).unwrap();
        assert_eq!(s.works.len(), 3);
        assert_eq!(s.hunks.len(), 4);
        assert_eq!(s.skipped, (0, 1, 0, 0));
        assert!(s.overlapping(0, 1) && !s.overlapping(0, 2));
        let (f, cost) = analyse(&s, None, &Opts::default());
        assert_eq!(cost.work_pairs, 1);
        let sym: Vec<&Finding> = f.iter().filter(|f| f.detector == "symbol").collect();
        assert_eq!(sym.len(), 1);
        assert_eq!((sym[0].what.as_str(), sym[0].flag, sym[0].same_file), ("fn grant_id", true, true));
        assert_eq!(sym[0].labels, ["serve", "align"]);
        let ctx = &sym[0].ctx;
        assert_eq!((ctx.told, ctx.told_ww, ctx.told_path, ctx.told_before, ctx.aborted, ctx.conflict), (1, 1, 1, true, true, true));
        assert!(ctx.mattered());
        let ident: Vec<&Finding> = f.iter().filter(|f| f.detector == "identical").collect();
        assert_eq!(ident.len(), 1);
        assert!(ident[0].flag);
        // The same file (identical), and the renamed copy in another file (similar, high normalised).
        let sim: Vec<&Finding> = f.iter().filter(|f| f.detector == "similar").collect();
        assert_eq!(sim.len(), 2, "{sim:?}");
        let same = sim.iter().find(|f| f.same_file).unwrap();
        assert_eq!(same.jaccard, 1.0);
        let other = sim.iter().find(|f| !f.same_file).unwrap();
        assert!(other.jaccard < 0.7 && other.jaccard_i >= 0.7 && other.containment > 0.75, "{other:?}");
    }
}
