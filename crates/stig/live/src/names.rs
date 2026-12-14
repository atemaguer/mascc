//! Live warnings judged by names (`warn.relevance: names`, and `auto` for a file without a parser; spec/policy.md).
//! The names rule is mascc-stig-lang's (`names`: only name-like words, by where they stand). A writer's
//! change to a text file concerns a recipient when:
//! - (a) the recipient read or changed the same file's changed lines, or lines within [`NEAR`] of them (compared in
//!   the version both started from; when the two started from different versions, a read or a change concerns it if
//!   it holds one of the lines the writer removed);
//! - (b) a line the recipient wrote, or read and then built on (a line it read within [`BUILT_ON`] lines of its own
//!   change to that file), in any file, refers to a name of the change (one the change removes, a definition it adds,
//!   or, when no name changed, a definition its lines keep); a definition of code only through lines of code of the same
//!   language, or of prose and settings (mascc-stig-lang's `reaches`);
//! - (c) the change adds a reference to a name the recipient's own change removes or renames (a link to the heading it
//!   renamed, a use of the key it moved): kind `write_skew`, the outgoing direction of the landing check.
//!
//! A match by name says only that the change may concern the recipient, and why; it never says that what the recipient
//! built is stale (spec/findings.md). Where a parser reads the file (`names` on Python, TypeScript, JavaScript), the
//! caller drops what the symbol judgement shows cannot matter. The verdict carries the hunks that concern the recipient
//! ([`ShownHunk`], at most [`MAX_SHOWN_HUNKS`], with [`CONTEXT`] lines around them) and why ([`WhyYou`]).

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use mascc_stig_check::RepoContext;
use mascc_stig_core::live::RowMode;
use mascc_stig_lang::livesymbols::{LiveSymbols, Party, TextChange};
use mascc_stig_lang::names::{file_kind, hunks, line_names, plain, reaches, refers, refs_of, render, sees, significant, FileKind, Name, Scope, TextHunk};
use mascc_stig_store::{SqliteStore, Store, StoreError, StoreResult};
use serde_json::{json, Value};

/// (a): lines within this many lines of a change concern an agent that read or changed them.
pub const NEAR: i64 = 3;
/// (b): a line the agent read counts as read and then built on when it is within this many lines of its own change
/// to the same file.
pub const BUILT_ON: i64 = 3;
/// A warning shows at most this many hunks; it says how many more there are.
pub const MAX_SHOWN_HUNKS: usize = 3;
/// Unchanged lines shown before and after a hunk.
pub const CONTEXT: usize = 2;
/// Files of one work looked at for its lines (b), and lines of one file.
const MAX_FILES: usize = 40;
const MAX_LINES_PER_FILE: usize = 400;

/// A word is too common in the repository to connect two changes when it is in at least this many text files…
pub const COMMON_MIN_FILES: usize = 20;
/// …and in more than this share of them (percent).
pub const COMMON_PERCENT: usize = 10;
/// The files of the main checkout's commit counted (the first ones by path), and the largest file read.
const COMMON_MAX_FILES: usize = 3000;
const COMMON_MAX_BYTES: i64 = 256 * 1024;
const META_COMMON: &str = "names:common";

fn store_err(e: impl std::fmt::Display) -> StoreError {
    StoreError::Other(e.to_string())
}

/// What names know of the repository, from the main checkout's commit (counted once per commit and kept in the
/// store's `meta` table): the words too common in it, and the traits it defines.
#[derive(Debug, Clone, Default)]
pub struct Common {
    words: HashSet<String>,
    /// The traits defined in its Rust files (lower case); None when not known (no repository, git can't tell).
    traits: Option<HashSet<String>>,
}

impl Common {
    pub fn has(&self, w: &str) -> bool {
        self.words.contains(w)
    }

    pub fn of(words: impl IntoIterator<Item = String>) -> Common {
        Common { words: words.into_iter().collect(), traits: None }
    }

    /// The same, knowing the traits the repository defines.
    pub fn with_traits(self, traits: impl IntoIterator<Item = String>) -> Common {
        Common { traits: Some(traits.into_iter().map(|t| t.to_lowercase()).collect()), ..self }
    }

    /// Is `n` a definition of something defined outside the repository: an item of an `impl Trait for Type` block
    /// whose trait neither the repository defines nor `text` (the writer's file as it is now: a trait it adds)?
    /// Such a definition (`fn drop` of `impl Drop for Flock`, `fn fmt` of `impl Display`) names the trait's item, which
    /// a call by that name (`drop(guard)`) does not reach: it links no one. Not known (no repository): it is not.
    pub fn foreign(&self, n: &Name, text: &str) -> bool {
        let (Some(t), Some(traits)) = (&n.implements, &self.traits) else { return false };
        !traits.contains(&t.to_lowercase()) && !defines_trait(text, t)
    }

    /// The common words and traits of the repository `ctx` (none without one, or when git can't tell).
    pub fn load(db: &SqliteStore, ctx: Option<&RepoContext>) -> Common {
        let Some(ctx) = ctx else { return Common::default() };
        let root = &ctx.repo.workspace_root;
        let Some(head) = mascc_stig_git::gitinfo::read_head(&ctx.repo).commit else { return Common::default() };
        let strings = |v: &Value, k: &str| -> Option<Vec<String>> { v.get(k)?.as_array().map(|a| a.iter().filter_map(|w| w.as_str().map(str::to_string)).collect()) };
        let mut words: Option<Vec<String>> = None;
        if let Ok(Some(t)) = db.get_meta(META_COMMON) {
            if let Ok(v) = serde_json::from_str::<Value>(&t) {
                if v.get("commit").and_then(Value::as_str) == Some(head.as_str()) {
                    if let Some(traits) = strings(&v, "traits") {
                        return Common::of(strings(&v, "words").unwrap_or_default()).with_traits(traits);
                    }
                    words = strings(&v, "words");
                }
            }
        }
        let mut words = words.unwrap_or_else(|| count_common(root, &head).unwrap_or_default().into_iter().collect());
        words.sort();
        let Some(mut traits) = defined_traits(root, &head) else { return Common::of(words) };
        traits.sort();
        traits.dedup();
        let _ = db.set_meta(META_COMMON, Some(&json!({ "commit": head, "words": words, "traits": traits }).to_string()));
        Common::of(words).with_traits(traits)
    }
}

/// Does `text` define the trait `t` (`trait T`, `pub trait T<..>`)?
fn defines_trait(text: &str, t: &str) -> bool {
    text.match_indices("trait ").any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let rest = text[i + 6..].trim_start();
        before.is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
            && rest.strip_prefix(t).is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}

/// The traits the Rust files of `commit` define (by `git grep`, every file); None when git fails.
fn defined_traits(root: &std::path::Path, commit: &str) -> Option<Vec<String>> {
    let args = ["grep", "-h", "-o", "-I", "-E", "(^|[^A-Za-z0-9_])trait[[:space:]]+[A-Za-z_][A-Za-z0-9_]*", commit, "--", "*.rs"];
    let out = match mascc_stig_git::git::git(root, &args) {
        Ok(o) => o,
        Err(e) if e.code == Some(1) => String::new(), // no match
        Err(_) => return None,
    };
    Some(out.lines().filter_map(|l| l.split_whitespace().last()).map(str::to_lowercase).collect())
}

/// The words in at least [`COMMON_MIN_FILES`] text files and more than [`COMMON_PERCENT`]% of the text files of
/// `commit`.
fn count_common(root: &std::path::Path, commit: &str) -> Option<HashSet<String>> {
    let list = mascc_stig_git::git::git_maybe(root, &["ls-tree", "-r", "--long", commit])?;
    let mut df: HashMap<String, usize> = HashMap::new();
    let mut files = 0usize;
    for line in list.lines().take(COMMON_MAX_FILES) {
        // <mode> SP <type> SP <oid> SP+ <size> TAB <path>
        let Some((meta, path)) = line.split_once('\t') else { continue };
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() < 4 || parts[1] != "blob" {
            continue;
        }
        if parts[3].parse::<i64>().map_or(true, |n| n > COMMON_MAX_BYTES) {
            continue;
        }
        let Some(text) = mascc_stig_git::batch::blob(root, parts[2]) else { continue };
        if text.contains('\0') {
            continue;
        }
        files += 1;
        let mut seen: HashSet<String> = HashSet::new();
        for ns in line_names(path, &text) {
            for n in ns {
                seen.insert(n.key());
            }
        }
        for w in seen {
            *df.entry(w).or_default() += 1;
        }
    }
    Some(df.into_iter().filter(|(_, n)| *n >= COMMON_MIN_FILES && n * 100 > files * COMMON_PERCENT).map(|(w, _)| w).collect())
}

/// A party's change to a file, and its hunks.
pub type Change = Rc<(TextChange, Vec<TextHunk>)>;
/// A read: its lines (None: the whole file) and the version it saw.
type Read = (Option<(i64, i64)>, Option<String>);

/// A line of the recipient that names compare with a change: one it wrote (`wrote`), or one it read and then built on;
/// with its references (the names rule).
#[derive(Debug, Clone)]
pub struct UseLine {
    pub path: String,
    pub line: i64,
    pub text: String,
    pub wrote: bool,
    pub refs: Vec<Name>,
}

/// A definition the recipient's own change removes or renames away (a heading's anchor, a key): what (c) looks for.
#[derive(Debug, Clone)]
pub struct RemovedDef {
    pub path: String,
    /// Its lines in the recipient's base version.
    pub lines: (i64, i64),
    pub name: Name,
    /// The definitions the file has in the recipient's copy now: a reference that meets one of them still resolves.
    pub present: Rc<Vec<Name>>,
}

/// Why a change concerns the recipient: which of its reads and written lines it touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhyYou {
    pub path: String,
    pub lines: (i64, i64),
    /// `read` (it read these lines of the changed file), `wrote` (it changed them), `uses` (a line it wrote refers to
    /// a name of the change), `read-uses` (a line it read and then built on refers to one), `removes` (its own change
    /// removes the name the change adds a reference to: lines are the recipient's, in its base version).
    pub how: &'static str,
    /// The name.
    pub word: Option<String>,
    /// What the change does to the name: `removes`, `adds` or `keeps` (a value changed).
    pub change: Option<&'static str>,
}

impl WhyYou {
    pub fn to_json(&self) -> Value {
        json!({ "path": self.path, "lines": [self.lines.0, self.lines.1], "how": self.how, "word": self.word })
    }
}

/// A hunk a warning shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownHunk {
    pub path: String,
    pub header: String,
    pub lines: Vec<String>,
}

impl ShownHunk {
    pub fn from_json(v: &Value) -> Option<ShownHunk> {
        Some(ShownHunk {
            path: v.get("path")?.as_str()?.to_string(),
            header: v.get("header")?.as_str()?.to_string(),
            lines: v.get("lines")?.as_array()?.iter().filter_map(|l| l.as_str().map(str::to_string)).collect(),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({ "path": self.path, "header": self.header, "lines": self.lines })
    }
}

/// What names make of a writer's change to one file, for one recipient.
#[derive(Debug, Clone)]
pub struct NamesVerdict {
    /// `ww` when the recipient changed the same lines (or lines near them), `write_skew` when the change adds
    /// references to a name the recipient's change removes (c), else `stale_read`.
    pub kind: &'static str,
    pub severity: &'static str,
    pub why: Vec<WhyYou>,
    pub hunks: Vec<ShownHunk>,
    /// Hunks of the change not shown (the others that concern it, and those that do not).
    pub more_hunks: usize,
    /// The names the concerning hunks lose and gain: those that matched this recipient first, then the others in
    /// alphabetical order.
    pub gone: Vec<String>,
    pub came: Vec<String>,
    /// When no name changed (a value did): the definitions of the changed lines.
    pub kept: Vec<String>,
    /// The writer's lines it concerns (old version; for `write_skew`, the new lines with the references), and the
    /// recipient's lines in the same file.
    pub theirs: Option<(i64, i64)>,
    pub mine: Option<(i64, i64)>,
    /// A `ww` where the recipient changed some of the very lines the change changed (not only lines near them): a
    /// same-lines conflict, whoever integrates second resolves it (the message says so, as a `ww` judged by lines).
    pub same_lines: bool,
    /// What identifies this verdict (the file, the hunks, the reasons): the same one is not queued twice.
    pub sig: String,
}

/// The outcome of a judgement.
/// A tool whose reads are a search's hits, not a file opened: Grep (content mode records its matching lines) and Glob.
pub fn is_search_tool(tool: Option<&str>) -> bool {
    matches!(tool, Some("Grep" | "Glob"))
}

#[derive(Debug, Clone)]
pub enum Judged {
    /// The texts are not known: judge by lines.
    NoText,
    /// The change does not concern the recipient.
    Clear,
    Concerned(Box<NamesVerdict>),
}

/// One hook call's names work: changes and lines by party, computed once.
#[derive(Default)]
pub struct NamesCache {
    pub common: Common,
    changes: HashMap<(i64, String), Option<Change>>,
    lines: HashMap<i64, Rc<Vec<UseLine>>>,
    removed: HashMap<i64, Rc<Vec<RemovedDef>>>,
}

fn sev_rank(s: &str) -> u8 {
    crate::live::sev_rank(s)
}

fn max_sev(a: &'static str, b: &'static str) -> &'static str {
    if sev_rank(a) >= sev_rank(b) {
        a
    } else {
        b
    }
}

impl NamesCache {
    pub fn new(common: Common) -> NamesCache {
        NamesCache { common, ..NamesCache::default() }
    }

    /// A party's change to a file, and its hunks.
    pub fn change(&mut self, sym: &mut LiveSymbols, rid: i64, path: &str, p: &Party) -> StoreResult<Option<Change>> {
        let key = (p.txn_id, path.to_string());
        if let Some(c) = self.changes.get(&key) {
            return Ok(c.clone());
        }
        let c = sym.text_change(rid, path, p).map_err(store_err)?.map(|tc| {
            let hs = hunks(path, &tc.base, &tc.now);
            Rc::new((tc, hs))
        });
        self.changes.insert(key, c.clone());
        Ok(c)
    }

    fn written_files(sym: &mut LiveSymbols, p: &Party) -> StoreResult<Vec<String>> {
        let mut files: Vec<String> = Vec::new();
        for w in sym.store().file_writes(p.txn_id).map_err(store_err)? {
            if !files.contains(&w.path) {
                files.push(w.path);
            }
        }
        files.truncate(MAX_FILES);
        Ok(files)
    }

    /// The lines of a party that a change's names are compared with: the lines it wrote (in its copy now), and the
    /// lines it read within [`BUILT_ON`] lines of its own change to the same file (in the version it read).
    pub fn lines(&mut self, sym: &mut LiveSymbols, p: &Party) -> StoreResult<Rc<Vec<UseLine>>> {
        if let Some(l) = self.lines.get(&p.txn_id) {
            return Ok(l.clone());
        }
        let mut out = Vec::new();
        for f in Self::written_files(sym, p)? {
            let Some(rid) = sym.store().file_resource(&f).map_err(store_err)? else { continue };
            let Some(ch) = self.change(sym, rid, &f, p)? else { continue };
            let (tc, hs) = &*ch;
            let mut n = 0;
            let add = |out: &mut Vec<UseLine>, line: i64, text: &str, wrote: bool| {
                let refs = refs_of(&f, text);
                if !refs.is_empty() {
                    out.push(UseLine { path: f.clone(), line, text: text.to_string(), wrote, refs });
                }
            };
            for h in hs {
                let Some((a, _)) = h.new else { continue };
                for (k, t) in h.added.iter().enumerate() {
                    if n < MAX_LINES_PER_FILE && !t.trim().is_empty() {
                        add(&mut out, a + k as i64, t, true);
                        n += 1;
                    }
                }
            }
            let base: Vec<&str> = tc.base.split('\n').collect();
            let mut seen: HashSet<i64> = HashSet::new();
            for acc in sym.store().accesses(p.txn_id, rid).map_err(store_err)? {
                if acc.mode != RowMode::Read || acc.version_before.as_deref() != Some(tc.base_oid.as_str()) {
                    continue;
                }
                let (s, e) = match (acc.line_start, acc.line_end) {
                    (Some(s), Some(e)) => (s as i64, e as i64),
                    _ => (1, base.len() as i64),
                };
                for h in hs {
                    let (ha, hb) = h.old_span();
                    for l in s.max(ha - BUILT_ON)..=e.min(hb + BUILT_ON) {
                        if n >= MAX_LINES_PER_FILE || l < 1 || !seen.insert(l) {
                            continue;
                        }
                        // The lines it replaced are not what it built on: they are gone from its copy.
                        if h.overlaps((l, l)) && h.old.1 >= h.old.0 {
                            continue;
                        }
                        if let Some(t) = base.get((l - 1) as usize).filter(|t| !t.trim().is_empty()) {
                            add(&mut out, l, t, false);
                            n += 1;
                        }
                    }
                }
            }
        }
        let out = Rc::new(out);
        self.lines.insert(p.txn_id, out.clone());
        Ok(out)
    }

    /// The definitions a party's change removes or renames away and does not define again in the same file.
    pub fn removed(&mut self, sym: &mut LiveSymbols, p: &Party) -> StoreResult<Rc<Vec<RemovedDef>>> {
        if let Some(r) = self.removed.get(&p.txn_id) {
            return Ok(r.clone());
        }
        let mut out = Vec::new();
        for f in Self::written_files(sym, p)? {
            let Some(rid) = sym.store().file_resource(&f).map_err(store_err)? else { continue };
            let Some(ch) = self.change(sym, rid, &f, p)? else { continue };
            let (tc, hs) = &*ch;
            let present: Rc<Vec<Name>> = Rc::new(line_names(&f, &tc.now).into_iter().flatten().filter(|n| n.def).collect());
            let now: HashSet<String> = present.iter().map(Name::key).collect();
            for h in hs {
                // A local variable, a type or a method of the language: no other line refers to it as this one.
                // Nor the item of a trait the repository does not define (`fn drop` of `impl Drop`).
                for d in h.removed_defs().filter(|d| d.scope != Scope::Block && significant(d) && !self.common.foreign(d, &tc.base)) {
                    if !now.contains(&d.key()) && !out.iter().any(|x: &RemovedDef| x.path == f && x.name.key() == d.key()) {
                        out.push(RemovedDef { path: f.clone(), lines: h.old_span(), name: d.clone(), present: present.clone() });
                    }
                }
            }
        }
        let out = Rc::new(out);
        self.removed.insert(p.txn_id, out.clone());
        Ok(out)
    }

    /// Judge the writer's change to `path` for the recipient. `same_file`: the recipient has accesses to the file
    /// itself, so (a) applies.
    pub fn judge(&mut self, sym: &mut LiveSymbols, rid: i64, path: &str, writer: &Party, recipient: &Party, same_file: bool) -> StoreResult<Judged> {
        let Some(wc) = self.change(sym, rid, path, writer)? else { return Ok(Judged::NoText) };
        let (tc, hs) = &*wc;
        if hs.is_empty() {
            return Ok(Judged::Clear);
        }
        let store = sym.store();
        // (a) the recipient's accesses to the file, and its own change to it.
        let mut reads: Vec<Read> = Vec::new();
        let mut mine_change: Option<Change> = None;
        // The recipient knows the file only from searches (a Grep's hits, a Glob), never opened or wrote it: weaker
        // evidence than a read, so a stale read of it is at most medium (in real use, ~15 high stale reads per worker on
        // files it had only searched).
        let mut searched_only = false;
        if same_file {
            let rows = store.accesses(recipient.txn_id, rid).map_err(store_err)?;
            searched_only = !rows.is_empty() && rows.iter().all(|a| a.mode == RowMode::Read && is_search_tool(a.tool_name.as_deref()));
            for a in &rows {
                if a.mode == RowMode::Read {
                    let r = match (a.line_start, a.line_end) {
                        (Some(s), Some(e)) => Some((s as i64, e as i64)),
                        _ => None,
                    };
                    reads.push((r, a.version_before.clone()));
                }
            }
            if rows.iter().any(|a| a.mode == RowMode::Write) {
                mine_change = self.change(sym, rid, path, recipient)?;
            }
        }
        let recipient_writes = !store.file_writes(recipient.txn_id).map_err(store_err)?.is_empty();
        let uses = self.lines(sym, recipient)?;
        let removed = self.removed(sym, recipient)?;
        let common = self.common.clone();
        let is_common = |w: &str| common.has(w);
        let foreign = |n: &Name| common.foreign(n, &tc.now);
        let mut kind = "stale_read";
        let mut severity: &'static str = "low";
        let mut why: Vec<WhyYou> = Vec::new();
        let mut matched: Vec<&TextHunk> = Vec::new();
        let mut matched_names: HashSet<String> = HashSet::new();
        let mut mine: Option<(i64, i64)> = None;
        let mut theirs_new: Option<(i64, i64)> = None;
        let mut same_lines = false;
        let removed_lines = |h: &TextHunk| -> Vec<String> { h.removed.iter().map(|l| l.trim().to_string()).filter(|l| l.chars().count() >= 3).collect() };
        for h in hs {
            let mut hit = false;
            // (a) writes: the recipient changed the same lines, or lines near them.
            if let Some(mc) = &mine_change {
                let (rtc, rhs) = &**mc;
                for rh in rhs {
                    let same_base = rtc.base_oid == tc.base_oid;
                    let (over, near) = if same_base {
                        (h.overlaps(rh.old_span()), h.near(rh.old_span(), NEAR))
                    } else {
                        let gone = removed_lines(h);
                        (rh.removed.iter().any(|l| gone.contains(&l.trim().to_string())), false)
                    };
                    if over || near {
                        hit = true;
                        same_lines |= over;
                        if kind == "stale_read" {
                            kind = "ww";
                        }
                        severity = max_sev(severity, if over { "high" } else { "medium" });
                        let r = rh.new.unwrap_or(rh.old_span());
                        mine.get_or_insert(r);
                        push_why(&mut why, WhyYou { path: path.to_string(), lines: r, how: "wrote", word: None, change: None });
                    }
                }
            }
            // (a) reads.
            for (r, vb) in &reads {
                let range = r.unwrap_or((1, i64::MAX));
                let (over, near) = if vb.as_deref() == Some(tc.base_oid.as_str()) {
                    (h.overlaps(range), h.near(range, NEAR))
                } else {
                    let gone = removed_lines(h);
                    let text = match vb {
                        Some(v) => sym.version_text(v, rid, path).map_err(store_err)?,
                        None => None,
                    };
                    let hit = text.is_some_and(|t| {
                        let ls: Vec<&str> = t.split('\n').collect();
                        let (s, e) = (range.0.max(1) as usize, (range.1.max(0) as usize).min(ls.len()));
                        s <= e && ls[s - 1..e].iter().any(|l| gone.contains(&l.trim().to_string()))
                    });
                    (hit, false)
                };
                if over || near {
                    hit = true;
                    severity = max_sev(severity, if over { if recipient_writes { "high" } else { "medium" } } else { "low" });
                    let shown = r.unwrap_or(h.old_span());
                    mine.get_or_insert(shown);
                    push_why(&mut why, WhyYou { path: path.to_string(), lines: shown, how: "read", word: None, change: None });
                }
            }
            // (b) names: a line of the recipient's refers to a name of the change.
            // Not a definition of something outside the repository (`fn drop` of `impl Drop for Flock`).
            let ns: Vec<&Name> = h.names_but(&|n: &Name| is_common(&n.key()) || foreign(n));
            if !ns.is_empty() {
                for u in uses.iter() {
                    // Its own copy of the same lines is (a)'s.
                    if same_file && u.path == path && mine_change.as_ref().is_some_and(|m| m.0.base_oid == tc.base_oid) && h.near((u.line, u.line), 0) {
                        continue;
                    }
                    // A definition seen only in its own file (a Rust item without `pub`) concerns only that file's lines; a
                    // definition of code only lines of its language (a Python string `'drop'` is not Rust's `fn drop`);
                    // a plain word of code (`delete`, `inbox`) named in prose is not a use of it (as for keys, the
                    // landing check's text rule).
                    if !reaches(path, &u.path) {
                        continue;
                    }
                    let prose = matches!(file_kind(&u.path), FileKind::Markdown | FileKind::Text);
                    let Some(n) = ns.iter().find(|n| {
                        (n.scope != Scope::File || sees(path, &u.path)) && !(prose && h.kind == FileKind::Code && plain(n)) && u.refs.iter().any(|r| refers(r, n))
                    }) else {
                        continue;
                    };
                    hit = true;
                    let gone = h.gone.contains(*n);
                    let s = match (u.wrote, gone) {
                        (true, true) => "high",
                        (true, false) | (false, true) => "medium",
                        (false, false) => "low",
                    };
                    severity = max_sev(severity, s);
                    matched_names.insert(n.key());
                    let change = if gone { "removes" } else if h.came.contains(*n) { "adds" } else { "keeps" };
                    push_why(&mut why, WhyYou { path: u.path.clone(), lines: (u.line, u.line), how: if u.wrote { "uses" } else { "read-uses" }, word: Some(n.text.clone()), change: Some(change) });
                }
            }
            // (c) the change adds a reference to a name the recipient's change removes.
            for r in h.added_refs() {
                if h.generated || is_common(&r.key()) || !significant(r) {
                    continue;
                }
                let Some(d) = removed.iter().find(|d| (d.name.scope != Scope::File || sees(&d.path, path)) && reaches(&d.path, path) && refers(r, &d.name) && !d.present.iter().any(|p| refers(r, p))) else { continue };
                hit = true;
                kind = "write_skew";
                severity = max_sev(severity, "high");
                matched_names.insert(r.key());
                if let Some(nw) = h.new {
                    theirs_new = Some(theirs_new.map_or(nw, |(a, b)| (a.min(nw.0), b.max(nw.1))));
                }
                push_why(&mut why, WhyYou { path: d.path.clone(), lines: d.lines, how: "removes", word: Some(r.text.clone()), change: Some("adds") });
            }
            if hit {
                matched.push(h);
            }
        }
        if matched.is_empty() {
            return Ok(Judged::Clear);
        }
        // The strongest reasons first: what would break, written lines, then reads.
        why.sort_by_key(|w| match w.how {
            "removes" => 0,
            "wrote" => 1,
            "uses" => 2,
            "read" => 3,
            _ => 4,
        });
        let shown: Vec<ShownHunk> = matched
            .iter()
            .take(MAX_SHOWN_HUNKS)
            .map(|h| {
                let (header, lines) = render(h, &tc.base, CONTEXT);
                ShownHunk { path: path.to_string(), header, lines }
            })
            .collect();
        // The names that matched this recipient first, then the others alphabetically.
        let order = |v: &mut Vec<String>| {
            v.sort_by_key(|w| (!matched_names.contains(&w.to_lowercase()), w.to_lowercase()));
        };
        let mut gone: Vec<String> = Vec::new();
        let mut came: Vec<String> = Vec::new();
        let mut kept: Vec<String> = Vec::new();
        let add = |v: &mut Vec<String>, n: &Name| {
            if !is_common(&n.key()) && n.scope != Scope::Block && significant(n) && !v.contains(&n.text) {
                v.push(n.text.clone());
            }
        };
        for h in &matched {
            let (g, c) = (gone.len(), came.len());
            h.gone.iter().for_each(|n| add(&mut gone, n));
            h.came.iter().for_each(|n| add(&mut came, n));
            // No name it shows changed (a value did, or only locals and types): the definitions its lines keep.
            if gone.len() == g && came.len() == c {
                h.kept.iter().filter(|n| n.def).for_each(|n| add(&mut kept, n));
            }
        }
        order(&mut gone);
        order(&mut came);
        order(&mut kept);
        let theirs = if kind == "write_skew" {
            theirs_new
        } else {
            let a = matched.iter().map(|h| h.old_span().0).min().unwrap_or(1);
            let b = matched.iter().map(|h| h.old_span().1).max().unwrap_or(a);
            Some((a, b))
        };
        let mut key = format!("{path}\n");
        for h in &matched {
            key.push_str(&format!("{}\n{}\n", h.removed.join("\n"), h.added.join("\n")));
        }
        for w in &why {
            key.push_str(&format!("{}:{}:{}\n", w.path, w.how, w.word.as_deref().unwrap_or("")));
        }
        if searched_only && kind == "stale_read" && severity == "high" {
            severity = "medium";
        }
        Ok(Judged::Concerned(Box::new(NamesVerdict {
            kind,
            severity,
            more_hunks: hs.len() - shown.len(),
            hunks: shown,
            why,
            gone,
            came,
            kept,
            theirs,
            mine,
            same_lines: same_lines && kind == "ww",
            sig: mascc_stig_core::home::sha1_hex(key.as_bytes())[..16].to_string(),
        })))
    }
}

/// Keep the reasons short: one per (path, how, word), at most 6.
fn push_why(why: &mut Vec<WhyYou>, w: WhyYou) {
    if why.len() >= 6 || why.iter().any(|x| x.path == w.path && x.how == w.how && x.word == w.word) {
        return;
    }
    why.push(w);
}

/// `line 3`, `lines 3–5`.
fn range_text((a, b): (i64, i64)) -> String {
    if a >= b {
        format!("line {a}")
    } else {
        format!("lines {a}–{b}")
    }
}

fn quoted(ws: &[String], n: usize) -> String {
    let mut s = ws.iter().take(n).map(|w| format!("`{w}`")).collect::<Vec<_>>().join(", ");
    if ws.len() > n {
        s.push_str(&format!(" and {} more", ws.len() - n));
    }
    s
}

/// The first line of a names warning: what changed, and why it may concern the recipient.
pub fn message(path: &str, from: &str, v: &NamesVerdict) -> String {
    if v.kind == "write_skew" {
        let refs: Vec<String> = v.why.iter().filter(|w| w.how == "removes").filter_map(|w| w.word.clone()).collect();
        let at = v.theirs.map(range_text).unwrap_or_else(|| "lines".into());
        let mine: Vec<String> = v.why.iter().filter(|w| w.how == "removes").take(2).map(|w| format!("{} {}", w.path, range_text(w.lines))).collect();
        return format!(
            "{path}: {from} added {at} in their uncommitted work, with {} to {}, which your change removes or renames ({}). When both land, {} will break: tell them, or keep the old name.",
            if refs.len() == 1 { "a reference" } else { "references" },
            quoted(&refs, 3),
            mine.join("; "),
            if refs.len() == 1 { "that reference" } else { "those references" }
        );
    }
    let at = v.theirs.map(range_text).unwrap_or_else(|| "the file".into());
    let mut words = Vec::new();
    if !v.gone.is_empty() {
        words.push(format!("removes {}", quoted(&v.gone, 3)));
    }
    if !v.came.is_empty() {
        words.push(format!("adds {}", quoted(&v.came, 3)));
    }
    if words.is_empty() && !v.kept.is_empty() {
        words.push(format!("on lines with {}", quoted(&v.kept, 3)));
    }
    let words = if words.is_empty() { String::new() } else { format!(" ({})", words.join("; ")) };
    let mut you: Vec<String> = Vec::new();
    for w in v.why.iter().take(2) {
        you.push(match w.how {
            "wrote" => format!("you changed {} of it", range_text(w.lines)),
            "read" => format!("you read {} of it", range_text(w.lines)),
            "uses" => format!("your {} line {} refers to `{}`", w.path, w.lines.0, w.word.as_deref().unwrap_or("")),
            _ => format!("your {} line {} (you read it, then changed that file) refers to `{}`", w.path, w.lines.0, w.word.as_deref().unwrap_or("")),
        });
    }
    let you = match you.len() {
        0 => String::new(),
        _ => {
            let s = you.join("; ");
            let mut c = s.chars();
            format!(" {}{}.", c.next().map(|x| x.to_uppercase().collect::<String>()).unwrap_or_default(), c.as_str())
        }
    };
    // The same lines changed by both: the verdict a `ww` judged by lines gives (one clash, one verdict, whatever the
    // precision it was judged at: a work of another host under `sync.content: metadata` is judged by lines alone).
    let verdict = if v.same_lines { format!(" {}", crate::live::WW_TODO) } else { String::new() };
    format!("{path}: {from} changed {at} in their uncommitted work{words}.{you}{verdict}")
}

/// The detail JSON of a names warning.
pub fn detail(v: &NamesVerdict, source_workspace: Option<&str>) -> Value {
    let range = |r: Option<(i64, i64)>| r.map(|(a, b)| json!([a, b])).unwrap_or(Value::Null);
    let mut d = json!({
        "precision": "names", "relevant": true, "reason": "names", "source_workspace": source_workspace,
        "mine": range(v.mine), "theirs": range(v.theirs), "words": v.gone.iter().chain(v.came.iter()).chain(v.kept.iter()).collect::<Vec<_>>(),
        "why": v.why.iter().map(WhyYou::to_json).collect::<Vec<_>>(),
        "hunks": v.hunks.iter().map(ShownHunk::to_json).collect::<Vec<_>>(), "more_hunks": v.more_hunks, "sig": v.sig,
    });
    if v.kind == "write_skew" {
        d["direction"] = json!("outgoing");
    }
    d
}

/// Was a warning with this signature already queued for the recipient session from that source work?
pub fn already(db: &SqliteStore, recipient: &str, source_txn: Option<i64>, sig: &str) -> StoreResult<bool> {
    Ok(db
        .one::<i64>(
            "SELECT 1 FROM notification WHERE recipient_session = ? AND source_txn IS ? AND json_extract(detail_json, '$.sig') = ? LIMIT 1",
            mascc_stig_store::rusqlite::params![recipient, source_txn, sig],
        )?
        .is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_says_what_changed_and_why_you() {
        let v = NamesVerdict {
            kind: "stale_read",
            severity: "high",
            why: vec![WhyYou { path: "README.md".into(), lines: (14, 14), how: "uses", word: Some("#install".into()), change: Some("removes") }],
            hunks: vec![],
            more_hunks: 0,
            gone: vec!["#install".into()],
            came: vec!["#setup".into()],
            kept: vec![],
            theirs: Some((3, 3)),
            mine: None,
            same_lines: false,
            sig: "x".into(),
        };
        assert_eq!(
            message("docs/guide.md", "agent bob (workspace b, branch b)", &v),
            "docs/guide.md: agent bob (workspace b, branch b) changed line 3 in their uncommitted work (removes `#install`; adds `#setup`). Your README.md line 14 refers to `#install`."
        );
        let skew = NamesVerdict {
            kind: "write_skew",
            why: vec![WhyYou { path: "docs/guide.md".into(), lines: (5, 5), how: "removes", word: Some("#install".into()), change: Some("adds") }],
            theirs: Some((7, 7)),
            ..v
        };
        assert_eq!(
            message("README.md", "bob", &skew),
            "README.md: bob added line 7 in their uncommitted work, with a reference to `#install`, which your change removes or renames (docs/guide.md line 5). When both land, that reference will break: tell them, or keep the old name."
        );
        // The same lines changed by both: the verdict of a `ww` judged by lines.
        let ww = NamesVerdict {
            kind: "ww",
            why: vec![WhyYou { path: "src/x.txt".into(), lines: (10, 20), how: "wrote", word: None, change: None }],
            gone: vec![],
            came: vec![],
            theirs: Some((10, 20)),
            same_lines: true,
            ..skew
        };
        assert_eq!(
            message("src/x.txt", "alice", &ww),
            "src/x.txt: alice changed lines 10–20 in their uncommitted work. You changed lines 10–20 of it. Whoever integrates second will have to resolve a conflict there; keep your change minimal, or coordinate."
        );
    }

    #[test]
    fn an_item_of_a_trait_the_repository_does_not_define_is_foreign() {
        let ns = line_names("src/a.rs", "impl Drop for A {\n    fn drop(&mut self) {}\n}\nimpl Store for A {\n    fn close(&mut self) {}\n}\nfn drop() {}\n");
        let (drop_impl, close, drop_free) = (&ns[1][0], &ns[4][0], &ns[6][0]);
        let c = Common::of([]).with_traits(["Store".to_string()]);
        assert!(c.foreign(drop_impl, "") && !c.foreign(close, "") && !c.foreign(drop_free, ""));
        // A trait the writer's file adds is the repository's too.
        assert!(!c.foreign(drop_impl, "pub trait Drop<T> {}\n"));
        assert!(c.foreign(drop_impl, "pub trait DropAll {}\n"));
        // Not known (no repository): nothing is.
        assert!(!Common::of([]).foreign(drop_impl, ""));
    }
}
