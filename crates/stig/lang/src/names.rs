//! Names: what a change to any text file is about, for live warnings (`warn.relevance: names`, spec/policy.md)
//! and for the landing check of files without a parser (spec/findings.md). No parser. A change
//! concerns an agent when it changed lines the agent read or wrote, or lines near them, or when a name it changed is
//! one that a line of the agent's refers to, in any file.
//!
//! **The names rule.** A name is a word that stands where names stand, never a plain prose word:
//! - a Markdown heading gives its anchor (`## Install guide` defines `#install-guide`); a link refers to its target's
//!   anchor (`[x](guide.md#install-guide)` refers to `#install-guide`) and its file (`guide.md`);
//! - a key of a settings file (JSON, YAML, TOML, INI) defines its key path (`ttl.seconds`), also spelled with the
//!   file's name before it (`cache.ttl.seconds` in `config/cache.json`);
//! - text in backticks (`` `make install` ``: `make`, `install`; `` `cache.ttl_seconds` `` whole);
//! - file names and paths (`docs/guide.md`, `README.md`, `./run.sh`), and command-line flags (`--fast`);
//! - identifiers, by their shape: a word with `_` (`db_host`), a dot path (`config.get`), camelCase (`maxFiles`), or
//!   letters with digits (`h0`); in code, a string key (`cfg["port"]`), and a plain word where a definition or a call
//!   names it (`def connect`, `connect(`): those *weak* names meet only definitions.
//!
//! A word like `feature`, `described` or `number` in a sentence is never a name. Names are compared in lower case.
//! A line **refers to** a name when one of its names is the same, or one ends with the other after a dot (a setting
//! `cache.ttl_seconds` and its key `ttl_seconds`; the shorter one must look like an identifier or be a dot path), or
//! after a `/` for paths (`../guide.md` and `docs/guide.md`). Anchors are compared whole. A definition in code is
//! referred to only by lines of code of the same language, and by prose and settings ([`reaches`]).
//!
//! The names of a change are those that one side of a hunk has and the other has not: a name the changed lines only
//! lose (`gone`: removed, or renamed away) or only gain (`came`). Of the names it gains, only definitions concern
//! others (two agents adding a link to the same section do not conflict); the names it gains that are references are
//! what the other direction looks at (an agent that removes `#install` is concerned by a new link to it). When no
//! name changed (a value did: `timeout: 30` → `timeout: 60`), the definitions its lines keep are the change's names.
//!
//! [`words`] (the old rule: any word of 3 letters or more) stays for matching a subscription's declared names.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use mascc_stig_core::linediff::{changed_ranges, split_lines};
use regex::Regex;

/// Words shorter than this are not words (for [`words`]).
pub const MIN_WORD: usize = 3;

/// English words and keywords too common to connect two changes.
pub const STOP: &[&str] = &[
    "the", "and", "for", "with", "this", "that", "from", "are", "was", "were", "not", "you", "your", "but", "all", "any", "can", "has", "have", "had", "will",
    "its", "into", "than", "then", "there", "their", "they", "them", "these", "those", "what", "when", "where", "which", "who", "why", "how", "one", "two",
    "use", "used", "uses", "using", "see", "also", "only", "more", "most", "some", "such", "each", "other", "about", "after", "before", "over", "under",
    "out", "our", "may", "must", "should", "would", "could", "does", "did", "done", "get", "set", "let", "var", "const", "def", "fn", "pub", "mut", "impl",
    "return", "returns", "function", "class", "struct", "enum", "type", "import", "export", "default", "true", "false", "null", "none", "nil", "self",
    "new", "public", "private", "static", "void", "int", "str", "string", "bool", "else", "elif", "while", "async", "await", "yield", "pass", "break",
    "continue", "try", "except", "catch", "finally", "throw", "raise", "lambda", "http", "https", "www", "com", "org", "todo", "note",
];

/// Is `w` (lower case) a stop word?
pub fn is_stop(w: &str) -> bool {
    STOP.contains(&w)
}

/// The words of a line, lower case, in order, without repeats; stop words left out (any run of letters, digits and
/// `_` with a letter, of [`MIN_WORD`] or more characters). Not names: used to match a subscription's declared names.
pub fn words(line: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if cur.chars().count() >= MIN_WORD && cur.chars().any(char::is_alphabetic) {
            let w = cur.to_lowercase();
            if !is_stop(&w) && !out.contains(&w) {
                out.push(w);
            }
        }
        cur.clear();
    };
    for ch in line.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else {
            flush(&mut cur, &mut out);
        }
    }
    flush(&mut cur, &mut out);
    out
}

// ---------------------------------------------------------------- names

/// The kind of a text file, for where names stand in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Markdown,
    Json,
    Yaml,
    Toml,
    /// Source code (any language): call and definition positions count.
    Code,
    /// Plain text (`.txt`, `.rst`, …): only backticks, paths and identifiers.
    Text,
}

/// The kind of the file at `path`, by its extension.
pub fn file_kind(path: &str) -> FileKind {
    let base = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let ext = base.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "md" | "markdown" | "mdx" | "mdown" => FileKind::Markdown,
        "json" | "jsonc" | "json5" => FileKind::Json,
        "yaml" | "yml" => FileKind::Yaml,
        "toml" | "ini" | "cfg" | "conf" | "properties" => FileKind::Toml,
        "txt" | "rst" | "adoc" | "text" | "" => FileKind::Text,
        _ => FileKind::Code,
    }
}

/// The language of a code file, for which files can refer to its definitions (see [`reaches`]): a family of languages
/// that call each other directly (`js` for JavaScript and TypeScript, `c` for C, C++ and Objective-C, `jvm` for Java,
/// Kotlin and Scala), else the file's extension. None for a file that is not code, and for an interface description
/// (`.proto`, `.graphql`, `.thrift`, `.fbs`, `.idl`, `.sql`) whose names reach the code of every language through
/// generated bindings or queries.
pub fn language(path: &str) -> Option<String> {
    if file_kind(path) != FileKind::Code {
        return None;
    }
    let base = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let ext = base.rsplit_once('.').map(|(_, e)| e.to_string())?;
    let family = match ext.as_str() {
        "proto" | "graphql" | "gql" | "thrift" | "fbs" | "idl" | "avsc" | "sql" => return None,
        "py" | "pyi" | "pyx" => "python",
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" | "vue" | "svelte" => "js",
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "m" | "mm" => "c",
        "java" | "kt" | "kts" | "scala" | "groovy" => "jvm",
        "sh" | "bash" | "zsh" => "shell",
        e => e,
    };
    Some(family.to_string())
}

/// Can a line of `line_path` refer to a definition of `def_path`'s code? Not when both are code of two different
/// languages (see [`language`]): a Python string `'drop'` or a TypeScript `drop` is not Rust's `fn drop`. A real link
/// between two languages goes through an interface description (a `.proto` change reaches every language) or through
/// code generated in the caller's language (a regenerated `board_pb2.py` is Python); a direct binding of one language
/// into another (PyO3, wasm-bindgen, `extern "C"`) is not seen. Prose and settings refer to the code of any language,
/// and any code to them.
pub fn reaches(def_path: &str, line_path: &str) -> bool {
    match (language(def_path), language(line_path)) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// File extensions that make a dotted word a file name (`README.md`) rather than a dot path (`config.get`).
const FILE_EXTS: &[&str] = &[
    "md", "markdown", "mdx", "txt", "rst", "adoc", "json", "jsonc", "yaml", "yml", "toml", "ini", "cfg", "conf", "py", "pyi", "ts", "tsx", "js", "jsx",
    "mjs", "cjs", "rs", "go", "rb", "java", "kt", "c", "h", "cc", "cpp", "hpp", "cs", "swift", "sh", "bash", "zsh", "sql", "html", "htm", "css", "scss",
    "xml", "csv", "lock", "env", "proto", "graphql", "vue", "svelte", "php", "lua",
];

/// Dotted words of prose that are not dot paths.
const DOT_STOP: &[&str] = &["e.g", "i.e", "etc", "vs", "a.m", "p.m", "u.s"];

/// Words of code that look like calls or definitions but name nothing of the project.
const CODE_STOP: &[&str] = &[
    "if", "for", "while", "switch", "match", "return", "print", "println", "len", "not", "and", "or", "in", "is", "new", "typeof", "sizeof", "assert",
    "super", "self", "this", "function", "lambda", "catch", "with", "elif", "else", "fn", "def", "class", "await", "async", "yield",
];

/// A name a line has (the names rule, module doc).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name {
    /// As shown: `#install`, `db_host`, `cache.ttl_seconds`, `docs/guide.md`, `--fast` (anchors in lower case).
    pub text: String,
    /// It defines what it names here: a heading's anchor, a key of a settings file, a definition in code.
    pub def: bool,
    /// A plain word in a code position (a definition's or a call's name): as a reference it meets only definitions.
    pub weak: bool,
    /// Another spelling it is referred to by: a settings key with its file's name before it (`cache.ttl_seconds`).
    pub alt: Option<String>,
    /// A key of a settings file (a definition).
    pub key_def: bool,
    /// A bare identifier in code, outside a string (a variable, a function): it does not meet a settings key, which
    /// code names in a string (`cfg["db_host"]`, `config.get("cache.ttl")`).
    pub local: bool,
    /// Where a definition can be referred to from (see [`Scope`]).
    pub scope: Scope,
    /// A definition inside a Rust `impl Trait for Type` block: the trait whose item it implements (`Drop` for its
    /// `fn drop`). Its name is the trait's: it is the repository's own only when the trait is (the caller's to tell).
    pub implements: Option<String>,
}

/// Where the name a definition defines can be referred to from: anywhere, only in its own module (a Rust item without
/// `pub` at the top of a module, any item of a test module or of an integration test: the file and the files of its
/// child modules, see [`sees`]), or only in its block (a local variable: an indented assignment).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    #[default]
    Any,
    File,
    Block,
}

/// Can a line of `line_path` refer to a definition of [`Scope::File`] in `def_path`? In its own file, and in the files
/// of the module's children (`src/inbox/mod.rs` and `src/inbox.rs` are seen from `src/inbox/deliver.rs`; a crate's
/// `lib.rs` or `main.rs` from its whole directory).
pub fn sees(def_path: &str, line_path: &str) -> bool {
    if def_path == line_path {
        return true;
    }
    let (dir, file) = def_path.rsplit_once('/').unwrap_or(("", def_path));
    let module = match file {
        "mod.rs" | "lib.rs" | "main.rs" => dir.to_string(),
        f => format!("{}{}", if dir.is_empty() { String::new() } else { format!("{dir}/") }, f.strip_suffix(".rs").unwrap_or(f)),
    };
    !module.is_empty() && line_path.starts_with(&format!("{module}/"))
}

impl Scope {
    /// The wider of two scopes (a name defined twice, once at the top level).
    fn wider(self, o: Scope) -> Scope {
        self.min(o)
    }
}

impl Name {
    fn new(text: impl Into<String>, def: bool, weak: bool) -> Name {
        Name { text: text.into(), def, weak, alt: None, key_def: false, local: false, scope: Scope::Any, implements: None }
    }

    /// A definition by that name, visible anywhere (for matching a word against the references of a line).
    pub fn definition(text: impl Into<String>) -> Name {
        Name::new(text, true, false)
    }

    /// Lower case, for comparing.
    pub fn key(&self) -> String {
        self.text.to_lowercase()
    }

    fn forms(&self) -> impl Iterator<Item = String> + '_ {
        std::iter::once(self.key()).chain(self.alt.iter().map(|a| a.to_lowercase()))
    }
}

/// Does the reference `r` (a name on a line of the agent's) refer to the change's name `n`? See the module doc: the
/// same name, or one ends with the other after a dot (the shorter one an identifier or a dot path) or a `/` (paths).
/// A weak reference meets only a definition.
pub fn refers(r: &Name, n: &Name) -> bool {
    if r.weak && !n.def || r.local && n.key_def {
        return false;
    }
    r.forms().any(|a| n.forms().any(|b| same(&a, &b)))
}

fn same(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.starts_with('#') || b.starts_with('#') {
        return false;
    }
    let path = |s: &str| s.contains('/') || is_file_name(s);
    if path(a) || path(b) {
        let (a, b) = (strip_rel(a), strip_rel(b));
        return a == b || a.ends_with(&format!("/{b}")) || b.ends_with(&format!("/{a}"));
    }
    let tail = |long: &str, short: &str| long.ends_with(&format!(".{short}")) && (short.contains('.') || shaped(short));
    tail(a, b) || tail(b, a)
}

fn strip_rel(s: &str) -> &str {
    let mut s = s;
    loop {
        if let Some(r) = s.strip_prefix("./") {
            s = r;
        } else if let Some(r) = s.strip_prefix("../") {
            s = r;
        } else if let Some(r) = s.strip_prefix('/') {
            s = r;
        } else {
            return s;
        }
    }
}

fn is_file_name(s: &str) -> bool {
    match s.rsplit_once('.') {
        Some((stem, ext)) => !stem.is_empty() && FILE_EXTS.contains(&ext.to_lowercase().as_str()),
        None => false,
    }
}

/// Does a word look like an identifier: `_` with a letter, camelCase, or letters with digits? (Lower-cased camelCase
/// no longer shows: a lower-case `maxfiles` is not shaped, but its spelling as found was.)
pub fn shaped(w: &str) -> bool {
    let letters = w.chars().any(char::is_alphabetic);
    if !letters {
        return false;
    }
    if w.contains('_') {
        return true;
    }
    if w.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    let cs: Vec<char> = w.chars().collect();
    cs.windows(2).any(|p| p[0].is_lowercase() && p[1].is_uppercase())
}

/// A heading's anchor, as GitHub makes it: lower case, punctuation removed, spaces to hyphens.
pub fn slug(title: &str) -> String {
    title.trim().to_lowercase().chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == ' ').map(|c| if c == ' ' { '-' } else { c }).collect()
}

fn re(cell: &'static OnceLock<Regex>, s: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(s).expect("a names regex"))
}

fn push(out: &mut Vec<Name>, n: Name) {
    if n.text.is_empty() {
        return;
    }
    if let Some(o) = out.iter_mut().find(|o| o.key() == n.key() && o.def == n.def) {
        o.weak &= n.weak;
        o.local &= n.local;
        o.scope = o.scope.wider(n.scope);
        if n.implements.is_none() {
            o.implements = None;
        }
        if o.alt.is_none() {
            o.alt = n.alt;
        }
        return;
    }
    out.push(n);
}

/// A word found by its shape in running text or code: a flag, a path or file name, a dot path, an identifier.
fn shaped_token(tok: &str, kind: FileKind) -> Option<Name> {
    if let Some(f) = tok.strip_prefix("--") {
        return (f.chars().next().is_some_and(char::is_alphabetic) && f.len() >= 2).then(|| Name::new(tok, false, false));
    }
    let t = tok.trim_matches(|c: char| c == '.' || c == '-' || c == ':');
    if t.is_empty() || !t.chars().any(char::is_alphabetic) {
        return None;
    }
    let rel = tok.starts_with("./") || tok.starts_with("../") || tok.starts_with("~/") || (tok.starts_with('/') && tok.len() > 1);
    if t.contains('/') {
        let file = t.rsplit('/').next().unwrap_or("");
        return (rel || is_file_name(file)).then(|| Name::new(t, false, false));
    }
    if is_file_name(t) && t.split('.').all(|s| !s.is_empty()) {
        return Some(Name::new(t, false, false));
    }
    let segs: Vec<&str> = t.split('.').collect();
    let wordy = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
    if segs.len() > 1 {
        if segs.iter().all(|s| wordy(s)) && !DOT_STOP.contains(&t.to_lowercase().as_str()) && segs.iter().any(|s| s.chars().any(char::is_alphabetic)) {
            return Some(Name::new(t, false, false));
        }
        return None;
    }
    if kind != FileKind::Code && t.contains('-') {
        return None; // a compound of prose (`well-known`), or an anchor written out
    }
    (wordy(t) && shaped(t)).then(|| Name::new(t, false, false))
}

/// Split running text into candidate tokens (runs of word characters, `.`, `-`, `/`, `~`).
fn tokens(text: &str, kind: FileKind) -> Vec<&str> {
    let keep = |c: char| c.is_alphanumeric() || c == '_' || c == '.' || c == '/' || c == '~' || (c == '-' && kind != FileKind::Code);
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in text.char_indices() {
        if keep(c) || (c == '-' && kind == FileKind::Code && text[i..].starts_with("--") && start.is_none()) {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            out.push(&text[s..i]);
        }
    }
    if let Some(s) = start {
        out.push(&text[s..]);
    }
    // A sentence's last word keeps no dot, a path's leading `./` stays.
    out.into_iter().map(|t| t.trim_end_matches(['.', '/'])).filter(|t| !t.is_empty()).collect()
}

/// The names of the inline parts of a line: links, code spans, and words by their shape (and, in code, definitions,
/// calls and string keys).
fn inline(line: &str, kind: FileKind, out: &mut Vec<Name>) {
    static LINK: OnceLock<Regex> = OnceLock::new();
    static REFDEF: OnceLock<Regex> = OnceLock::new();
    static SPAN: OnceLock<Regex> = OnceLock::new();
    static DEF: OnceLock<Regex> = OnceLock::new();
    static CALL: OnceLock<Regex> = OnceLock::new();
    static KEY: OnceLock<Regex> = OnceLock::new();
    static ASSIGN: OnceLock<Regex> = OnceLock::new();
    let mut rest = line.to_string();
    let blank = |rest: &mut String, s: usize, e: usize| rest.replace_range(s..e, &" ".repeat(e - s));
    if kind != FileKind::Code {
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for c in re(&LINK, r#"\]\(\s*<?([^)\s>]+)>?(?:\s+"[^"]*")?\s*\)"#).captures_iter(line).chain(re(&REFDEF, r"^\s*\[[^\]]+\]:\s*(\S+)").captures_iter(line)) {
            let m = c.get(1).unwrap();
            spans.push((m.start(), m.end()));
            link_target(m.as_str(), out);
        }
        for (s, e) in spans {
            blank(&mut rest, s, e);
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for c in re(&SPAN, r"(`+)([^`]+?)`+").captures_iter(&rest.clone()) {
            let m = c.get(2).unwrap();
            spans.push((c.get(0).unwrap().start(), c.get(0).unwrap().end()));
            code_span(m.as_str(), out);
        }
        for (s, e) in spans {
            blank(&mut rest, s, e);
        }
    } else {
        for c in re(&DEF, r"\b(?:def|class|function|fn|func|struct|enum|trait|interface|type|module|macro|mod)\s+([A-Za-z_][A-Za-z0-9_]*)").captures_iter(line) {
            let w = c.get(1).unwrap().as_str();
            if !CODE_STOP.contains(&w) {
                let mut n = Name::new(w, true, !shaped(w));
                n.local = true;
                push(out, n);
            }
        }
        // An assignment's target (`retention_days = …`, `let x = …`): a local definition, not a use; indented, a
        // variable of its block.
        for c in re(&ASSIGN, r"^\s*(?:(?:pub(?:\([a-z]+\))?|export|static|const|let|var|mut|final)\s+)*([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]*)?=[^=]").captures_iter(line) {
            let w = c.get(1).unwrap().as_str();
            if !CODE_STOP.contains(&w) {
                let mut n = Name::new(w, true, !shaped(w));
                n.local = true;
                if line.starts_with(char::is_whitespace) {
                    n.scope = Scope::Block;
                }
                push(out, n);
            }
        }
        for c in re(&CALL, r"([A-Za-z_][A-Za-z0-9_]*)\s*\(").captures_iter(line) {
            let w = c.get(1).unwrap().as_str();
            let defined = out.iter().any(|n| n.def && n.text == w);
            if !defined && !CODE_STOP.contains(&w) && !is_stop(&w.to_lowercase()) && w.len() >= 2 {
                let mut n = Name::new(w, false, !shaped(w));
                n.local = true;
                push(out, n);
            }
        }
        for c in re(&KEY, r#"(?:\[\s*|\.get\(\s*|getattr\(\s*\w+\s*,\s*)["']([A-Za-z_][A-Za-z0-9_.\-]*)["']"#).captures_iter(line) {
            let w = c.get(1).unwrap().as_str();
            if w.len() >= 2 {
                push(out, Name::new(w, false, false));
            }
        }
    }
    // In code, a token outside a string that is not a dot path is a local name (`local`).
    static QUOTED: OnceLock<Regex> = OnceLock::new();
    let quoted: Vec<(usize, usize)> = if kind == FileKind::Code {
        re(&QUOTED, r#""(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|`[^`]*`"#).find_iter(&rest).map(|m| (m.start(), m.end())).collect()
    } else {
        vec![]
    };
    for t in tokens(&rest, kind) {
        if let Some(mut n) = shaped_token(t, kind) {
            if kind == FileKind::Code {
                let at = t.as_ptr() as usize - rest.as_ptr() as usize;
                n.local = !n.text.contains('.') && !n.text.contains('/') && !quoted.iter().any(|(a, b)| *a <= at && at < *b);
            }
            push(out, n);
        }
    }
}

/// A link's target: its anchor and its file.
fn link_target(target: &str, out: &mut Vec<Name>) {
    if target.contains("://") || target.starts_with("mailto:") {
        return;
    }
    let (file, anchor) = match target.split_once('#') {
        Some((f, a)) => (f, Some(a)),
        None => (target, None),
    };
    if let Some(a) = anchor.filter(|a| !a.is_empty()) {
        push(out, Name::new(format!("#{}", a.to_lowercase()), false, false));
    }
    let file = file.split('?').next().unwrap_or("");
    let f = strip_rel(file).trim_end_matches('/');
    if !f.is_empty() && f.chars().any(char::is_alphabetic) {
        push(out, Name::new(f, false, false));
    }
}

/// A code span: whole when it is one word (`cache.ttl_seconds`, `--fast`), else each word of it (code).
fn code_span(text: &str, out: &mut Vec<Name>) {
    let t = text.trim();
    let one = |s: &str| s.chars().all(|c| c.is_alphanumeric() || "_./#:@-~".contains(c));
    let clean = |s: &str| -> String { s.trim_matches(|c: char| "()[]{},;:'\"".contains(c)).trim_end_matches("()").to_string() };
    let whole = clean(t);
    if !t.chars().any(char::is_whitespace) && one(&whole) && whole.chars().any(char::is_alphabetic) {
        push(out, Name::new(whole, false, false));
        return;
    }
    for part in t.split_whitespace() {
        let p = clean(part);
        if p.chars().any(char::is_alphabetic) && one(&p) && !is_stop(&p.to_lowercase()) && p.chars().count() >= 2 {
            push(out, Name::new(p, false, false));
        } else {
            for tok in tokens(part, FileKind::Code) {
                if let Some(n) = shaped_token(tok, FileKind::Code) {
                    push(out, n);
                }
            }
        }
    }
}

/// The names of each line of a file's text (index 0: line 1): its definitions (headings, keys with their key paths,
/// definitions in code) and its references.
pub fn line_names(path: &str, text: &str) -> Vec<Vec<Name>> {
    let kind = file_kind(path);
    let lines = split_lines(text);
    let stem = path.rsplit('/').next().unwrap_or(path).rsplit_once('.').map(|(s, _)| s.to_string()).unwrap_or_default();
    let keys = match kind {
        FileKind::Json => json_keys(&lines),
        FileKind::Yaml => yaml_keys(&lines),
        FileKind::Toml => toml_keys(&lines),
        _ => vec![vec![]; lines.len()],
    };
    let mut fence = false;
    let rust = path.ends_with(".rs");
    // A Rust integration test (`tests/x.rs`, not a shared module under `tests/common/`) is a crate of its own, and a
    // `#[cfg(test)]` module is seen by no other file: their items are the file's own.
    let integration = rust && path.rsplit_once('/').is_some_and(|(d, _)| d == "tests" || d.ends_with("/tests"));
    let mut tests = false;
    // The `impl Trait for Type {` block the line is in: its indentation and the trait.
    let mut imp: Option<(usize, String)> = None;
    // An `impl` header not yet opened by its `{` (a `where` clause on the lines after it): its indentation and text.
    let mut header: Option<(usize, String)> = None;
    static IMPL_START: OnceLock<Regex> = OnceLock::new();
    lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let mut out = Vec::new();
            let indent = l.len() - l.trim_start().len();
            let inside = match &imp {
                Some((at, _)) if indent == *at && l.trim_start().starts_with('}') => {
                    imp = None;
                    false
                }
                Some((at, _)) => indent > *at && !l.trim().is_empty(),
                None => false,
            };
            if rust && l.trim_end() == "#[cfg(test)]" && !l.starts_with(char::is_whitespace) {
                tests = true;
            }
            if kind == FileKind::Markdown {
                let t = l.trim_start();
                if t.starts_with("```") || t.starts_with("~~~") {
                    fence = !fence;
                } else if !fence {
                    if let Some(h) = heading(l) {
                        push(&mut out, Name::new(format!("#{}", slug(&h)), true, false));
                    }
                }
            }
            for k in &keys[i] {
                let mut n = Name::new(k.clone(), true, false);
                n.key_def = true;
                if !stem.is_empty() {
                    n.alt = Some(format!("{stem}.{k}"));
                }
                push(&mut out, n);
            }
            let body = match kind {
                FileKind::Json | FileKind::Yaml | FileKind::Toml => value_part(l, kind),
                _ => l.to_string(),
            };
            inline(&body, if fence { FileKind::Code } else { kind }, &mut out);
            if integration || rust && !l.trim_start().starts_with("pub") && (tests || !l.starts_with(char::is_whitespace)) {
                for n in out.iter_mut().filter(|n| n.def && n.scope == Scope::Any) {
                    n.scope = Scope::File;
                }
            }
            if inside {
                let t = imp.as_ref().map(|(_, t)| t.clone());
                for n in out.iter_mut().filter(|n| n.def) {
                    n.implements = t.clone();
                }
            } else if rust && imp.is_none() {
                if let Some((at, mut text)) = header.take() {
                    text.push(' ');
                    text.push_str(l.trim());
                    if l.contains('{') || l.contains(';') || l.contains('}') {
                        imp = trait_impl(&text).map(|t| (at, t));
                    } else {
                        header = Some((at, text));
                    }
                } else if re(&IMPL_START, r"^\s*(?:unsafe\s+)?impl\b").is_match(l) && !l.contains('{') && !l.contains(';') {
                    header = Some((indent, l.trim_end().to_string()));
                } else {
                    imp = trait_impl(l).map(|t| (indent, t));
                }
            }
            out
        })
        .collect()
}

/// The trait of a Rust `impl Trait for Type {` line that opens a block (`impl<T: Ord> fmt::Display for Wrap<T> {` →
/// `Display`); None for an inherent impl, or an impl whose block closes on the same line.
fn trait_impl(line: &str) -> Option<String> {
    static IMPL: OnceLock<Regex> = OnceLock::new();
    let c = re(&IMPL, r"^\s*(?:unsafe\s+)?impl\b(?:\s*<[^{]*?>)?\s+(?:[A-Za-z_][A-Za-z0-9_]*::)*([A-Za-z_][A-Za-z0-9_]*)(?:<[^{]*?>)?\s+for\s+[^{]*\{\s*$").captures(line)?;
    Some(c.get(1)?.as_str().to_string())
}

/// The references of one line, out of its file's context (a line of the agent's: its definitions are not uses).
pub fn refs_of(path: &str, line: &str) -> Vec<Name> {
    let kind = file_kind(path);
    let mut out = Vec::new();
    let body = match kind {
        FileKind::Json | FileKind::Yaml | FileKind::Toml => value_part(line, kind),
        _ => line.to_string(),
    };
    inline(&body, kind, &mut out);
    out.retain(|n| !n.def);
    out
}

/// A Markdown ATX heading's text (`## Install guide` → `Install guide`).
fn heading(line: &str) -> Option<String> {
    static H: OnceLock<Regex> = OnceLock::new();
    let c = re(&H, r"^\s{0,3}#{1,6}\s+(.+?)\s*#*\s*$").captures(line)?;
    Some(c.get(1)?.as_str().to_string())
}

/// The part of a settings line after its key (its value), where references stand.
fn value_part(line: &str, kind: FileKind) -> String {
    let sep = match kind {
        FileKind::Toml => '=',
        _ => ':',
    };
    match kind {
        FileKind::Json => {
            // Every key of the line (an object on one line has several) is a definition, not a value.
            static K: OnceLock<Regex> = OnceLock::new();
            re(&K, r#""(?:[^"\\]|\\.)*"\s*:"#).replace_all(line, " ").to_string()
        }
        _ => match line.split_once(sep) {
            Some((k, v)) if !k.trim().is_empty() && !k.contains(' ') || k.trim().starts_with('"') => v.to_string(),
            _ => line.to_string(),
        },
    }
}

/// The key paths each line of a JSON text defines.
fn json_keys(lines: &[&str]) -> Vec<Vec<String>> {
    let mut out = vec![vec![]; lines.len()];
    let mut stack: Vec<Option<String>> = Vec::new();
    let mut pending: Option<String> = None;
    for (i, l) in lines.iter().enumerate() {
        let cs: Vec<char> = l.chars().collect();
        let mut j = 0;
        while j < cs.len() {
            let c = cs[j];
            if c == '"' {
                let mut k = j + 1;
                let mut s = String::new();
                while k < cs.len() && cs[k] != '"' {
                    if cs[k] == '\\' && k + 1 < cs.len() {
                        k += 1;
                    }
                    s.push(cs[k]);
                    k += 1;
                }
                let mut m = k + 1;
                while m < cs.len() && cs[m].is_whitespace() {
                    m += 1;
                }
                if m < cs.len() && cs[m] == ':' {
                    let mut path: Vec<String> = stack.iter().flatten().cloned().collect();
                    path.push(s.clone());
                    out[i].push(path.join("."));
                    pending = Some(s);
                    j = m + 1;
                    continue;
                }
                j = k + 1;
                continue;
            }
            match c {
                '{' | '[' => stack.push(pending.take()),
                '}' | ']' => {
                    stack.pop();
                    pending = None;
                }
                ',' => pending = None,
                _ => {}
            }
            j += 1;
        }
    }
    out
}

/// The key paths each line of a YAML text defines (by indentation).
fn yaml_keys(lines: &[&str]) -> Vec<Vec<String>> {
    static K: OnceLock<Regex> = OnceLock::new();
    let k = re(&K, r#"^(\s*)(?:-\s+)?["']?([A-Za-z0-9_][A-Za-z0-9_.\-/ ]*?)["']?\s*:(?:\s|$)"#);
    let mut stack: Vec<(usize, String)> = Vec::new();
    lines
        .iter()
        .map(|l| {
            if l.trim_start().starts_with('#') {
                return vec![];
            }
            let Some(c) = k.captures(l) else { return vec![] };
            let indent = c.get(1).unwrap().as_str().len() + if l.trim_start().starts_with("- ") { 2 } else { 0 };
            while stack.last().is_some_and(|(n, _)| *n >= indent) {
                stack.pop();
            }
            stack.push((indent, c.get(2).unwrap().as_str().to_string()));
            vec![stack.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>().join(".")]
        })
        .collect()
}

/// The key paths each line of a TOML or INI text defines (`[section]` and `key = value`).
fn toml_keys(lines: &[&str]) -> Vec<Vec<String>> {
    static S: OnceLock<Regex> = OnceLock::new();
    static K: OnceLock<Regex> = OnceLock::new();
    let s = re(&S, r#"^\s*\[\[?\s*([^\]]+?)\s*\]\]?\s*$"#);
    let k = re(&K, r#"^\s*["']?([A-Za-z0-9_][A-Za-z0-9_.\-]*)["']?\s*="#);
    let mut section = String::new();
    lines
        .iter()
        .map(|l| {
            if let Some(c) = s.captures(l) {
                section = c.get(1).unwrap().as_str().replace(['"', '\''], "");
                return vec![section.clone()];
            }
            match k.captures(l) {
                Some(c) => {
                    let key = c.get(1).unwrap().as_str();
                    vec![if section.is_empty() { key.to_string() } else { format!("{section}.{key}") }]
                }
                None => vec![],
            }
        })
        .collect()
}

/// What an agent updates after a change to these files lands: `calls` for code, `links and references` for Markdown
/// and plain text, `uses of those settings` for settings files, `calls and references` for a mix.
pub fn update_what<'a>(paths: impl IntoIterator<Item = &'a str>) -> &'static str {
    let (mut code, mut text, mut settings) = (false, false, false);
    for p in paths {
        match file_kind(p) {
            FileKind::Code => code = true,
            FileKind::Markdown | FileKind::Text => text = true,
            FileKind::Json | FileKind::Yaml | FileKind::Toml => settings = true,
        }
    }
    match (code, text, settings) {
        (true, false, false) | (false, false, false) => "calls",
        (false, true, false) => "links and references",
        (false, false, true) => "uses of those settings",
        (false, true, true) => "references and uses of those settings",
        _ => "calls and references",
    }
}

// ---------------------------------------------------------------- what a name match can rest on

/// Lock files: generated, their keys (`name`, `version`, `dependencies`) name nothing an agent wrote.
const GENERATED: &[&str] = &["cargo.lock", "package-lock.json", "npm-shrinkwrap.json", "pnpm-lock.yaml", "yarn.lock", "poetry.lock", "uv.lock", "pipfile.lock", "gemfile.lock", "composer.lock", "go.sum", "flake.lock", "bun.lock"];

/// Is the file at `path` generated (a lock file)?
pub fn is_generated(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    GENERATED.contains(&base.as_str())
}

/// Names of the languages and their standard libraries that look like identifiers: types (`u64`, `i32`, `f64`,
/// `Uint8Array`), methods every project calls (`as_str`, `map_err`, `is_empty`, `toString`), and the trait methods
/// every type implements (`from_str`, `partial_cmp`). Compared in lower case, with a dot path's last part.
const LANGUAGE: &[&str] = &[
    // Rust: methods of the standard library and the traits types implement.
    "as_str", "as_ref", "as_mut", "as_deref", "as_deref_mut", "as_bytes", "as_slice", "as_path", "as_os_str", "as_ptr", "as_millis", "as_secs", "as_micros",
    "as_nanos", "as_secs_f64", "as_array", "as_object", "as_i64", "as_u64", "as_f64", "as_bool", "is_empty", "is_some", "is_none", "is_ok", "is_err",
    "is_some_and", "is_none_or", "is_ok_and", "is_err_and", "is_dir", "is_file", "map_err", "map_or", "map_or_else", "and_then", "or_else", "ok_or",
    "ok_or_else", "unwrap_or", "unwrap_or_else", "unwrap_or_default", "unwrap_err", "expect_err", "to_string", "to_owned", "to_vec", "to_lowercase",
    "to_uppercase", "to_ascii_lowercase", "to_ascii_uppercase", "to_str", "to_path_buf", "to_string_lossy", "into_iter", "iter_mut", "into_inner",
    "into_owned", "into_bytes", "from_str", "from_secs", "from_millis", "from_micros", "from_nanos", "from_utf8", "from_utf8_lossy", "from_value",
    "from_slice", "from_reader", "to_value", "to_writer", "starts_with", "ends_with", "strip_prefix", "strip_suffix", "split_once", "rsplit_once",
    "split_whitespace", "trim_start", "trim_end", "trim_matches", "trim_start_matches", "trim_end_matches", "char_indices", "filter_map", "flat_map",
    "for_each", "take_while", "skip_while", "sort_by", "sort_by_key", "sort_unstable", "sort_unstable_by", "dedup_by_key", "extend_from_slice",
    "push_str", "get_mut", "get_or_insert", "get_or_insert_with", "or_insert", "or_insert_with", "or_default", "contains_key", "last_mut", "first_mut",
    "read_to_string", "read_line", "write_all", "create_dir_all", "remove_file", "remove_dir_all", "set_var", "remove_var", "var_os", "current_dir",
    "file_name", "file_stem", "with_extension", "partial_cmp", "try_from", "try_into", "deref_mut", "clone_from", "type_id", "max_by_key", "min_by_key",
    "position", "saturating_sub", "saturating_add", "checked_sub", "checked_add", "wrapping_add", "elapsed", "duration_since", "unix_epoch",
    "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq", "unreachable", "unimplemented", "matches", "format_args", "vec_deque", "hash_map",
    "hash_set", "btree_map", "btree_set", "phantom_data", "nonnull", "maybe_uninit",
    // Python and JavaScript/TypeScript.
    "isinstance", "issubclass", "getattr", "setattr", "hasattr", "__init__", "__name__", "__main__", "__file__", "__dict__", "__class__", "__repr__",
    "__str__", "__eq__", "__hash__", "__len__", "__iter__", "__enter__", "__exit__", "tostring", "valueof", "foreach", "startswith", "endswith",
    "tolowercase", "touppercase", "indexof", "lastindexof", "padstart", "padend", "trimstart", "trimend", "hasownproperty", "addeventlistener",
    "removeeventlistener", "settimeout", "setinterval", "cleartimeout", "clearinterval", "uint8array", "int32array", "float64array", "arraybuffer",
    "readfilesync", "writefilesync", "existssync", "mkdirsync", "readdirsync", "statsync", "rmsync", "jsonify",
];

/// Receivers of the standard libraries: a dot path that starts with one (`console.warn`, `assert.equal`,
/// `JSON.stringify`, `std.fs`, `self.x`) names no symbol of the project.
const LANGUAGE_RECEIVERS: &[&str] = &[
    "console", "json", "object", "math", "promise", "array", "assert", "process", "std", "core", "alloc", "os", "sys", "self", "this", "super", "fs",
    "path", "string", "number", "date", "reflect", "mem", "fmt", "io", "env", "iter", "str", "vec", "option", "result", "box", "rc", "arc", "serde_json",
];

/// A plain word: no `_`, `.`, `/`, `#`, `-`, digit or inner capital (`board`, `cursor`): in prose, named in backticks.
pub fn plain(n: &Name) -> bool {
    n.text.chars().all(char::is_alphabetic) && !shaped(&n.text)
}

/// Can a match by name rest on `n`? Not when it is a type or a method of the language or its standard library
/// (`u64`, `as_str`, `sub.as_str`, `console.warn`), a short identifier (fewer than 3 letters: `n`, `fx`, `v1`, `h0`),
/// or a literal (a number, `0x1f`, a date, a hash like `1ef13e8f`). Headings' anchors, paths, flags and settings keys
/// always can.
pub fn significant(n: &Name) -> bool {
    let t = n.text.as_str();
    if t.starts_with('#') || t.starts_with("--") || n.key_def || t.contains('/') || is_file_name(t) {
        return true;
    }
    if t.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    let k = n.key();
    let hex = k.len() >= 7 && k.chars().all(|c| c.is_ascii_hexdigit()) && k.chars().any(|c| c.is_ascii_digit());
    if hex || t.chars().filter(|c| c.is_alphabetic()).count() < 3 {
        return false;
    }
    let last = k.rsplit('.').next().unwrap_or(&k);
    let first = k.split('.').next().unwrap_or(&k);
    if LANGUAGE.contains(&last) || k.contains('.') && LANGUAGE_RECEIVERS.contains(&first) {
        return false;
    }
    !(last.starts_with("__") && last.ends_with("__"))
}

// ---------------------------------------------------------------- hunks

/// One hunk of a change between two versions of a text, with its names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextHunk {
    /// The replaced lines in the old version, 1-based, inclusive; (p, p-1) for a pure insertion before line p.
    pub old: (i64, i64),
    /// The inserted lines in the new version; None for a pure deletion.
    pub new: Option<(i64, i64)>,
    /// The old version's lines it removed, and the new version's lines it put in.
    pub removed: Vec<String>,
    pub added: Vec<String>,
    /// Names the hunk's lines lose, and names they gain (the names rule, module doc); weak references left out.
    pub gone: BTreeSet<Name>,
    pub came: BTreeSet<Name>,
    /// Names both sides have.
    pub kept: BTreeSet<Name>,
    /// The kind of its file, and whether the file is generated (a lock file: its names concern no one).
    pub kind: FileKind,
    pub generated: bool,
}

impl TextHunk {
    /// The change's names that concern others (the names it loses, the definitions it gains; when none of those does,
    /// the definitions its lines keep), without the ones `common` names. Only a name that is a symbol of the change
    /// concerns others: in code, a definition (a use it adds or drops is not; a change to the definition is), never a
    /// local variable; in any file, never a name [`significant`] rejects (a type of the language, a short identifier,
    /// a literal, a method of the standard library). A definition of [`Scope::File`] concerns only lines of its own
    /// file (the caller's to check). A generated file (a lock file) has none.
    pub fn names<'a>(&'a self, common: &'a dyn Fn(&str) -> bool) -> Vec<&'a Name> {
        self.names_but(&|n: &Name| common(&n.key()))
    }

    /// [`TextHunk::names`], leaving out the names `skip` says (a name too common, a definition that is not the
    /// repository's own) before falling back on the definitions the lines keep.
    pub fn names_but<'a>(&'a self, skip: &dyn Fn(&Name) -> bool) -> Vec<&'a Name> {
        if self.generated {
            return vec![];
        }
        let code = self.kind == FileKind::Code;
        let ok = |n: &&Name| n.scope != Scope::Block && !skip(n) && significant(n) && (n.def || !code && !plain(n));
        let changed: Vec<&Name> = self.gone.iter().chain(self.came.iter().filter(|n| n.def)).filter(ok).collect();
        if !changed.is_empty() {
            return changed;
        }
        self.kept.iter().filter(|n| n.def).filter(ok).collect()
    }

    /// The definitions it removes (or renames away): a heading's anchor, a key, a definition in code.
    pub fn removed_defs(&self) -> impl Iterator<Item = &Name> {
        self.gone.iter().filter(|n| n.def)
    }

    /// The references it adds.
    pub fn added_refs(&self) -> impl Iterator<Item = &Name> {
        self.came.iter().filter(|n| !n.def)
    }

    /// The old lines it touches, for nearness: a pure insertion before line p touches p-1 and p.
    pub fn old_span(&self) -> (i64, i64) {
        if self.old.1 < self.old.0 {
            ((self.old.0 - 1).max(1), self.old.0)
        } else {
            self.old
        }
    }

    /// Is the old-version range `r` (1-based, inclusive) within `near` lines of this hunk?
    pub fn near(&self, r: (i64, i64), near: i64) -> bool {
        let (a, b) = self.old_span();
        r.0 <= b + near && a - near <= r.1
    }

    /// Does the old-version range `r` overlap the replaced lines (a pure insertion: the two lines around it)?
    pub fn overlaps(&self, r: (i64, i64)) -> bool {
        self.near(r, 0)
    }

    /// A unified-diff header: `@@ -3,1 +3,2 @@`.
    pub fn header(&self) -> String {
        let n_old = (self.old.1 - self.old.0 + 1).max(0);
        let old_start = if n_old == 0 { self.old.0 - 1 } else { self.old.0 };
        let (new_start, n_new) = match self.new {
            Some((a, b)) => (a, b - a + 1),
            None => (old_start.max(0), 0),
        };
        format!("@@ -{old_start},{n_old} +{new_start},{n_new} @@")
    }
}

/// Names of a side of a hunk, merged by name (a definition if any occurrence defines it); weak references left out.
fn side(names: &[Vec<Name>], r: Option<(i64, i64)>) -> Vec<Name> {
    let mut out: Vec<Name> = Vec::new();
    let Some((a, b)) = r else { return out };
    for l in a..=b {
        for n in names.get((l - 1).max(0) as usize).filter(|_| l >= 1).into_iter().flatten() {
            if n.weak && !n.def {
                continue;
            }
            match out.iter_mut().find(|o| o.key() == n.key()) {
                Some(o) => {
                    o.scope = match (o.def, n.def) {
                        (true, true) => o.scope.wider(n.scope),
                        (false, true) => n.scope,
                        _ => o.scope,
                    };
                    o.def |= n.def;
                    o.weak &= n.weak;
                    if o.alt.is_none() {
                        o.alt = n.alt.clone();
                    }
                }
                None => out.push(n.clone()),
            }
        }
    }
    out
}

/// The hunks from `before` to `after` of the file at `path`, with their names.
pub fn hunks(path: &str, before: &str, after: &str) -> Vec<TextHunk> {
    let a = split_lines(before);
    let b = split_lines(after);
    let an = line_names(path, before);
    let bn = line_names(path, after);
    changed_ranges(before, after)
        .into_iter()
        .map(|r| {
            let removed: Vec<String> = slice(&a, r.old).into_iter().map(str::to_string).collect();
            let added: Vec<String> = r.new.map(|n| slice(&b, n)).unwrap_or_default().into_iter().map(str::to_string).collect();
            let rn = side(&an, (r.old.1 >= r.old.0).then_some(r.old));
            let added_n = side(&bn, r.new);
            // A definition stays only as a definition (a key moved into a value is gone); a reference stays as any name.
            let has = |set: &[Name], n: &Name| set.iter().any(|x| x.key() == n.key() && (x.def || !n.def));
            TextHunk {
                old: r.old,
                new: r.new,
                gone: rn.iter().filter(|n| !has(&added_n, n)).cloned().collect(),
                came: added_n.iter().filter(|n| !has(&rn, n)).cloned().collect(),
                kept: rn.iter().filter(|n| has(&added_n, n)).cloned().collect(),
                removed,
                added,
                kind: file_kind(path),
                generated: is_generated(path),
            }
        })
        .collect()
}

fn slice<'a>(lines: &[&'a str], r: (i64, i64)) -> Vec<&'a str> {
    if r.1 < r.0 || r.0 < 1 {
        return vec![];
    }
    let s = (r.0 - 1) as usize;
    let e = (r.1 as usize).min(lines.len());
    if s >= e {
        return vec![];
    }
    lines[s..e].to_vec()
}

/// The form of a name, for telling a renamed reference: an anchor, a path, or another name.
fn form(n: &Name) -> u8 {
    if n.text.starts_with('#') {
        0
    } else if n.text.contains('/') || is_file_name(&n.text) {
        1
    } else {
        2
    }
}

/// What a change of a file removes, for the landing check of files without a parser: the definitions it removes that
/// the file no longer has (a heading's anchor, a key, a definition in code by its shape: see [`code_defs`]), and, with
/// `renamed_refs`, the references it renames (a hunk that removes a reference and adds another of the same form:
/// `#cache-expiry` → `#expiring-entries` in a link, `cache.ttl_seconds` → `cache.ttl.seconds`). A reference that is
/// only removed is not: its target may still exist.
///
/// "Removed" means gone from `after`, never only gone from a hunk's lines: a reference the file still has anywhere, and
/// a name of code the file still spells anywhere (`mascc_stig_lang` in a `use` line, `as_str` in another function, after an
/// expression moved into a helper), is not removed. A heading or a key is removed when the file no longer defines it
/// (a link to it left in the same file does not keep it).
pub fn removed_names(path: &str, before: &str, after: &str, renamed_refs: bool) -> Vec<Name> {
    let code = file_kind(path) == FileKind::Code;
    let after_names: Vec<Name> = line_names(path, after).into_iter().flatten().collect();
    let defined: BTreeSet<String> = after_names.iter().filter(|n| n.def).map(Name::key).collect();
    let named: BTreeSet<String> = after_names.iter().map(Name::key).collect();
    let spelled: BTreeSet<String> = if code { idents(after) } else { BTreeSet::new() };
    let defining: BTreeSet<String> = if code { code_defs(before) } else { BTreeSet::new() };
    let mut out: Vec<Name> = Vec::new();
    for h in hunks(path, before, after) {
        for g in &h.gone {
            let keep = if g.def && code {
                // A definition of code by its shape, whose name the file no longer spells anywhere. Not an item of an
                // `impl Trait for Type` block (`fn drop` of `impl Drop`): its name is the trait's, which still has it.
                g.implements.is_none() && defining.contains(&g.text) && !spelled.contains(&g.text)
            } else if g.def {
                !defined.contains(&g.key())
            } else {
                renamed_refs && h.came.iter().any(|c| !c.def && form(c) == form(g)) && !named.contains(&g.key()) && !spelled.contains(&g.text)
            };
            if keep && !out.iter().any(|o| o.key() == g.key()) {
                out.push(g.clone());
            }
        }
    }
    out
}

/// The identifiers a code text spells anywhere (runs of letters, digits and `_`), for "is the name still there".
fn idents(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut cur = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    out
}

/// The names a code text (a language without a parser) defines by the shape of a definition: `fn x`, `def x`,
/// `function x`, `class X`, `struct X`, `enum X`, `trait X`, `interface X`, `type X`, `mod x`, …, and an assignment at
/// the top level of the file (`MAX = 3`, `const LIMIT: u32 = 3;`, `let x = …` in no block). Not a local variable
/// assigned inside a body (an indented `let paths = …`): another file's lines never refer to it.
pub fn code_defs(text: &str) -> BTreeSet<String> {
    static DEF: OnceLock<Regex> = OnceLock::new();
    static TOP: OnceLock<Regex> = OnceLock::new();
    let def = re(&DEF, r"\b(?:def|class|function|fn|func|struct|enum|trait|interface|type|module|macro|mod|union)\s+([A-Za-z_][A-Za-z0-9_]*)");
    let top = re(&TOP, r"^(?:(?:pub(?:\([a-z]+\))?|export|static|const|let|var|mut|final)\s+)*([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]*)?=[^=]");
    let mut out = BTreeSet::new();
    for l in split_lines(text) {
        for c in def.captures_iter(l) {
            let w = c.get(1).unwrap().as_str();
            if !CODE_STOP.contains(&w) {
                out.insert(w.to_string());
            }
        }
        if let Some(c) = top.captures(l) {
            let w = c.get(1).unwrap().as_str();
            if !CODE_STOP.contains(&w) {
                out.insert(w.to_string());
            }
        }
    }
    out
}

/// The lines (path, text) that refer to a name the change `before → after` of `path` removes or renames (see
/// [`removed_names`]) and to none of the definitions the file has after it (a key moved to `rotation.max_files` is
/// still found by `logging.rotation.max_files`): (index of the line, the name). The landing check's text rule.
pub fn broken_refs<'a>(path: &str, before: &str, after: &str, lines: impl IntoIterator<Item = (&'a str, &'a str)>, renamed_refs: bool) -> Vec<(usize, Name)> {
    let removed = removed_names(path, before, after, renamed_refs);
    if removed.is_empty() {
        return vec![];
    }
    let present: Vec<Name> = line_names(path, after).into_iter().flatten().filter(|n| n.def).collect();
    let mut out = Vec::new();
    for (i, (p, t)) in lines.into_iter().enumerate() {
        // A setting or a dependency (a settings file's key) is broken only where something reads it: code (an import, a
        // lookup) or configuration that names it. In prose, only its name as a setting's path (`cache.ttl_seconds`, the
        // documentation of that setting) counts; a bare word that is also its key (`e2b` in a guide, for
        // `dependencies.e2b`) reads nothing (in real use, 57 such "references" in Markdown blocked removing a dependency).
        let prose = matches!(file_kind(p), FileKind::Markdown | FileKind::Text);
        for r in refs_of(p, t) {
            let bare = prose && !r.text.contains('.') && !r.text.contains('/');
            // A definition seen only in its own file (a Rust item without `pub`) breaks only that file's lines; a
            // definition of code only the lines of its language (see [`reaches`]); a type or a method of the language
            // (`as_str`) is no symbol of the project's.
            let reach = |n: &Name| (n.scope != Scope::File || sees(path, p)) && reaches(path, p) && significant(n);
            if let Some(n) = removed.iter().find(|n| refers(&r, n) && !(bare && n.key_def) && reach(n)) {
                if !present.iter().any(|d| refers(&r, d)) {
                    out.push((i, n.clone()));
                    break;
                }
            }
        }
    }
    out
}

/// The names of `lines` (path, text) that refer to one of `names`: (index of the line, the name).
pub fn referring<'a>(lines: impl IntoIterator<Item = (&'a str, &'a str)>, names: &'a [Name]) -> Vec<(usize, &'a Name)> {
    let mut out = Vec::new();
    if names.is_empty() {
        return out;
    }
    for (i, (p, t)) in lines.into_iter().enumerate() {
        let refs = refs_of(p, t);
        if let Some(n) = names.iter().find(|n| refs.iter().any(|r| refers(r, n))) {
            out.push((i, n));
        }
    }
    out
}

/// The longest line of a hunk shown in a warning (characters); a longer one is cut with `…`.
pub const MAX_HUNK_LINE: usize = 120;
/// At most this many changed lines of one hunk are shown; the rest is one `…` line.
pub const MAX_HUNK_LINES: usize = 8;

/// A hunk as a warning shows it: its header, then up to `context` unchanged lines before and after (` `), the
/// removed lines (`-`) and the added ones (`+`), each line cut to [`MAX_HUNK_LINE`] characters.
pub fn render(h: &TextHunk, before: &str, context: usize) -> (String, Vec<String>) {
    let a = split_lines(before);
    let cut = |s: &str| -> String {
        if s.chars().count() > MAX_HUNK_LINE {
            format!("{}…", s.chars().take(MAX_HUNK_LINE).collect::<String>())
        } else {
            s.to_string()
        }
    };
    let (s, e) = (h.old.0, h.old.1.max(h.old.0 - 1));
    let mut out = Vec::new();
    let first = (s - context as i64).max(1);
    for n in first..s {
        if let Some(l) = a.get((n - 1) as usize) {
            out.push(format!(" {}", cut(l)));
        }
    }
    let changed: Vec<String> = h.removed.iter().map(|l| format!("-{}", cut(l))).chain(h.added.iter().map(|l| format!("+{}", cut(l)))).collect();
    let n = changed.len();
    if n > MAX_HUNK_LINES {
        out.extend(changed.into_iter().take(MAX_HUNK_LINES));
        out.push(format!(" … {} more changed lines", n - MAX_HUNK_LINES));
    } else {
        out.extend(changed);
    }
    for n in (e + 1)..=(e + context as i64) {
        if let Some(l) = a.get((n - 1) as usize) {
            out.push(format!(" {}", cut(l)));
        }
    }
    (h.header(), out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(ns: &[Name]) -> Vec<String> {
        ns.iter().map(|n| format!("{}{}", if n.def { "def " } else { "" }, n.text)).collect()
    }

    fn line(path: &str, l: &str) -> Vec<String> {
        texts(&line_names(path, l)[0])
    }

    #[test]
    fn the_old_words_of_a_line() {
        assert_eq!(words("## Install Guide"), vec!["install", "guide"]);
        assert_eq!(words("x = 12345 + ab"), Vec::<String>::new(), "short words and numbers are not words");
        assert_eq!(words("Größe straße"), vec!["größe", "straße"]);
    }

    #[test]
    fn a_prose_word_is_never_a_name() {
        let l = "This guide covers one task with caching. It depends on when cached entries expire, described in [Cache expiry](../cache.md#cache-expiry), and on how many seconds an entry stays in the cache, set by `cache.ttl_seconds`.";
        assert_eq!(line("docs/guides/cache-1.md", l), vec!["#cache-expiry", "cache.md", "cache.ttl_seconds"]);
        assert!(line("docs/a.md", "The feature is described in the number of kept files, many depend on it.").is_empty());
        assert!(line("notes.txt", "A well-known first-committer rule, e.g. this one.").is_empty());
    }

    #[test]
    fn headings_links_keys_spans_paths_and_identifiers_are_names() {
        assert_eq!(line("docs/guide.md", "## Install Guide"), vec!["def #install-guide"]);
        assert_eq!(line("README.md", "See [setup](docs/guide.md#install-guide) and README.md."), vec!["#install-guide", "docs/guide.md", "README.md"]);
        assert_eq!(line("a.md", "Run `make install` or `./run.sh --fast`, then set db_host and maxFiles in h0."), vec!["make", "install", "./run.sh", "--fast", "db_host", "maxFiles", "h0"]);
        assert_eq!(line("a.md", "Call `config.get(\"backups.retention_days\")`."), vec!["config.get", "backups.retention_days"]);
        let json = "{\n  \"backend\": \"memory\",\n  \"ttl\": {\n    \"seconds\": 300\n  },\n  \"enabled\": true\n}\n";
        let ns = line_names("config/cache.json", json);
        assert_eq!(texts(&ns[2]), vec!["def ttl"]);
        assert_eq!(texts(&ns[3]), vec!["def ttl.seconds"]);
        assert_eq!(ns[3][0].alt.as_deref(), Some("cache.ttl.seconds"));
        let yaml = "db:\n  host: localhost\n  port: 5432\nname: x\n";
        let ns = line_names("config.yaml", yaml);
        assert_eq!(texts(&ns[1]), vec!["def db.host"]);
        assert_eq!(texts(&ns[3]), vec!["def name"]);
        let toml = "[server]\nport = 80\n";
        assert_eq!(texts(&line_names("a.toml", toml)[1]), vec!["def server.port"]);
        // Code: definitions and calls are weak names; string keys and identifiers by shape are names.
        let ns = &line_names("app.py", "def connect(cfg):\n    return isinstance(cfg[\"port\"], int) and open_db(cfg)\n");
        assert_eq!(texts(&ns[0]), vec!["def connect"]);
        assert!(ns[0][0].weak);
        assert_eq!(texts(&ns[1]), vec!["isinstance", "open_db", "port"]);
        assert!(ns[1][0].weak && !ns[1][1].weak);
    }

    #[test]
    fn a_reference_refers_to_a_name_by_its_form() {
        let r = |p: &str, l: &str| refs_of(p, l);
        let key = &line_names("config/cache.json", "{\n  \"ttl_seconds\": 300\n}\n")[1][0];
        assert!(refers(&r("a.md", "set by `cache.ttl_seconds`")[0], key));
        assert!(refers(&r("app.py", "x = cfg[\"ttl_seconds\"]")[0], key));
        let enabled = &line_names("config/backups.json", "{\n  \"enabled\": true\n}\n")[1][0];
        assert!(refers(&r("a.md", "`backups.enabled`")[0], enabled));
        assert!(!refers(&r("a.md", "`cache.enabled`")[0], enabled), "a plain key meets only its own file's name");
        let anchor = &line_names("docs/cache.md", "## Cache expiry")[0][0];
        assert!(refers(&r("docs/guides/cache-1.md", "[x](../cache.md#cache-expiry)")[0], anchor));
        assert!(!refers(&Name::new("#cache", false, false), anchor));
        let p = Name::new("docs/cache.md", false, false);
        assert!(refers(&r("docs/guides/a.md", "[x](../cache.md)")[0], &p));
        // A weak reference (a call of a plain word) meets only a definition.
        let call = &r("app.py", "isinstance(x, int)")[0];
        assert!(!refers(call, &Name::new("isinstance", false, true)));
        assert!(refers(&r("b.py", "connect(cfg)")[0], &line_names("app.py", "def connect(cfg):")[0][0]));
    }

    #[test]
    fn a_hunk_has_the_names_it_changes() {
        let before = "# Guide\n\n## Install\n\nRun make.\n";
        let after = "# Guide\n\n## Setup\n\nRun make.\n";
        let hs = hunks("docs/guide.md", before, after);
        assert_eq!(hs.len(), 1);
        let h = &hs[0];
        assert_eq!((h.old, h.new), ((3, 3), Some((3, 3))));
        assert_eq!(h.gone.iter().map(|n| n.text.as_str()).collect::<Vec<_>>(), vec!["#install"]);
        assert_eq!(h.came.iter().map(|n| n.text.as_str()).collect::<Vec<_>>(), vec!["#setup"]);
        assert_eq!(render(h, before, 2), ("@@ -3,1 +3,1 @@".to_string(), vec![" # Guide", " ", "-## Install", "+## Setup", " ", " Run make."].into_iter().map(String::from).collect::<Vec<_>>()));
        let none = |_: &str| false;
        assert_eq!(h.names(&none).len(), 2);
        // A key kept with a new value: the key is the change's name; a prose edit has none.
        let v = &hunks("c.yaml", "timeout: 30\n", "timeout: 60\n")[0];
        assert!(v.gone.is_empty() && v.came.is_empty());
        assert_eq!(v.names(&none).iter().map(|n| n.text.as_str()).collect::<Vec<_>>(), vec!["timeout"]);
        let p = &hunks("a.md", "The feature is described here.\n", "The feature is described in detail here.\n")[0];
        assert!(p.names(&none).is_empty());
        // Added references are not the change's names (they concern who removes them).
        let l = &hunks("a.md", "x\n", "x\nSee [it](b.md#install).\n")[0];
        assert!(l.names(&none).is_empty());
        assert_eq!(l.added_refs().map(|n| n.text.as_str()).collect::<Vec<_>>(), vec!["#install", "b.md"]);
    }

    // In real use, about half of the live stale reads matched only on a name like these, in code that never used the
    // changed code.
    #[test]
    fn only_a_symbol_of_the_change_concerns_others() {
        let none = |_: &str| false;
        let names = |p: &str, b: &str, a: &str| -> Vec<String> { hunks(p, b, a).iter().flat_map(|h| h.names(&none)).map(|n| n.text.clone()).collect() };
        // A local variable (an indented assignment), a use of a method, a type or a short name: not the change's names.
        let before = "pub fn run(r: &Req) -> u64 {\n    let open = r.as_ref().map_err(fail)?;\n    let v1 = open.len();\n    v1\n}\n";
        let after = "pub fn run(r: &Req) -> u64 {\n    let cursor = r.as_ref().map_err(fail)?;\n    let n = cursor.len() as u32;\n    n as u64\n}\n";
        assert_eq!(names("src/a.rs", before, after), Vec::<String>::new());
        // A changed signature: the function it defines is the change's name, with its scope.
        let after = "pub fn run(r: &Req, limit: u32) -> u64 {\n    let open = r.as_ref().map_err(fail)?;\n    let v1 = open.len();\n    v1\n}\n";
        assert_eq!(names("src/a.rs", before, after), vec!["run"]);
        let h = &hunks("src/a.rs", "fn now_ms() -> u64 {\n", "fn now_ms() -> i64 {\n")[0];
        assert_eq!(h.names(&none).iter().map(|n| (n.text.as_str(), n.scope)).collect::<Vec<_>>(), vec![("now_ms", Scope::File)]);
        let h = &hunks("tests/board.rs", "pub fn now_ms() -> u64 {\n", "pub fn now_ms() -> i64 {\n")[0];
        assert_eq!(h.names(&none)[0].scope, Scope::File, "an integration test is a crate of its own");
        let h = &hunks("src/a.rs", "x\n\n#[cfg(test)]\nmod tests {\n    pub fn helper() {}\n}\n", "x\n\n#[cfg(test)]\nmod tests {\n    pub fn helper(a: u8) {}\n}\n")[0];
        assert_eq!(h.names(&none)[0].scope, Scope::Any, "pub inside a test module: left to the caller");
        let h = &hunks("src/a.rs", "x\n\n#[cfg(test)]\nmod tests {\n    fn helper() {}\n}\n", "x\n\n#[cfg(test)]\nmod tests {\n    fn helper(a: u8) {}\n}\n")[0];
        assert_eq!(h.names(&none)[0].scope, Scope::File);
        let h = &hunks("src/a.rs", "impl Store for Db {\n    fn put(&self) {}\n}\n", "impl Store for Db {\n    fn put(&self, k: u8) {}\n}\n")[0];
        assert_eq!(h.names(&none)[0].scope, Scope::Any, "a trait's method is seen wherever the trait is");
        // A method of the language is no symbol, even defined; a lock file has no names.
        assert!(names("src/kind.rs", "pub fn as_str(&self) -> &str {\n", "pub fn as_str(&self) -> &'static str {\n").is_empty());
        assert!(names("Cargo.lock", "[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n", "[[package]]\nname = \"a\"\nversion = \"0.2.0\"\n").is_empty());
        // In prose, a name it drops is one (a path, a flag, an identifier); a plain word in backticks is not.
        assert_eq!(names("docs/a.md", "Run `--fast` with `max_files` from `board`.\n", "Run it.\n"), vec!["--fast", "max_files"]);
        assert!(names("docs/a.md", "Use `console.warn`, `sub.as_str` and `0x1f`.\n", "Use it.\n").is_empty());
        // Headings and keys stay names.
        assert_eq!(names("docs/a.md", "## Install\n", "## Setup\n"), vec!["#install", "#setup"]);
        assert_eq!(names("c.yaml", "id: 3\n", "id: 4\n"), vec!["id"]);
    }

    #[test]
    fn what_is_significant() {
        let n = |t: &str| Name::new(t, false, false);
        for t in ["u64", "v1", "n", "fx", "h0", "as_str", "sub.as_str", "r.as_ref", "s.is_empty", "map_err", "console.warn", "assert.equal", "0x1f", "1ef13e8f5695b056", "e3b0c442", "__init__", "self.db_host"] {
            assert!(!significant(&n(t)), "{t}");
        }
        for t in ["now_ms", "db_host", "cache.ttl_seconds", "#a", "--fast", "README.md", "a/b", "maxFiles", "DeliveryOutcome", "open_db"] {
            assert!(significant(&n(t)), "{t}");
        }
    }

    #[test]
    fn a_private_definition_breaks_only_its_own_file() {
        let before = "fn now_ms() -> u64 {\n    0\n}\n\nfn t() {\n    now_ms();\n}\n";
        let after = "fn t() {\n    later();\n}\n";
        let lines = [("crates/b/src/ids.rs", "let t = now_ms();"), ("tests/claims.rs", "    let x = now_ms();")];
        assert!(broken_refs("tests/claims.rs", before, after, lines.iter().copied(), false).iter().map(|(i, _)| *i).eq([1]));
        assert!(sees("src/inbox/mod.rs", "src/inbox/deliver.rs") && sees("src/inbox.rs", "src/inbox/tests.rs") && sees("crates/b/src/lib.rs", "crates/b/src/x.rs"));
        assert!(!sees("src/inbox.rs", "src/items.rs") && !sees("tests/a.rs", "tests/b.rs") && !sees("src/inbox/deliver.rs", "src/inbox/mod.rs"));
    }

    #[test]
    fn what_a_change_removes() {
        let before = "# C\n\n## Cache expiry\n\nSee [x](a.md#install) and `cache.ttl_seconds`.\n";
        let after = "# C\n\n## Expiring entries\n\nSee [x](a.md#install) and `cache.ttl.seconds`.\n";
        let r: Vec<String> = removed_names("docs/cache.md", before, after, true).into_iter().map(|n| n.text).collect();
        assert_eq!(r, vec!["#cache-expiry", "cache.ttl_seconds"]);
        assert_eq!(removed_names("docs/cache.md", before, after, false).len(), 1, "definitions only");
        // A section moved down keeps its anchor; a link only dropped is not a rename.
        assert!(removed_names("a.md", "## A\n\nx\n", "x\n\n## A\n", true).is_empty());
        assert!(removed_names("a.md", "See [x](b.md#y).\n", "See b.\n", true).is_empty());
        let lines = [("docs/g.md", "Read [Cache expiry](../cache.md#cache-expiry)."), ("docs/g.md", "The cache expiry is described.")];
        let names = removed_names("docs/cache.md", before, after, true);
        assert_eq!(referring(lines.iter().copied(), &names).iter().map(|(i, n)| (*i, n.text.as_str())).collect::<Vec<_>>(), vec![(0, "#cache-expiry")]);
    }

    // Seen in use: removing the `e2b` dependency from a package.json "broke" 57 lines of Markdown that mention
    // e2b. A settings key is read by code and configuration, never by prose.
    #[test]
    fn a_removed_setting_is_not_broken_by_prose_that_mentions_it() {
        let before = "{\n  \"dependencies\": {\n    \"e2b\": \"^1.0.0\",\n    \"zod\": \"^3\"\n  }\n}\n";
        let after = "{\n  \"dependencies\": {\n    \"zod\": \"^3\"\n  }\n}\n";
        let lines = [
            ("docs/runtime-api.md", "The runtime runs in an e2b sandbox (`e2b`)."),
            ("docs/deps.md", "Remove `dependencies.e2b` when the runtime moves."),
            ("notes.txt", "e2b is the provider"),
            ("src/run.ts", "import { Sandbox } from 'e2b';"),
            ("config/deps.yaml", "provider: e2b"),
        ];
        let b: Vec<usize> = broken_refs("apps/web/package.json", before, after, lines.iter().copied(), false).into_iter().map(|(i, _)| i).collect();
        assert_eq!(b, vec![1, 3, 4], "its path as a setting, code that imports it and configuration that names it; never a word of prose");
        // A heading's anchor is still broken by a Markdown link to it.
        let links = [("docs/g.md", "See [setup](guide.md#setup).")];
        assert_eq!(broken_refs("docs/guide.md", "# Setup\n\nx\n", "# Install\n\nx\n", links.iter().copied(), false).len(), 1);
    }

    #[test]
    fn a_reference_that_still_resolves_is_not_broken() {
        let before = "{\n  \"level\": \"info\",\n  \"max_files\": 5\n}\n";
        let after = "{\n  \"level\": \"info\",\n  \"rotation\": {\"max_files\": 5}\n}\n";
        let lines = [("pkg/m0.py", "    return config.get(\"logging.rotation.max_files\") + 1"), ("pkg/m1.py", "    return config.get(\"logging.max_files\") + 1")];
        let b: Vec<(usize, String)> = broken_refs("config/logging.json", before, after, lines.iter().copied(), true).into_iter().map(|(i, n)| (i, n.text)).collect();
        assert_eq!(b, vec![(1, "max_files".to_string())]);
        // A local variable named like the key is not a use of it.
        let local = [("pkg/m0.py", "    max_files = config.get(\"logging.rotation.max_files\")"), ("pkg/m0.py", "    return 2 * max_files")];
        assert!(broken_refs("config/logging.json", before, after, local.iter().copied(), true).is_empty());
    }

    // The false stale read of mascc's own landing (branch-coord, txn #151, refresh.rs and notify.rs): main moved an
    // expression into a new helper and renamed a local variable in one function; every name the hunks lost is still
    // in the file.
    const REFRESH: &str = "use mascc_stig_lang::names;\n\npub fn notice(kind: Kind, items: &[Item]) -> String {\n    let paths: Vec<String> = items.iter().map(|i| i.path.clone()).collect();\n    let what = mascc_stig_lang::names::update_what(paths.iter().map(|p| p.as_str()));\n    format!(\"{} {what}\", kind.as_str())\n}\n\npub fn targets(paths: &[String]) -> Vec<&str> {\n    paths.iter().map(|p| p.as_str()).collect()\n}\n";
    const REFRESH_MAIN: &str = "use mascc_stig_lang::names;\n\npub fn notice(kind: Kind, items: &[Item]) -> String {\n    let named_paths: Vec<String> = items.iter().map(|i| i.path.clone()).collect();\n    let what = update_of(&named_paths);\n    format!(\"{} {what}\", kind.as_str())\n}\n\npub fn targets(paths: &[String]) -> Vec<&str> {\n    paths.iter().map(|p| p.as_str()).collect()\n}\n\nfn update_of(paths: &[String]) -> &'static str {\n    mascc_stig_lang::names::update_what(paths.iter().map(|p| p.as_str()))\n}\n";
    const BRANCHES: [(&str, &str); 3] =
        [("src/branches.rs", "use mascc_stig_lang::names;"), ("src/branches.rs", "    let s = kind.as_str();"), ("src/branches.rs", "    let n = paths.iter().count();")];

    #[test]
    fn a_name_still_in_the_file_is_not_removed() {
        assert!(removed_names("src/refresh.rs", REFRESH, REFRESH_MAIN, true).is_empty(), "{:?}", removed_names("src/refresh.rs", REFRESH, REFRESH_MAIN, true));
        assert!(broken_refs("src/refresh.rs", REFRESH, REFRESH_MAIN, BRANCHES.iter().copied(), true).is_empty());
        // A name gone from the file is: `notice` renamed to `announce`, its calls too.
        let renamed = REFRESH_MAIN.replace("fn notice(", "fn announce(");
        let r: Vec<String> = removed_names("src/refresh.rs", REFRESH, &renamed, true).into_iter().map(|n| n.text).collect();
        assert_eq!(r, vec!["notice"]);
        let uses = [("src/branches.rs", "    let m = refresh::notice(k, &ps);")];
        assert_eq!(broken_refs("src/refresh.rs", REFRESH, &renamed, uses.iter().copied(), true).len(), 1);
        // A link renamed in one place and kept in another is not renamed.
        let before = "See [x](a.md#install).\n\nAnd [y](a.md#install).\n";
        let after = "See [x](a.md#setup).\n\nAnd [y](a.md#install).\n";
        assert!(removed_names("b.md", before, after, true).is_empty());
        assert_eq!(removed_names("b.md", before, &after.replace("(a.md#install)", "(a.md#setup)"), true).len(), 1);
    }

    #[test]
    fn in_code_only_a_definition_by_its_shape_is_removed() {
        let before = "pub const MAX_LIMIT: u32 = 3;\n\npub fn total(xs: &[u32]) -> u32 {\n    let acc = xs.iter().sum::<u32>();\n    acc.min(MAX_LIMIT)\n}\n";
        let after = "pub const MAX_TOTAL: u32 = 3;\n\npub fn total(xs: &[u32]) -> u32 {\n    let sum_all = xs.iter().sum::<u32>();\n    sum_all.min(MAX_TOTAL)\n}\n";
        assert_eq!(code_defs(before).into_iter().collect::<Vec<_>>(), vec!["MAX_LIMIT", "total"], "an indented `let` is a local, not a definition");
        let r: Vec<String> = removed_names("src/total.rs", before, after, false).into_iter().map(|n| n.text).collect();
        assert_eq!(r, vec!["MAX_LIMIT"]);
        let lines = [("src/b.rs", "    let cap = total::MAX_LIMIT * 2;"), ("src/b.rs", "    let acc = 0;"), ("src/b.rs", "    acc.min(cap)")];
        let b: Vec<(usize, String)> = broken_refs("src/total.rs", before, after, lines.iter().copied(), false).into_iter().map(|(i, n)| (i, n.text)).collect();
        assert_eq!(b, vec![(0, "MAX_LIMIT".to_string())]);
        // Without `pub`, only the file and its child modules can name it.
        let private = (before.replacen("pub const", "const", 1), after.replacen("pub const", "const", 1));
        assert!(broken_refs("src/total.rs", &private.0, &private.1, lines.iter().copied(), false).is_empty());
        let child = [("src/total/more.rs", "    let cap = super::MAX_LIMIT * 2;")];
        assert_eq!(broken_refs("src/total.rs", &private.0, &private.1, child.iter().copied(), false).len(), 1);
        // A word the file only uses (a crate path, a method) is never what another file refers to.
        assert!(broken_refs("src/refresh.rs", REFRESH, &REFRESH_MAIN.replace("mascc_stig_lang", "lang").replace("as_str", "as_ref"), BRANCHES.iter().copied(), false).is_empty());
    }

    #[test]
    fn what_to_update_depends_on_the_files() {
        assert_eq!(update_what(["src/a.py", "src/b.ts"]), "calls");
        assert_eq!(update_what(["docs/a.md", "notes.txt"]), "links and references");
        assert_eq!(update_what(["config/a.json"]), "uses of those settings");
        assert_eq!(update_what(["docs/a.md", "config/a.json"]), "references and uses of those settings");
        assert_eq!(update_what(["docs/a.md", "src/a.py"]), "calls and references");
    }

    #[test]
    fn nearness_and_headers() {
        let ins = &hunks("a.txt", "a\nb\nc\n", "a\nNEW\nb\nc\n")[0];
        assert_eq!(ins.old, (2, 1));
        assert_eq!(ins.header(), "@@ -1,0 +2,1 @@");
        assert!(ins.overlaps((1, 1)) && ins.overlaps((2, 2)) && !ins.overlaps((3, 3)));
        assert!(ins.near((5, 6), 3) && !ins.near((6, 6), 3));
        let del = &hunks("a.txt", "a\nb\nc\n", "a\nc\n")[0];
        assert_eq!(del.header(), "@@ -2,1 +2,0 @@");
        assert!(del.overlaps((2, 2)) && !del.overlaps((3, 3)));
    }

    #[test]
    fn an_item_of_an_impl_of_a_trait_names_the_trait_it_implements() {
        let text = "pub struct Flock(File);\n\nimpl Drop for Flock {\n    fn drop(&mut self) {\n        drop(x);\n    }\n}\n\nimpl<T: Ord> fmt::Display for Wrap<T> {\n    fn fmt(&self) {}\n}\n\nimpl Flock {\n    pub fn take() {}\n}\nimpl Eq for Flock {}\nfn after() {}\n";
        let ns = line_names("src/lock.rs", text);
        let def = |i: usize, w: &str| ns[i].iter().find(|n| n.def && n.text == w).unwrap_or_else(|| panic!("{w} on line {}: {:?}", i + 1, ns[i])).implements.clone();
        assert_eq!(def(3, "drop"), Some("Drop".into()));
        assert_eq!(def(9, "fmt"), Some("Display".into()));
        // An inherent impl, and what follows the blocks, are the file's own.
        assert_eq!(def(13, "take"), None);
        assert_eq!(def(16, "after"), None);
        // The call in the body is a reference, as before.
        assert!(ns[4].iter().any(|n| !n.def && n.text == "drop"));
    }

    #[test]
    fn an_impl_header_split_over_lines_still_names_its_trait() {
        let text = "impl<T> Drop for Guard<T>\nwhere\n    T: Send,\n{\n    fn drop(&mut self) {}\n}\nfn after() {}\nimpl<T>\n    fmt::Display for Wrap<T>\n{\n    fn fmt(&self) {}\n}\n";
        let ns = line_names("src/guard.rs", text);
        let def = |i: usize, w: &str| ns[i].iter().find(|n| n.def && n.text == w).unwrap_or_else(|| panic!("{w} on line {}: {:?}", i + 1, ns[i])).implements.clone();
        assert_eq!(def(4, "drop"), Some("Drop".into()));
        assert_eq!(def(6, "after"), None);
        assert_eq!(def(10, "fmt"), Some("Display".into()));
    }

    #[test]
    fn removing_an_item_of_a_trait_impl_removes_no_definition() {
        let before = "pub struct Flock;\n\nimpl Drop for Flock {\n    fn drop(&mut self) {\n    }\n}\n\npub fn take() {}\n";
        let after = "pub struct Flock;\n";
        let gone: Vec<String> = removed_names("src/lock.rs", before, after, false).into_iter().map(|n| n.text).collect();
        assert_eq!(gone, vec!["take"]);
        let broken = broken_refs("src/lock.rs", before, after, [("src/wait.rs", "    drop(x);"), ("src/wait.rs", "    take();")], false);
        assert_eq!(broken.iter().map(|(i, n)| (*i, n.text.as_str())).collect::<Vec<_>>(), vec![(1, "take")]);
    }

    #[test]
    fn a_definition_of_code_reaches_only_lines_of_its_language() {
        assert_eq!(language("src/a.rs").as_deref(), Some("rs"));
        assert_eq!(language("web/a.tsx"), language("web/b.js"));
        assert_eq!(language("sdk/python/x.pyi").as_deref(), Some("python"));
        assert_eq!(language("proto/board.proto"), None);
        assert_eq!(language("docs/a.md"), None);
        assert!(reaches("src/names.rs", "src/other.rs"));
        assert!(!reaches("src/names.rs", "sdk/python/tests/test_board.py"));
        assert!(!reaches("src/names.rs", "sdk/typescript/src/board.ts"));
        assert!(reaches("src/names.rs", "docs/names.md") && reaches("config/a.json", "src/a.py"));
        assert!(reaches("proto/board.proto", "sdk/python/board_pb2.py"));
        let before = "pub fn drop_all() {}\npub fn keep() {}\n";
        let after = "pub fn keep() {}\n";
        let lines = [("sdk/python/tests/test_board.py", "    fail = {'drop_all': True}"), ("web/a.ts", "  dropAll(drop_all());"), ("src/b.rs", "    drop_all();")];
        assert_eq!(broken_refs("src/a.rs", before, after, lines, false).into_iter().map(|(i, _)| i).collect::<Vec<_>>(), vec![2]);
    }
}
