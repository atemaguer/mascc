//! Duplicate work between open works (spec/findings.md `duplicate`): two agents writing the same new thing at the same
//! time, so that one of them could use the other's. The detectors are those a measurement on recorded stores
//! supports:
//!
//! 1. **the same new name**: both works define a function, method, type, constant or key of the same name, in the same
//!    language, with the same signature head, that neither work's starting code defines (anywhere in the repository at
//!    either base), outside tests. One finding per pair of works, whatever the number of names.
//! 2. **new shared lines**: at least [`MIN_SHARED_LINES`] lines of [`MIN_LINE_CHARS`]+ characters that both works
//!    added and that neither base has anywhere.
//! 3. **identical edits in the same place**: a sentence added to the pair's `ww` ([`identical_to`]), not a finding.
//!
//! The false positives the measurement found are kept out by these rules: methods of the same name in the layers of
//! one API differ in signature; SDKs of one spec in other languages differ in language; a template copied from main is
//! in a base; a name or line that [`COMMON_WORKS`] open works or more write is common, not a duplicate.
//!
//! Cost: each work's index (its definitions and the hashes of its lines) is cached in the store's `meta` table
//! (`dup:<txn id>`) and brought up to date with the writes recorded since (by access id); a write is compared only when
//! it added a definition or a line another open work has. Git is asked (`git grep` at each base) only for a candidate,
//! and its answers are cached per base commit (`dup:base:<commit>`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use mascc_stig_core::{NewNotification, Policy};
use mascc_stig_store::rusqlite::{params, OptionalExtension};
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::live::{agent_name, clip, my_name, open_works, OpenPeer, Who};
use crate::util::{rows, stringify};

/// Least characters of a compared line (normalised).
pub const MIN_LINE_CHARS: usize = 10;
/// Least new lines both works added for a finding.
pub const MIN_SHARED_LINES: usize = 10;
/// A name or a line that this many open works or more write is common, not a duplicate.
pub const COMMON_WORKS: usize = 4;
/// Least characters of a name.
pub const MIN_NAME: usize = 3;
/// Least significant lines (of [`MIN_LINE_CHARS`]+ characters) of an identical edit.
pub const IDENTICAL_MIN_LINES: usize = 2;
/// Two edits' old ranges within this many lines are in the same place.
pub const NEAR: i64 = 40;
/// Most lines asked of git per base in one go.
const MAX_GREP: usize = 200;

// ---------------------------------------------------------------------------------------------------------------
// Lines and definitions

/// A line as compared: whitespace collapsed, trimmed; `None` for a blank line or one of punctuation only (`}`, `);`).
pub fn norm_line(l: &str) -> Option<String> {
    let t = l.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().any(|c| c.is_alphanumeric()) {
        Some(t)
    } else {
        None
    }
}

/// A stable 64-bit hash of a normalised line (FNV-1a): the same in every process and build.
pub fn line_hash(l: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in l.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// A name a change defines.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Def {
    pub name: String,
    /// `fn`, `method`, `type`, `const`, `key`.
    pub kind: &'static str,
    /// The definition's head, whitespace collapsed (to `{`, `=` or the end of the signature).
    pub sig: String,
    /// A test: a function under a test attribute (`#[test]`, `#[tokio::test]`), or named `test_…`.
    pub test: bool,
}

struct Rule {
    re: Regex,
    kind: &'static str,
    /// The capture group of the name.
    group: usize,
}

fn rules(path: &str) -> &'static [Rule] {
    static RS: OnceLock<Vec<Rule>> = OnceLock::new();
    static TS: OnceLock<Vec<Rule>> = OnceLock::new();
    static PY: OnceLock<Vec<Rule>> = OnceLock::new();
    static GO: OnceLock<Vec<Rule>> = OnceLock::new();
    static TOML: OnceLock<Vec<Rule>> = OnceLock::new();
    static JSON: OnceLock<Vec<Rule>> = OnceLock::new();
    static PROTO: OnceLock<Vec<Rule>> = OnceLock::new();
    let r = |re: &str, kind, group| Rule { re: Regex::new(re).expect("a valid pattern"), kind, group };
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "rs" => RS.get_or_init(|| {
            vec![
                r(r#"^(\s*)(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const|extern\s+"[^"]*")\s+)*fn\s+([A-Za-z_]\w*)"#, "fn", 2),
                r(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait|union|type)\s+([A-Za-z_]\w*)", "type", 1),
                r(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const|static)\s+(?:mut\s+)?([A-Za-z_]\w*)\s*:", "const", 1),
                r(r"^\s*macro_rules!\s*([A-Za-z_]\w*)", "fn", 1),
            ]
        }),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" => TS.get_or_init(|| {
            vec![
                r(r"^(\s*)(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s*\*?\s*([A-Za-z_$][\w$]*)", "fn", 2),
                r(r"^\s*(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:class|interface|enum|type)\s+([A-Za-z_$][\w$]*)", "type", 1),
                r(r"^(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][\w$]*)\s*[:=]", "const", 1),
                r(r"^\s+(?:(?:public|private|protected|static|async|readonly|override|get|set)\s+)*([A-Za-z_$][\w$]*)\s*(?:<[^>]*>)?\s*\([^;]*\)\s*(?::[^=;]*)?\{\s*$", "method", 1),
            ]
        }),
        "py" => PY.get_or_init(|| {
            vec![
                r(r"^(\s*)(?:async\s+)?def\s+([A-Za-z_]\w*)", "fn", 2),
                r(r"^\s*class\s+([A-Za-z_]\w*)", "type", 1),
                r(r"^([A-Z_][A-Z0-9_]*)\s*(?::[^=]*)?=", "const", 1),
            ]
        }),
        "go" => GO.get_or_init(|| {
            vec![
                r(r"^func\s+(\([^)]*\)\s*)?([A-Za-z_]\w*)", "fn", 2),
                r(r"^(?:type\s+)?([A-Za-z_]\w*)\s+(?:struct|interface)\s*\{", "type", 1),
                r(r"^(?:const|var)\s+([A-Za-z_]\w*)\s", "const", 1),
            ]
        }),
        "toml" => TOML.get_or_init(|| vec![r(r"^\[\[?\s*([^\]]+?)\s*\]\]?\s*$", "key", 1), r(r#"^("?[A-Za-z0-9_.\-]+"?)\s*="#, "key", 1)]),
        "json" | "yaml" | "yml" => JSON.get_or_init(|| vec![r(r#"^\s{0,2}"?([A-Za-z_][\w.\-]*)"?\s*:"#, "key", 1)]),
        "proto" => PROTO.get_or_init(|| vec![r(r"^\s*(?:message|service|enum)\s+([A-Za-z_]\w*)", "type", 1), r(r"^\s*rpc\s+([A-Za-z_]\w*)", "method", 1)]),
        _ => &[],
    }
}

const NOT_METHODS: &[&str] = &["if", "for", "while", "switch", "catch", "function", "return", "constructor", "super", "else"];

/// The attribute lines just above a definition mark it a test.
fn under_test_attribute(lines: &[&str], i: usize) -> bool {
    lines[..i].iter().rev().take(4).map(|l| l.trim()).take_while(|l| l.starts_with("#[") || l.starts_with('@') || l.starts_with("///") || l.is_empty()).any(|l| {
        l.starts_with("#[") && (l.contains("test]") || l.contains("::test") || l.contains("test(")) || l.starts_with("@pytest") || l.starts_with("@Test")
    })
}

/// The names an added text defines, with their signatures. A Rust, TypeScript or Python function that is indented is a
/// method.
pub fn defs(path: &str, text: &str) -> Vec<Def> {
    let rs = rules(path);
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        for r in rs {
            let Some(c) = r.re.captures(l) else { continue };
            let name = c[r.group].trim_matches('"').to_string();
            if r.kind == "method" && NOT_METHODS.contains(&name.as_str()) {
                continue;
            }
            let kind = if r.kind == "fn" && r.group == 2 && c.get(1).is_some_and(|m| !m.as_str().is_empty() && !m.as_str().starts_with('(')) { "method" } else { r.kind };
            let mut sig = String::new();
            for l in &lines[i..lines.len().min(i + 8)] {
                sig.push_str(l.trim());
                sig.push(' ');
                if kind == "key" || kind == "const" || l.contains('{') || l.trim_end().ends_with(';') || l.trim_end().ends_with(':') && path.ends_with(".py") {
                    break;
                }
            }
            let mut sig = sig.split_whitespace().collect::<Vec<_>>().join(" ");
            if kind != "key" {
                if let Some(p) = sig.find(" {").or_else(|| if kind == "const" { sig.find(" =") } else { None }) {
                    sig.truncate(p);
                }
            }
            let sig: String = sig.trim_end_matches(['{', ' ']).chars().take(200).collect();
            let test = matches!(kind, "fn" | "method") && (name.starts_with("test_") || under_test_attribute(&lines, i));
            out.push(Def { name, kind, sig, test });
            break;
        }
    }
    out
}

/// Names too common to mean duplication when two works define them (trait methods, entry points, manifest keys).
pub const GENERIC: &[&str] = &[
    "new", "default", "fmt", "from", "into", "try_from", "drop", "clone", "eq", "ne", "hash", "cmp", "partial_cmp", "deref", "deref_mut", "as_ref", "next", "main",
    "tests", "test", "run", "build", "len", "is_empty", "from_str", "to_string", "serialize", "deserialize", "index", "setup", "init", "__init__", "constructor",
    "render", "get", "set", "name", "version", "edition", "description", "license", "dependencies", "dev-dependencies", "package", "workspace", "path", "type",
    "id", "scripts", "features", "publish", "error", "source", "kind", "value", "data", "args", "help", "parse", "handle", "Error", "Result", "Config", "Options",
];

/// The tools whose writes are generated, or copied from elsewhere, not written by the agent.
pub const TOOL_WRITERS: &[&str] = &["git", "cargo", "pnpm", "npm", "npx", "yarn", "uv", "pip", "rustfmt", "prettier", "make", "go", "supertag", "mascc", "cp", "mv", "rm", "touch"];

/// A lock file, a snapshot, or generated code (protobuf output): written by tools, not by the agent.
pub fn lock_file(path: &str) -> bool {
    let f = path.rsplit('/').next().unwrap_or(path);
    f.ends_with(".lock") || f == "package-lock.json" || f == "pnpm-lock.yaml" || f == "go.sum" || f.ends_with(".snap") || path.contains("/gen/") || f.contains("_pb2") || f.contains(".pb.")
}

/// A package manifest (`Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod` …): two works adding the same
/// dependency or section to theirs is configuration, not duplicated work (a new crate's manifest is a template).
pub fn manifest(path: &str) -> bool {
    let f = path.rsplit('/').next().unwrap_or(path);
    matches!(f, "Cargo.toml" | "package.json" | "pyproject.toml" | "setup.cfg" | "go.mod" | "deno.json" | "composer.json" | "Gemfile" | "requirements.txt")
        || f.starts_with("tsconfig") && f.ends_with(".json")
}

/// A test file: under a `tests`, `test` or `__tests__` directory, or named as tests are (`test_x.py`, `x_test.go`,
/// `x.test.ts`, `x.spec.ts`, `conftest.py`).
pub fn test_path(path: &str) -> bool {
    let p = path.trim_start_matches("./");
    let f = p.rsplit('/').next().unwrap_or(p);
    let dirs = &p[..p.len() - f.len()];
    dirs.split('/').any(|d| matches!(d, "tests" | "test" | "__tests__" | "testdata" | "fixtures"))
        || f.starts_with("test_")
        || f == "conftest.py"
        || f.contains("_test.")
        || f.contains(".test.")
        || f.contains(".spec.")
        || f.contains("_spec.")
}

/// The language of a path, by extension (TypeScript and JavaScript together).
pub fn lang(path: &str) -> &str {
    match path.rsplit('.').next().unwrap_or("") {
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" => "ts",
        "yml" => "yaml",
        e => e,
    }
}

/// Two kinds of definition that can be the same thing (a function and a method are).
fn compatible(a: &str, b: &str) -> bool {
    a == b || matches!(a, "fn" | "method") && matches!(b, "fn" | "method")
}

// ---------------------------------------------------------------------------------------------------------------
// A work's index

/// A definition and the file that has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub def: Def,
    pub path: String,
}

/// What a work added, as the detectors compare it: its definitions, and the hashes of its lines (normalised, of
/// [`MIN_LINE_CHARS`]+ characters) per file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Index {
    /// The last write access indexed.
    pub upto: i64,
    pub defs: Vec<Placed>,
    pub lines: BTreeMap<String, BTreeSet<u64>>,
}

/// What one update added to an index.
#[derive(Clone, Debug, Default)]
pub struct Fresh {
    pub names: BTreeSet<String>,
    pub lines: HashSet<u64>,
}

impl Fresh {
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.lines.is_empty()
    }
}

impl Index {
    /// Add a text written to `path`.
    pub fn add(&mut self, path: &str, text: &str, fresh: &mut Fresh) {
        if lock_file(path) {
            return;
        }
        let test = test_path(path);
        for mut d in defs(path, text).into_iter().filter(|_| !manifest(path)) {
            d.test |= test;
            if !self.defs.iter().any(|p| p.path == path && p.def == d) {
                fresh.names.insert(d.name.clone());
                self.defs.push(Placed { def: d, path: path.to_string() });
            }
        }
        let set = self.lines.entry(path.to_string()).or_default();
        for l in text.lines().filter_map(norm_line).filter(|l| l.len() >= MIN_LINE_CHARS) {
            let h = line_hash(&l);
            if set.insert(h) {
                fresh.lines.insert(h);
            }
        }
    }

    pub fn names(&self) -> HashSet<&str> {
        self.defs.iter().map(|p| p.def.name.as_str()).collect()
    }

    pub fn all_lines(&self) -> HashSet<u64> {
        self.lines.values().flatten().copied().collect()
    }

    /// Does an update of another work touch this one (a name or a line of it)?
    pub fn touched_by(&self, f: &Fresh) -> bool {
        self.defs.iter().any(|p| f.names.contains(&p.def.name)) || self.lines.values().any(|s| s.iter().any(|h| f.lines.contains(h)))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "upto": self.upto,
            "defs": self.defs.iter().map(|p| json!([p.def.name, p.def.kind, p.def.sig, p.path, p.def.test])).collect::<Vec<_>>(),
            "lines": self.lines.iter().map(|(p, s)| (p.clone(), json!(s.iter().collect::<Vec<_>>()))).collect::<Map<String, Value>>(),
        })
    }

    pub fn from_json(v: &Value) -> Option<Index> {
        let kind = |k: &str| -> &'static str {
            match k {
                "fn" => "fn",
                "method" => "method",
                "type" => "type",
                "const" => "const",
                _ => "key",
            }
        };
        let defs = v.get("defs")?.as_array()?.iter().filter_map(|d| {
            let a = d.as_array()?;
            Some(Placed {
                def: Def { name: a.first()?.as_str()?.to_string(), kind: kind(a.get(1)?.as_str()?), sig: a.get(2)?.as_str()?.to_string(), test: a.get(4).and_then(Value::as_bool).unwrap_or(false) },
                path: a.get(3)?.as_str()?.to_string(),
            })
        });
        let lines = v.get("lines")?.as_object()?.iter().map(|(p, s)| (p.clone(), s.as_array().into_iter().flatten().filter_map(Value::as_u64).collect())).collect();
        Some(Index { upto: v.get("upto").and_then(Value::as_i64).unwrap_or(0), defs: defs.collect(), lines })
    }
}

/// How many works of `all` define each name and add each line.
pub fn counts<'a>(all: impl IntoIterator<Item = &'a Index>) -> (HashMap<String, usize>, HashMap<u64, usize>) {
    let (mut names, mut lines): (HashMap<String, usize>, HashMap<u64, usize>) = Default::default();
    for ix in all {
        for n in ix.names() {
            *names.entry(n.to_string()).or_default() += 1;
        }
        for h in ix.all_lines() {
            *lines.entry(h).or_default() += 1;
        }
    }
    (names, lines)
}

/// Detector 1, before the base check: the definitions of the same name in both works, same language, signatures
/// equal, neither a test, the name not generic, short or common. One pair per name (in the same file when there is
/// one).
pub fn same_names(a: &Index, b: &Index, common: &dyn Fn(&str) -> bool) -> Vec<(Placed, Placed)> {
    let mut out: BTreeMap<String, (Placed, Placed)> = BTreeMap::new();
    for x in a.defs.iter().filter(|p| !p.def.test) {
        let n = x.def.name.as_str();
        if n.len() < MIN_NAME || GENERIC.contains(&n) || common(n) {
            continue;
        }
        for y in b.defs.iter().filter(|p| !p.def.test && p.def.name == n) {
            if lang(&x.path) != lang(&y.path) || !compatible(x.def.kind, y.def.kind) || x.def.sig != y.def.sig {
                continue;
            }
            let better = match out.get(n) {
                None => true,
                Some((p, q)) => p.path != q.path && x.path == y.path,
            };
            if better {
                out.insert(n.to_string(), (x.clone(), y.clone()));
            }
        }
    }
    out.into_values().collect()
}

/// Detector 2, before the base check: the lines both works added (each side's file), not common.
pub fn shared_lines(a: &Index, b: &Index, common: &dyn Fn(u64) -> bool) -> Vec<(u64, String, String)> {
    let theirs: HashMap<u64, &str> = b.lines.iter().flat_map(|(p, s)| s.iter().map(move |h| (*h, p.as_str()))).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (p, s) in &a.lines {
        for h in s {
            if let Some(q) = theirs.get(h) {
                if !common(*h) && seen.insert(*h) {
                    out.push((*h, p.clone(), q.to_string()));
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// From the store

/// A write of a work, with the text it added.
struct Written {
    access_id: i64,
    path: String,
    text: String,
}

/// The text a write added: what the store recorded (`detail.text`), else the tool's input (the Write tool's content,
/// the Edit tool's `new_string`, without a cut last line), else the lines it wrote as the file has them now. None for a
/// deletion, a write made by a tool (git, cargo …) or one with nothing to read.
fn added_text(detail: &Value, tool: Option<&str>, input: Option<&str>, file: impl FnOnce() -> Option<String>) -> Option<String> {
    if detail.get("deleted").is_some() || detail.get("cmd").and_then(Value::as_str).is_some_and(|c| TOOL_WRITERS.contains(&c)) {
        return None;
    }
    if let Some(t) = detail.get("text").and_then(Value::as_str) {
        return Some(t.to_string());
    }
    let input: Value = input.and_then(|i| serde_json::from_str(i).ok()).unwrap_or(Value::Null);
    let from_input = match tool {
        Some("Write") => input.get("content").and_then(Value::as_str),
        Some("Edit") => input.get("new_string").and_then(Value::as_str),
        _ => None,
    };
    if let Some(t) = from_input {
        // Inputs are stored cut (`…[+N chars]`): leave the cut line out.
        return Some(match t.find("…[+") {
            Some(i) => t[..t[..i].rfind('\n').unwrap_or(0)].to_string(),
            None => t.to_string(),
        });
    }
    file()
}

/// Lines `a..=b` (1-based) of a file, when there are at most 2000 of them.
fn file_lines(abs: &std::path::Path, a: Option<i64>, b: Option<i64>) -> Option<String> {
    let (a, b) = (a?, b?);
    if a < 1 || b < a || b - a > 2000 {
        return None;
    }
    let t = crate::util::read_text(abs)?.text;
    Some(t.split('\n').skip(a as usize - 1).take((b - a + 1) as usize).collect::<Vec<_>>().join("\n"))
}

/// A work's writes after access `after`, in its own workspace, with their texts.
fn writes_since(db: &SqliteStore, txn_id: i64, locator: &str, after: i64) -> StoreResult<Vec<Written>> {
    let list = rows(
        db,
        "SELECT a.id, r.path, a.detail_json, c.tool_name, c.input_json, a.line_start, a.line_end
           FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id JOIN txn t ON t.id = c.txn_id
          WHERE c.txn_id = ? AND a.id > ? AND a.mode = 'write' AND r.kind = 'file' AND r.scope = 'repo'
            AND (a.workspace_id IS NULL OR a.workspace_id = t.workspace_id)
          ORDER BY a.id",
        params![txn_id, after],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
            ))
        },
    )?;
    Ok(list
        .into_iter()
        .map(|(access_id, path, d, tool, input, ls, le)| {
            let d: Value = d.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null);
            let abs = std::path::Path::new(locator).join(&path);
            let text = added_text(&d, tool.as_deref(), input.as_deref(), || file_lines(&abs, ls, le)).unwrap_or_default();
            Written { access_id, path, text }
        })
        .collect())
}

fn index_key(txn_id: i64) -> String {
    format!("dup:{txn_id}")
}

/// A work's index, brought up to date with its writes since, and what that added. Saved when it changed.
fn update(db: &SqliteStore, txn_id: i64, locator: &str) -> StoreResult<(Index, Fresh)> {
    let key = index_key(txn_id);
    let mut ix = db.get_meta(&key)?.and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| Index::from_json(&v)).unwrap_or_default();
    let mut fresh = Fresh::default();
    let new = writes_since(db, txn_id, locator, ix.upto)?;
    if new.is_empty() {
        return Ok((ix, fresh));
    }
    for w in new {
        ix.upto = ix.upto.max(w.access_id);
        ix.add(&w.path, &w.text, &mut fresh);
    }
    db.set_meta(&key, Some(&stringify(&ix.to_json())))?;
    Ok((ix, fresh))
}

/// The texts of a work's lines with these hashes (from its writes).
fn line_texts(db: &SqliteStore, txn_id: i64, locator: &str, wanted: &HashSet<u64>) -> StoreResult<HashMap<u64, String>> {
    let mut out = HashMap::new();
    for w in writes_since(db, txn_id, locator, 0)? {
        for l in w.text.lines().filter_map(norm_line) {
            let h = line_hash(&l);
            if wanted.contains(&h) {
                out.entry(h).or_insert(l);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------------
// The bases (git)

fn base_key(commit: &str) -> String {
    format!("dup:base:{commit}")
}

/// What is known of a base commit: names (`<lang>:<name>`) and line hashes, each found in it or not.
fn base_cache(db: &SqliteStore, commit: &str) -> StoreResult<Map<String, Value>> {
    let v = db.get_meta(&base_key(commit))?.and_then(|s| serde_json::from_str::<Value>(&s).ok());
    Ok(match v {
        Some(Value::Object(m)) => m,
        _ => {
            let mut m = Map::new();
            m.insert("names".into(), json!({}));
            m.insert("lines".into(), json!({}));
            m
        }
    })
}

/// `git grep` at a commit, in the workspace `cwd`: Some(stdout) (empty when nothing matched), None when git failed.
fn grep(cwd: &str, args: &[String], commit: &str) -> Option<String> {
    let mut a: Vec<String> = vec!["grep".into(), "-I".into()];
    a.extend(args.iter().cloned());
    a.push(commit.into());
    a.push("--".into());
    match mascc_stig_git::git::git(cwd, &a) {
        Ok(s) => Some(s),
        Err(e) if e.code == Some(1) => Some(String::new()),
        Err(_) => None,
    }
}

/// Which of the names (language, name) the repository defines anywhere at `commit` (`git grep -w` in the workspace
/// `cwd`, each matching line read as a definition); None when git can't answer.
pub fn defined_at(cwd: &str, commit: &str, wanted: &[(String, String)]) -> Option<HashSet<(String, String)>> {
    let names: BTreeSet<&str> = wanted.iter().map(|(_, n)| n.as_str()).collect();
    if names.is_empty() {
        return Some(HashSet::new());
    }
    let mut args: Vec<String> = vec!["-n".into(), "--full-name".into(), "-w".into(), "-F".into()];
    for n in &names {
        args.push("-e".into());
        args.push(n.to_string());
    }
    let out = grep(cwd, &args, commit)?;
    let mut f = HashSet::new();
    let prefix = format!("{commit}:");
    for line in out.lines() {
        let rest = line.strip_prefix(&prefix).unwrap_or(line);
        let mut parts = rest.splitn(3, ':');
        let (Some(path), Some(_), Some(text)) = (parts.next(), parts.next(), parts.next()) else { continue };
        for d in defs(path, text) {
            let k = (lang(path).to_string(), d.name);
            if wanted.contains(&k) {
                f.insert(k);
            }
        }
    }
    Some(f)
}

/// Which of the (normalised) lines are somewhere in the repository at `commit` (`git grep -F`); None when git can't
/// answer.
pub fn present_at(cwd: &str, commit: &str, lines: &[&str]) -> Option<HashSet<String>> {
    if lines.is_empty() {
        return Some(HashSet::new());
    }
    let mut args: Vec<String> = vec!["-h".into(), "-o".into(), "-F".into()];
    for l in lines {
        args.push("-e".into());
        args.push(l.to_string());
    }
    Some(grep(cwd, &args, commit)?.lines().map(str::to_string).collect())
}

/// Which of the names (language, name) a base defines anywhere in the repository. Unknown answers are asked of git
/// once and cached; when git can't answer, the name counts as defined (no finding without the check).
fn names_in_base(db: &SqliteStore, cwd: &str, commit: &str, wanted: &[(String, String)]) -> StoreResult<HashSet<(String, String)>> {
    let mut cache = base_cache(db, commit)?;
    let key = |l: &str, n: &str| format!("{l}:{n}");
    let known = |c: &Map<String, Value>, k: &str| c.get("names").and_then(|m| m.get(k)).and_then(Value::as_bool);
    let unknown: Vec<&(String, String)> = wanted.iter().filter(|(l, n)| known(&cache, &key(l, n)).is_none()).collect();
    if !unknown.is_empty() {
        let ask: Vec<(String, String)> = unknown.iter().map(|x| (*x).clone()).collect();
        let found = defined_at(cwd, commit, &ask).unwrap_or_else(|| ask.iter().cloned().collect());
        let m = cache.entry("names").or_insert_with(|| json!({}));
        if let Some(m) = m.as_object_mut() {
            for (l, n) in &unknown {
                m.insert(key(l, n), json!(found.contains(&(l.clone(), n.clone()))));
            }
        }
        db.set_meta(&base_key(commit), Some(&stringify(&Value::Object(cache.clone()))))?;
    }
    Ok(wanted.iter().filter(|(l, n)| known(&cache, &key(l, n)) == Some(true)).cloned().collect())
}

/// Which of the lines (hash, text) a base has anywhere in the repository (`git grep -F`, cached per base; when git
/// can't answer, a line counts as there).
fn lines_in_base(db: &SqliteStore, cwd: &str, commit: &str, wanted: &[(u64, String)]) -> StoreResult<HashSet<u64>> {
    let mut cache = base_cache(db, commit)?;
    let known = |c: &Map<String, Value>, h: u64| c.get("lines").and_then(|m| m.get(h.to_string())).and_then(Value::as_bool);
    let unknown: Vec<&(u64, String)> = wanted.iter().filter(|(h, _)| known(&cache, *h).is_none()).take(MAX_GREP).collect();
    if !unknown.is_empty() {
        let ask: Vec<&str> = unknown.iter().map(|(_, l)| l.as_str()).collect();
        let found = present_at(cwd, commit, &ask).unwrap_or_else(|| ask.iter().map(|l| l.to_string()).collect());
        let m = cache.entry("lines").or_insert_with(|| json!({}));
        if let Some(m) = m.as_object_mut() {
            for (h, l) in &unknown {
                m.insert(h.to_string(), json!(found.contains(l)));
            }
        }
        db.set_meta(&base_key(commit), Some(&stringify(&Value::Object(cache.clone()))))?;
    }
    // Lines past the cap are not known yet: they count as there until a later write asks.
    Ok(wanted.iter().filter(|(h, _)| known(&cache, *h) != Some(false)).map(|(h, _)| *h).collect())
}

// ---------------------------------------------------------------------------------------------------------------
// The notices

/// One side of a pair of works.
struct Party<'a> {
    txn_id: i64,
    /// The top-level session told.
    root: &'a str,
    /// Who it is, as warnings name it.
    name: String,
    session_id: &'a str,
    call_id: Option<i64>,
    locator: &'a str,
}

/// Up to `n` names in backquotes: `` `a`, `b` and 3 more ``.
fn name_list(names: &[&str], n: usize) -> String {
    let q: Vec<String> = names.iter().take(n).map(|x| format!("`{x}`")).collect();
    match (names.len(), q.len()) {
        (1, _) => q[0].clone(),
        (len, shown) if len > shown => format!("{} and {} more", q.join(", "), len - shown),
        _ => format!("{} and {}", q[..q.len() - 1].join(", "), q[q.len() - 1]),
    }
}

fn files(paths: &BTreeSet<&str>) -> String {
    let v: Vec<&str> = paths.iter().copied().collect();
    if v.len() <= 3 {
        v.join(", ")
    } else {
        format!("{} and {} more files", v[..3].join(", "), v.len() - 3)
    }
}

/// Queue (or, while undelivered, update) the one finding of a detector for a pair, told to `to` about `from`. Once
/// delivered, the pair is not told of it again.
#[allow(clippy::too_many_arguments)]
fn tell(db: &SqliteStore, policy: &Policy, to: &Party, from: &Party, what: &str, severity: &str, path: &str, message: String, mut detail: Map<String, Value>, now: i64) -> StoreResult<()> {
    if !policy.warn.enabled {
        return Ok(());
    }
    detail.insert("duplicate".into(), json!(what));
    detail.insert("source_workspace".into(), json!(from.locator));
    let key = format!("dup:{what}:{}:{}", to.txn_id, from.txn_id);
    let existing: Option<(i64, Option<i64>)> = db
        .conn()
        .prepare_cached("SELECT id, delivered_at FROM notification WHERE dedupe_key = ?")?
        .query_row([&key], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let detail = stringify(&Value::Object(detail));
    match existing {
        Some((_, Some(_))) => Ok(()),
        Some((id, None)) => {
            db.conn().execute(
                "UPDATE notification SET severity = ?, path = ?, message = ?, detail_json = ?, source_call = COALESCE(?, source_call), created_at = ? WHERE id = ?",
                params![severity, path, message, detail, from.call_id, now, id],
            )?;
            Ok(())
        }
        None => {
            db.enqueue_notification(&NewNotification {
                recipient_session: to.root.to_string(),
                recipient_txn: Some(to.txn_id),
                source_session: Some(from.session_id.to_string()),
                source_txn: Some(from.txn_id),
                source_call: from.call_id,
                kind: "duplicate".into(),
                severity: severity.into(),
                path: Some(path.to_string()),
                message,
                detail_json: Some(detail),
                dedupe_key: key.clone(),
                coalesce_key: Some(key),
                created_at: now,
            })?;
            Ok(())
        }
    }
}

/// Has each side of the pair been told of this detector's finding already (delivered)?
fn told_both(db: &SqliteStore, what: &str, a: i64, b: i64) -> StoreResult<bool> {
    let n: i64 = db
        .one(
            "SELECT COUNT(*) FROM notification WHERE dedupe_key IN (?, ?) AND delivered_at IS NOT NULL",
            params![format!("dup:{what}:{a}:{b}"), format!("dup:{what}:{b}:{a}")],
        )?
        .unwrap_or(0);
    Ok(n >= 2)
}

const TODO: &str = "One of you can use the other's: agree with them who keeps it.";

/// The message about the same new names, to `to` (whose definitions are `mine`) about `from`.
fn names_message(pairs: &[(&Placed, &Placed)], from: &str) -> (String, String, bool) {
    let same_file = pairs.iter().any(|(m, t)| m.path == t.path);
    let path = pairs.iter().find(|(m, t)| m.path == t.path).or(pairs.first()).map(|(m, _)| m.path.clone()).unwrap_or_default();
    let names: Vec<&str> = pairs.iter().map(|(m, _)| m.def.name.as_str()).collect();
    let theirs: BTreeSet<&str> = pairs.iter().map(|(_, t)| t.path.as_str()).collect();
    let mine: BTreeSet<&str> = pairs.iter().map(|(m, _)| m.path.as_str()).collect();
    let where_ = if theirs == mine && theirs.len() == 1 { "in the same file".to_string() } else { format!("in {}", files(&theirs)) };
    let sig = if pairs.len() == 1 { "the same signature" } else { "the same signatures" };
    let message = format!("{path}: {from} also defines {} with {sig} in their uncommitted work, {where_}; neither of you started with it. {TODO}", name_list(&names, 5));
    (path, message, same_file)
}

/// After a call of mine that wrote: compare what it added with the other open works, and tell both sides of a pair
/// that duplicates (detectors 1 and 2). Runs inside the hook's store transaction; git only for candidates.
pub fn duplicate_notices(db: &SqliteStore, policy: &Policy, me: &Who, my_call_id: i64, now: i64) -> StoreResult<()> {
    let (Some(txn_id), Some(ws)) = (me.txn_id, me.workspace.as_ref()) else { return Ok(()) };
    let (mine, fresh) = update(db, txn_id, &ws.locator)?;
    if fresh.is_empty() {
        return Ok(());
    }
    let peers: Vec<OpenPeer> = open_works(db, me, true)?;
    if peers.is_empty() {
        return Ok(());
    }
    let mut theirs: Vec<(OpenPeer, Index)> = Vec::new();
    for p in peers {
        let (ix, _) = update(db, p.txn_id, &p.workspace.locator)?;
        theirs.push((p, ix));
    }
    let (name_works, line_works) = counts(std::iter::once(&mine).chain(theirs.iter().map(|(_, ix)| ix)));
    let common_name = |n: &str| name_works.get(n).copied().unwrap_or(0) >= COMMON_WORKS;
    let common_line = |h: u64| line_works.get(&h).copied().unwrap_or(0) >= COMMON_WORKS;
    let base_of = |t: i64| -> StoreResult<Option<String>> { Ok(db.get_txn(t)?.and_then(|t| t.base_commit)) };
    let my_base = base_of(txn_id)?;
    let me_party = Party { txn_id, root: &me.root, name: my_name(me), session_id: &me.session_id, call_id: Some(my_call_id), locator: &ws.locator };
    for (peer, ix) in &theirs {
        if !ix.touched_by(&fresh) {
            continue;
        }
        let their_base = base_of(peer.txn_id)?;
        let bases: Vec<&str> = [my_base.as_deref(), their_base.as_deref()].into_iter().flatten().collect::<BTreeSet<_>>().into_iter().collect();
        if bases.is_empty() {
            continue; // nothing to tell new code from the starting code
        }
        let last_call: Option<i64> = db.one(
            "SELECT c.id FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ? AND a.mode = 'write' ORDER BY a.id DESC LIMIT 1",
            [peer.txn_id],
        )?;
        let them = Party {
            txn_id: peer.txn_id,
            root: &peer.root,
            name: agent_name(peer.label.as_deref(), &peer.session_id, &peer.workspace.locator, peer.branch.as_deref()),
            session_id: &peer.session_id,
            call_id: last_call,
            locator: &peer.workspace.locator,
        };
        // 1. The same new names.
        let their_names = ix.names();
        if fresh.names.iter().any(|n| their_names.contains(n.as_str())) && !told_both(db, "names", txn_id, peer.txn_id)? {
            let mut pairs = same_names(&mine, ix, &common_name);
            if !pairs.is_empty() {
                let wanted: Vec<(String, String)> = pairs.iter().map(|(m, _)| (lang(&m.path).to_string(), m.def.name.clone())).collect::<BTreeSet<_>>().into_iter().collect();
                let mut there: HashSet<(String, String)> = HashSet::new();
                for b in &bases {
                    there.extend(names_in_base(db, &ws.locator, b, &wanted)?);
                }
                pairs.retain(|(m, _)| !there.contains(&(lang(&m.path).to_string(), m.def.name.clone())));
                let ignored = |p: &Placed, root: &str| mascc_stig_git::ignore::ignored(root, &p.path);
                pairs.retain(|(m, t)| !ignored(m, &ws.locator) && !ignored(t, &peer.workspace.locator));
            }
            if !pairs.is_empty() {
                for (to, from, flip) in [(&me_party, &them, false), (&them, &me_party, true)] {
                    let ps: Vec<(&Placed, &Placed)> = pairs.iter().map(|(m, t)| if flip { (t, m) } else { (m, t) }).collect();
                    let (path, message, same_file) = names_message(&ps, &from.name);
                    let mut d = Map::new();
                    d.insert("same_file".into(), json!(same_file));
                    d.insert("names".into(), json!(ps.iter().map(|(m, _)| m.def.name.clone()).collect::<Vec<_>>()));
                    d.insert("paths".into(), json!(ps.iter().map(|(m, _)| m.path.as_str()).collect::<BTreeSet<_>>()));
                    d.insert("their_paths".into(), json!(ps.iter().map(|(_, t)| t.path.as_str()).collect::<BTreeSet<_>>()));
                    d.insert("sigs".into(), json!(ps.iter().map(|(m, _)| m.def.sig.as_str()).collect::<Vec<_>>()));
                    tell(db, policy, to, from, "names", if same_file { "high" } else { "medium" }, &path, message, d, now)?;
                }
            }
        }
        // 2. New shared lines.
        if fresh.lines.iter().any(|h| ix.lines.values().any(|s| s.contains(h))) && !told_both(db, "lines", txn_id, peer.txn_id)? {
            let mut shared = shared_lines(&mine, ix, &common_line);
            if shared.len() >= MIN_SHARED_LINES {
                let hashes: HashSet<u64> = shared.iter().map(|(h, _, _)| *h).collect();
                let texts = line_texts(db, txn_id, &ws.locator, &hashes)?;
                let wanted: Vec<(u64, String)> = shared.iter().filter_map(|(h, _, _)| texts.get(h).map(|t| (*h, t.clone()))).collect();
                let mut there: HashSet<u64> = shared.iter().map(|(h, _, _)| *h).filter(|h| !texts.contains_key(h)).collect();
                for b in &bases {
                    there.extend(lines_in_base(db, &ws.locator, b, &wanted)?);
                }
                shared.retain(|(h, _, _)| !there.contains(h));
                if shared.len() >= MIN_SHARED_LINES {
                    let example = shared.iter().filter_map(|(h, _, _)| texts.get(h)).max_by_key(|t| t.len()).cloned().unwrap_or_default();
                    for (to, from, flip) in [(&me_party, &them, false), (&them, &me_party, true)] {
                        let (mine_p, theirs_p): (BTreeSet<&str>, BTreeSet<&str>) = if flip {
                            (shared.iter().map(|(_, _, q)| q.as_str()).collect(), shared.iter().map(|(_, p, _)| p.as_str()).collect())
                        } else {
                            (shared.iter().map(|(_, p, _)| p.as_str()).collect(), shared.iter().map(|(_, _, q)| q.as_str()).collect())
                        };
                        let path = mine_p.iter().next().copied().unwrap_or_default().to_string();
                        let where_ = if mine_p == theirs_p && mine_p.len() == 1 { "in the same file".to_string() } else { format!("in {}", files(&theirs_p)) };
                        let message = format!(
                            "{path}: {} added the same {} new lines as you in their uncommitted work, {where_} (such as `{}`); neither of you started with them. One of you can use the other's: agree with them who keeps them.",
                            from.name,
                            shared.len(),
                            clip(&example, 80)
                        );
                        let mut d = Map::new();
                        d.insert("same_file".into(), json!(false));
                        d.insert("lines".into(), json!(shared.len()));
                        d.insert("paths".into(), json!(mine_p));
                        d.insert("their_paths".into(), json!(theirs_p));
                        tell(db, policy, to, from, "lines", "medium", &path, message, d, now)?;
                    }
                }
            }
        }
    }
    // Indexes of works no longer open are of no use.
    db.conn().execute(
        "DELETE FROM meta WHERE key GLOB 'dup:[0-9]*' AND CAST(substr(key, 5) AS INTEGER) IN (SELECT id FROM txn WHERE status <> 'open')",
        [],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Identical edits (detector 3)

/// The significant lines of an added text, normalised; None when fewer than [`IDENTICAL_MIN_LINES`] are long enough.
pub fn edit_lines(text: &str) -> Option<Vec<String>> {
    let v: Vec<String> = text.lines().filter_map(norm_line).collect();
    (v.iter().filter(|l| l.len() >= MIN_LINE_CHARS).count() >= IDENTICAL_MIN_LINES).then_some(v)
}

/// The text one write access added (as [`added_text`] finds it, without reading files), and its old start line.
fn access_text(db: &SqliteStore, access_id: i64) -> StoreResult<Option<(String, Option<i64>)>> {
    type Row = (Option<String>, Option<String>, Option<String>, Option<i64>);
    let r: Option<Row> = db
        .conn()
        .prepare_cached("SELECT a.detail_json, c.tool_name, c.input_json, a.old_start FROM access a JOIN call c ON c.id = a.call_id WHERE a.id = ?")?
        .query_row([access_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    let Some((d, tool, input, old)) = r else { return Ok(None) };
    let d: Value = d.and_then(|d| serde_json::from_str(&d).ok()).unwrap_or(Value::Null);
    Ok(added_text(&d, tool.as_deref(), input.as_deref(), || None).map(|t| (t, old)))
}

/// Is my write (access `mine`) identical to one of theirs in the same place (the same significant added lines, old
/// ranges within [`NEAR`] lines when both are known)? Their write's lines then.
pub fn identical_to(db: &SqliteStore, mine: i64, theirs: &[(i64, Option<(i64, i64)>)]) -> StoreResult<Option<(i64, i64)>> {
    let Some((text, my_old)) = access_text(db, mine)? else { return Ok(None) };
    let Some(lines) = edit_lines(&text) else { return Ok(None) };
    for (id, range) in theirs {
        let Some((t, old)) = access_text(db, *id)? else { continue };
        let near = match (my_old, old) {
            (Some(a), Some(b)) => (a - b).abs() <= NEAR,
            _ => true,
        };
        if near && edit_lines(&t).as_ref() == Some(&lines) {
            let r: Option<(Option<i64>, Option<i64>)> = db.conn().prepare_cached("SELECT line_start, line_end FROM access WHERE id = ?")?.query_row([id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            return Ok(Some(match (r, range) {
                (Some((Some(a), Some(b))), _) => (a, b),
                (_, Some(r)) => *r,
                _ => (0, -1),
            }));
        }
    }
    Ok(None)
}

/// The sentence the `ww` gets for an identical edit: their lines as `L5-12` (or `their lines` when not known).
pub fn identical_sentence(their_lines: (i64, i64), to_writer: bool) -> String {
    let at = if their_lines.1 >= their_lines.0 && their_lines.0 > 0 { format!(" {}", crate::live::fmt_range(Some(their_lines))) } else { String::new() };
    if to_writer {
        format!(" Your new lines are identical to their lines{at}; one of you can drop them.")
    } else {
        format!(" Their new lines are identical to your lines{at}; one of you can drop them.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions() {
        let d = defs("a.rs", "pub fn grant_id(g: &Grant) -> String {\n    x\n}\nimpl A {\n    pub(crate) fn go(&self,\n        n: u32) -> u32 {\n}\npub struct Explanation {\npub const MAX_LEN: usize = 128;\n#[test]\nfn it_works() {\n");
        let got: Vec<(&str, &str, &str, bool)> = d.iter().map(|d| (d.name.as_str(), d.kind, d.sig.as_str(), d.test)).collect();
        assert_eq!(
            got,
            [
                ("grant_id", "fn", "pub fn grant_id(g: &Grant) -> String", false),
                ("go", "method", "pub(crate) fn go(&self, n: u32) -> u32", false),
                ("Explanation", "type", "pub struct Explanation", false),
                ("MAX_LEN", "const", "pub const MAX_LEN: usize", false),
                ("it_works", "fn", "fn it_works()", true),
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

    #[test]
    fn paths() {
        assert!(test_path("crates/x/tests/board.rs"));
        assert!(test_path("pkg/test_geo.py"));
        assert!(test_path("src/a.test.ts"));
        assert!(test_path("x/y_test.go"));
        assert!(!test_path("crates/x/src/access.rs"));
        assert!(!test_path("crates/conformance/src/lib.rs"));
        assert_eq!(lang("a.tsx"), lang("b.js"));
        assert_ne!(lang("a.rs"), lang("b.py"));
        assert!(manifest("crates/x/Cargo.toml") && manifest("sdk/ts/package.json") && !manifest("crates/x/src/lib.rs"));
    }

    fn ix(files: &[(&str, &str)]) -> Index {
        let mut i = Index::default();
        let mut f = Fresh::default();
        for (p, t) in files {
            i.add(p, t, &mut f);
        }
        i
    }

    #[test]
    fn same_names_need_the_same_language_signature_and_no_test() {
        let a = ix(&[("crates/b/src/access.rs", "pub fn grant_id(g: &Grant) -> String {\n}\npub fn claim_task(&self, id: &str) -> Result<Task> {\n}\n#[test]\nfn hops_are_inferred() {\n}\n")]);
        let b = ix(&[
            ("crates/b/src/access.rs", "pub fn grant_id(g: &Grant) -> String {\n}\n#[test]\nfn hops_are_inferred() {\n}\n"),
            ("crates/s/src/server.rs", "async fn claim_task(&self, req: Request<ClaimTask>) -> Result<Response<Task>, Status> {\n}\n"),
            ("sdk/py/board.py", "def grant_id(g):\n"),
        ]);
        let got = same_names(&a, &b, &|_| false);
        let names: Vec<(&str, &str, &str)> = got.iter().map(|(x, y)| (x.def.name.as_str(), x.path.as_str(), y.path.as_str())).collect();
        assert_eq!(names, [("grant_id", "crates/b/src/access.rs", "crates/b/src/access.rs")]);
        assert!(same_names(&a, &b, &|n| n == "grant_id").is_empty(), "common");
    }

    #[test]
    fn shared_lines_and_the_index_round_trip() {
        let body: String = (0..12).map(|i| format!("pub const KIND_{i}: &str = \"mascc.board.kind.{i}.v1\";\n")).collect();
        let a = ix(&[("crates/c/src/events.rs", &body)]);
        let b = ix(&[("crates/b/src/kinds.rs", &format!("{body}}}\n"))]);
        let s = shared_lines(&a, &b, &|_| false);
        assert_eq!(s.len(), 12);
        assert_eq!((s[0].1.as_str(), s[0].2.as_str()), ("crates/c/src/events.rs", "crates/b/src/kinds.rs"));
        let back = Index::from_json(&a.to_json()).unwrap();
        assert_eq!(back, a);
        let mut f = Fresh::default();
        let mut c = back.clone();
        c.add("crates/c/src/events.rs", &body, &mut f);
        assert!(f.is_empty(), "nothing new");
        assert!(b.touched_by(&Fresh { names: BTreeSet::new(), lines: a.all_lines() }));
    }

    #[test]
    fn added_text_prefers_the_record_and_drops_a_cut_line() {
        let d = json!({"text": "a\nb"});
        assert_eq!(added_text(&d, Some("Edit"), None, || None).as_deref(), Some("a\nb"));
        let input = json!({"content": "line one\nline two is cut…[+20 chars]"}).to_string();
        assert_eq!(added_text(&Value::Null, Some("Write"), Some(&input), || None).as_deref(), Some("line one"));
        assert_eq!(added_text(&json!({"cmd": "cargo"}), Some("Bash"), None, || Some("x".into())), None);
        assert_eq!(added_text(&Value::Null, Some("Bash"), None, || Some("x".into())).as_deref(), Some("x"));
    }

    #[test]
    fn names_are_listed_short() {
        assert_eq!(name_list(&["a"], 5), "`a`");
        assert_eq!(name_list(&["a", "b"], 5), "`a` and `b`");
        assert_eq!(name_list(&["a", "b", "c", "d"], 2), "`a`, `b` and 2 more");
        assert_eq!(identical_sentence((5, 12), true), " Your new lines are identical to their lines L5-12; one of you can drop them.");
    }
}
