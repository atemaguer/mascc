//! `mascc diff --uncommitted` and the uncommitted reads (the live half; mascc-stig-check's peek.rs has the landing
//! check's half):
//! - look: for each other open work that changes the file or symbol, who it is, its state, when it changed,
//!   whether its tests last passed, and its current text, read from its workspace. Nothing is modified there.
//! - record: a look with `mascc diff` is a `peek` row of source 'command' and nothing more (a `peeked` event): looking
//!   is not depending, so it makes no dependency, orders no landing and is no read of the peer's version. A real read
//!   of the peer's version (the SDK's `read`, or a Read of the file inside the peer's workspace) is a `peek` row of
//!   source 'read', with an access (mode 'peek') that has the peer's version id: a dirty read.
//! - depend: when the agent later writes code that uses a symbol it read (source 'read') or a warning showed it
//!   (source 'warning'), its work depends on the peer's (`peek_dep`), and the agent is warned when the peer changes
//!   that symbol again or drops its work.
//! - implicit peek: a delivered warning that shows a peer's code for a symbol is recorded as a peek of it (source
//!   'warning').
//!
//! The hook records a look it sees in a shell command without git: the peers' changed files come from their recorded
//! writes, compared with the agent's own copy. The command and the SDK also ask git.

use mascc_stig_core::Workspace;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use indexmap::{IndexMap, IndexSet};
use mascc_stig_check::peek::work_name;
use mascc_stig_check::RepoContext;
use mascc_stig_core::types::{AccessMode, CallEnd, CallPre, ResourceKey};
use mascc_stig_core::{AccessRecord, NewNotification, NotificationRow, TxnRow};
use mascc_stig_git::git::{blob_at, blob_bytes, git_maybe, rev_parse};
use mascc_stig_git::gitinfo::read_ref;
use mascc_stig_git::target::{integration_target, TargetHints};
use mascc_stig_lang::js::{posix, utf16_cmp, utf16_len};
use mascc_stig_lang::livesymbols::{contracts, inserted_text, symbol_diff, ChangeKind, Contract, Status};
use mascc_stig_lang::parse::lang_for;
use mascc_stig_lang::references::{NameRefs, Resolution};
use mascc_stig_store::rusqlite::{params, OptionalExtension};
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::{json, Map, Value};

use crate::live::{code_warning, Lead, ShownCode};
use crate::util::{other, read_text, rows, stringify, PeerFiles};

/// Another work as peek shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerWork {
    /// None when the store couldn't be read (the command lists the local workspaces instead).
    pub txn_id: Option<i64>,
    pub workspace: Workspace,
    pub branch: Option<String>,
    /// "agent t3 (workspace wt-t3, branch t3)".
    pub who: String,
}

/// Test only (`MASCC_TEST_NEWS_DELAY_MS`, spec/hooks.md §7): a peer's file is news until the peer's newest recorded
/// write to it is the delay old; until then a look does not see the peer's version of it (as if the peer had not
/// changed it yet). A file the peer changed without a recorded write can't be dated, and is seen at once.
fn hide_young(db: &SqliteStore, txn_id: i64, workspace: &Workspace, files: &mut IndexSet<String>) -> StoreResult<()> {
    let delay = mascc_stig_core::clock::news_delay_ms();
    if delay <= 0 || files.is_empty() {
        return Ok(());
    }
    let since = mascc_stig_core::clock::now_ms().saturating_sub(delay);
    let young: Vec<String> = rows(
        db,
        "SELECT DISTINCT r.path FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
          WHERE c.txn_id = ? AND a.mode = 'write' AND r.kind = 'file' AND r.scope = 'repo' AND (a.workspace_id IS NULL OR a.workspace_id = ?)
            AND COALESCE(c.ts_post, c.ts_pre) > ?",
        params![txn_id, workspace.id, since],
        |r| r.get(0),
    )?;
    for f in young {
        files.shift_remove(&f);
    }
    Ok(())
}

/// The work's last green boundary, and whether it came after its last change.
#[derive(Debug, Clone, PartialEq)]
pub struct Green {
    pub at: i64,
    pub command: Option<String>,
    pub after_last_change: bool,
}

/// One other work's version of the file or symbol.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerVersion {
    pub work: PeerWork,
    pub green: Option<Green>,
    pub path: String,
    /// The symbol shown (None: the whole file).
    pub symbol: Option<String>,
    /// The symbol was renamed in their version: its old name.
    pub renamed_from: Option<String>,
    /// 'uncommitted', 'committed, not landed', or None when git wasn't asked.
    pub state: Option<&'static str>,
    pub changed_at: Option<f64>,
    /// The text shown: the file's, or the symbol's. None: they deleted the file (or removed the symbol).
    pub text: Option<String>,
    pub lines: Option<[usize; 2]>,
    pub file_text: Option<String>,
    pub version: Option<String>,
    /// Another user's work whose code the reader may not see (`warn.other_users: names`): only its file and symbol.
    pub private: bool,
    /// A work whose text is not here (attached with no directory: its host reports blob ids and changed lines, its
    /// text is in its sandbox): the lines it changed, in its version; `text` and `file_text` are None.
    pub changed_lines: Option<Vec<[usize; 2]>>,
}

impl PeerVersion {
    /// The object `mascc diff --json` writes (the TypeScript build's key order).
    pub fn to_json(&self) -> Map<String, Value> {
        let mut o = Map::new();
        o.insert("work".into(), json!({ "txnId": self.work.txn_id, "workspace": self.work.workspace.locator, "branch": self.work.branch, "who": self.work.who }));
        o.insert(
            "green".into(),
            match &self.green {
                Some(g) => json!({ "at": g.at, "command": g.command, "afterLastChange": g.after_last_change }),
                None => Value::Null,
            },
        );
        o.insert("path".into(), json!(self.path));
        o.insert("symbol".into(), json!(self.symbol));
        if let Some(r) = &self.renamed_from {
            o.insert("renamedFrom".into(), json!(r));
        }
        o.insert("state".into(), json!(self.state));
        o.insert("changedAt".into(), self.changed_at.map(mascc_stig_core::json::num).unwrap_or(Value::Null));
        o.insert("text".into(), json!(self.text));
        o.insert("lines".into(), self.lines.map(|[a, b]| json!([a, b])).unwrap_or(Value::Null));
        o.insert("fileText".into(), json!(self.file_text));
        o.insert("version".into(), json!(self.version));
        if let Some(l) = &self.changed_lines {
            o.insert("precision".into(), json!("lines"));
            o.insert("changedLines".into(), json!(l));
        }
        if self.private {
            o.insert("private".into(), json!(true));
        }
        o
    }
}

/// What a look found.
#[derive(Debug, Clone, PartialEq)]
pub struct UncommittedRead {
    pub target: String,
    /// "path" | "symbol".
    pub kind: &'static str,
    pub path: Option<String>,
    pub peers: Vec<PeerVersion>,
    /// A path only, with git: the other works that wrote the file but whose copy of it is the integration branch's
    /// now (a change undone, or one the branch has too). Nothing to account for, and no read of their version: no
    /// code here (`text`, `file_text` are None).
    pub equal: Vec<PeerVersion>,
}

/// How a look is made.
#[derive(Debug, Clone, Default)]
pub struct PeekOptions<'a> {
    /// Ask git which files each peer changed, and whether it committed them (the command and the SDK; not the hook).
    pub git: bool,
    /// The reader's current directory, for relative paths (default: the reader's workspace root).
    pub cwd: Option<&'a str>,
}

/// The other open works, each in its own workspace (not the reader's: a shared checkout has no other version).
pub fn other_works(db: &SqliteStore, reader: &str) -> StoreResult<Vec<PeerWork>> {
    let txns = db.list_txns(Some("open"), None)?;
    let mut out = Vec::new();
    for t in txns.into_iter().filter(|t| t.workspace.id != reader) {
        if !PeerFiles::of(&t.workspace).present() {
            continue;
        }
        out.push(PeerWork { txn_id: Some(t.id), workspace: t.workspace, branch: t.branch, who: work_name(db, t.id).map_err(other)? });
    }
    Ok(out)
}

/// What warnings and `mascc diff` call another work (its agent, workspace and branch).
pub fn work_name_of(db: &SqliteStore, txn_id: i64) -> StoreResult<String> {
    work_name(db, txn_id).map_err(other)
}

/// Files a work wrote, as mascc recorded them (any tool, in its own workspace).
fn recorded_writes(db: &SqliteStore, txn_id: i64, workspace: &Workspace) -> StoreResult<Vec<String>> {
    rows(
        db,
        "SELECT DISTINCT r.path FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
          WHERE c.txn_id = ? AND a.mode = 'write' AND r.kind = 'file' AND r.scope = 'repo' AND (a.workspace_id IS NULL OR a.workspace_id = ?)",
        params![txn_id, workspace.id],
        |r| r.get(0),
    )
}

struct Changes {
    files: IndexSet<String>,
    /// git: the merge-base and the target's tip; else the reader's copy is the base.
    git: Option<(String, String)>,
}

impl Changes {
    fn base(&self, cwd: &str, reader: &str, rel: &str) -> Option<String> {
        match &self.git {
            Some((mb, _)) => git_maybe(cwd, &["show", &format!("{mb}:{rel}")]),
            None => read_text(&Path::new(reader).join(rel)).map(|t| t.text),
        }
    }
    /// The file as the integration branch has it, byte for byte (`git show` would drop its last newline, and a copy
    /// equal to the branch's would look changed).
    fn landed(&self, cwd: &str, rel: &str) -> Option<Option<String>> {
        self.git.as_ref().map(|(_, tip)| blob_bytes(cwd, tip, rel).map(|b| String::from_utf8_lossy(&b).into_owned()))
    }
}

/// A work's integration branch: its recorded target, the repository's configured one, or where its branch came from.
fn target_name(db: Option<&SqliteStore>, ctx: &RepoContext, workspace: &Workspace, branch: Option<&str>) -> StoreResult<Option<String>> {
    let recorded = match db {
        Some(db) => db.get_workspace(&workspace.id)?.and_then(|x| x.target),
        None => None,
    };
    let configured = match db {
        Some(db) => db.get_meta("target")?,
        None => None,
    };
    Ok(integration_target(&ctx.repo, &TargetHints { recorded: recorded.as_deref(), configured: configured.as_deref(), branch, ..Default::default() }))
}

/// Whether another work's copy of `rel` (in its workspace, committed or not) is byte for byte what its integration
/// branch has: then it has no change there for anyone to account for, whatever writes of it mascc recorded (a change
/// undone, or one the branch has too). None when it can't be told (its workspace is gone, no target).
pub fn copy_equals_target(db: &SqliteStore, ctx: &RepoContext, workspace: &Workspace, branch: Option<&str>, rel: &str) -> StoreResult<Option<bool>> {
    let src = PeerFiles::of(workspace);
    let Some(content) = src.content() else { return Ok(None) };
    // The tip from the ref's file (the hook asks this per queued warning: one git call, not two).
    let Some(tip) = target_name(Some(db), ctx, workspace, branch)?.and_then(|t| read_ref(&ctx.repo, &format!("refs/heads/{t}"))) else { return Ok(None) };
    let Ok(theirs) = content.read(rel) else { return Ok(None) };
    Ok(Some(theirs == blob_bytes(ctx.cwd(), &tip, rel)))
}

fn changes_of(db: Option<&SqliteStore>, ctx: &RepoContext, w: &PeerWork, src: &PeerFiles, use_git: bool) -> StoreResult<Changes> {
    let mut files: IndexSet<String> = IndexSet::new();
    if let (Some(db), Some(t)) = (db, w.txn_id) {
        files.extend(recorded_writes(db, t, &w.workspace)?);
    }
    if !use_git {
        return Ok(Changes { files, git: None });
    }
    let target_tip = target_name(db, ctx, &w.workspace, w.branch.as_deref())?.and_then(|t| rev_parse(ctx.cwd(), &format!("refs/heads/{t}")));
    // The peer's snapshot and changes, through its kind (else, as when its HEAD can't be read, the recorded writes are
    // its changes).
    let Some(content) = src.content() else { return Ok(Changes { files, git: None }) };
    let head = content.head();
    let mb = match (&target_tip, &head) {
        (Some(tt), Some(h)) => content.base(tt, Some(h)),
        _ => None,
    };
    let (Some(mb), Some(tt)) = (mb, target_tip) else { return Ok(Changes { files, git: None }) };
    files.extend(content.changed_since(&mb));
    Ok(Changes { files, git: Some((mb, tt)) })
}

/// The work's last green boundary (a passing test run mascc saw), and whether any write came after it.
fn green_of(db: Option<&SqliteStore>, txn_id: Option<i64>) -> StoreResult<Option<Green>> {
    let (Some(db), Some(t)) = (db, txn_id) else { return Ok(None) };
    let g: Option<(i64, Option<i64>, Option<String>)> = db
        .conn()
        .prepare_cached("SELECT ts, rev, detail_json FROM txn_event WHERE txn_id = ? AND kind = 'boundary' AND json_extract(detail_json, '$.reason') = 'green' ORDER BY id DESC LIMIT 1")?
        .query_row([t], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((ts, rev, d)) = g else { return Ok(None) };
    let last: Option<i64> = db.one("SELECT MAX(COALESCE(c.rev_post, c.rev_pre)) FROM access a JOIN call c ON c.id = a.call_id WHERE c.txn_id = ? AND a.mode = 'write'", [t])?.flatten();
    let command = d.as_deref().and_then(|d| serde_json::from_str::<Value>(d).ok()).and_then(|v| v.get("command").and_then(Value::as_str).map(str::to_string));
    Ok(Some(Green { at: ts, command, after_last_change: match (last, rev) {
        (None, _) | (_, None) => true,
        (Some(l), Some(r)) => l <= r,
    } }))
}

/// `path.relative(from, to)` for absolute normalized paths, with '/' separators.
fn relative(from: &str, to: &str) -> String {
    let f: Vec<&str> = from.split('/').filter(|s| !s.is_empty()).collect();
    let t: Vec<&str> = to.split('/').filter(|s| !s.is_empty()).collect();
    let common = f.iter().zip(t.iter()).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; f.len() - common];
    parts.extend(&t[common..]);
    parts.join("/")
}

/// A workspace-relative path for the target, if it names a file (in the reader's workspace or a peer's changes).
fn as_path(target: &str, reader_workspace: &str, cwd: &str, changed: &[&IndexSet<String>]) -> Option<String> {
    let abs = mascc_stig_lang::extract::resolve(cwd, target);
    let rel = relative(&posix::normalize(reader_workspace), &abs);
    if !rel.starts_with("..") && !rel.starts_with('/') && (Path::new(&abs).exists() || changed.iter().any(|s| s.contains(&rel))) {
        return Some(rel);
    }
    let plain = target.strip_prefix("./").unwrap_or(target).to_string();
    changed.iter().any(|s| s.contains(&plain)).then_some(plain)
}

/// `path:symbol` (`src/geo.py:area`, `src/geo.py:Shape.area`): the path and the symbol, when the part after the last
/// colon is a name.
pub fn split_qualified(target: &str) -> Option<(&str, &str)> {
    let (p, s) = target.rsplit_once(':')?;
    let name = !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '$') && !s.starts_with('.') && !s.ends_with('.');
    (name && !p.is_empty()).then_some((p, s))
}

fn symbol_matches(c: &Contract, target: &str) -> bool {
    c.kind != ChangeKind::Import && c.kind != ChangeKind::Export && (c.qualname == target || c.name == target)
}

fn same_contract(a: Option<&Contract>, b: Option<&Contract>) -> bool {
    a.map(|c| c.sig.as_str()) == b.map(|c| c.sig.as_str()) && a.map(|c| c.returns.as_str()) == b.map(|c| c.returns.as_str())
}

fn text_of(text: &str, r: [usize; 2]) -> String {
    let v: Vec<&str> = text.split('\n').collect();
    let s = r[0].saturating_sub(1).min(v.len());
    let e = r[1].min(v.len()).max(s);
    v[s..e].join("\n")
}

/// Look at the other works' current versions of a file or symbol. Reads their workspaces; writes nothing.
pub fn peek_at(db: Option<&SqliteStore>, ctx: &RepoContext, reader: &Workspace, target: &str, opts: &PeekOptions, works: Option<Vec<PeerWork>>) -> StoreResult<UncommittedRead> {
    let reader_workspace = reader.locator.as_str();
    let peers = match works {
        Some(w) => w,
        None => match db {
            Some(db) => other_works(db, &reader.id)?,
            None => vec![],
        },
    };
    let sources: Vec<PeerFiles> = peers.iter().map(|w| PeerFiles::of(&w.workspace)).collect();
    let mut changes = Vec::new();
    for (w, src) in peers.iter().zip(&sources) {
        let mut ch = changes_of(db, ctx, w, src, opts.git)?;
        if let (Some(db), Some(t)) = (db, w.txn_id) {
            hide_young(db, t, &w.workspace, &mut ch.files)?;
        }
        changes.push(ch);
    }
    let cwd_main = ctx.cwd();
    let changed: Vec<&IndexSet<String>> = changes.iter().map(|c| &c.files).collect();
    let here = opts.cwd.unwrap_or(reader_workspace);
    let rel = as_path(target, reader_workspace, here, &changed);
    // `path:symbol`: the symbol in that file only (a name alone may be a function in any file, or a branch's name).
    let (symbol, in_file) = match (&rel, split_qualified(target)) {
        (None, Some((p, sym))) => match as_path(p, reader_workspace, here, &changed) {
            Some(f) => (sym, Some(f)),
            None => (target, None),
        },
        _ => (target, None),
    };
    let mut out = UncommittedRead { target: target.to_string(), kind: if rel.is_some() { "path" } else { "symbol" }, path: rel.clone(), peers: vec![], equal: vec![] };
    for ((w, ch), src) in peers.iter().zip(changes.iter()).zip(&sources) {
        let state = |file: &str, oid: Option<&str>| -> Option<&'static str> {
            if !opts.git {
                return None;
            }
            let committed = src.content().and_then(|c| c.head()).and_then(|h| blob_at(&cwd_main, &h, file));
            Some(if oid.is_some() && committed.as_deref() == oid { "committed, not landed" } else { "uncommitted" })
        };
        let green = green_of(db, w.txn_id)?;
        let mk = |path: &str, symbol: Option<String>, renamed_from: Option<String>, st: Option<&'static str>, changed_at: Option<f64>, text: Option<String>, lines: Option<[usize; 2]>, file_text: Option<String>, version: Option<String>| PeerVersion {
            work: w.clone(),
            green: green.clone(),
            path: path.to_string(),
            symbol,
            renamed_from,
            state: st,
            changed_at,
            text,
            lines,
            file_text,
            version,
            private: false,
            changed_lines: None,
        };
        if let Some(rel) = &rel {
            if !ch.files.contains(rel) {
                continue;
            }
            // Its text is in its sandbox: the lines it changed, and its blob id.
            if let Some((oid, ranges)) = src.lines_only(rel) {
                let changed_at = src.content().and_then(|c| c.modified_ms(rel));
                out.peers.push(PeerVersion { changed_lines: Some(ranges), ..mk(rel, None, None, state(rel, oid.as_deref()), changed_at, None, None, None, oid) });
                continue;
            }
            let now = src.text(rel);
            let theirs = now.as_ref().map(|n| n.text.clone());
            // Nothing unlanded: their file is what the integration branch has (git), or what the reader has (without git).
            let cmp = match ch.landed(&cwd_main, rel) {
                Some(l) => l,
                None => ch.base(&cwd_main, reader_workspace, rel),
            };
            let oid = now.as_ref().map(|n| n.oid.clone());
            if theirs == cmp {
                // With git: the work wrote the file, but its copy is the integration branch's (said, not shown).
                if ch.git.is_some() {
                    out.equal.push(mk(rel, None, None, state(rel, oid.as_deref()), now.as_ref().map(|n| n.mtime), None, None, None, oid));
                }
                continue;
            }
            out.peers.push(mk(rel, None, None, state(rel, oid.as_deref()), now.as_ref().map(|n| n.mtime), theirs.clone(), None, theirs, oid));
            continue;
        }
        let mut files: Vec<&String> = ch.files.iter().filter(|f| in_file.as_ref().is_none_or(|i| i == *f)).collect();
        files.sort_by(|a, b| utf16_cmp(a, b));
        for file in files {
            let Some(lang) = lang_for(file).filter(|_| crate::symbols::ready()) else { continue };
            // No symbol of a file whose text is not here.
            if src.lines_only(file).is_some() {
                continue;
            }
            let now = src.text(file);
            let before = ch.base(&cwd_main, reader_workspace, file);
            let their_syms = match &now {
                Some(n) => contracts(&n.text, lang),
                None => Some(IndexMap::new()),
            };
            let base_syms = match &before {
                Some(b) => contracts(b, lang),
                None => Some(IndexMap::new()),
            };
            let (Some(their_syms), Some(base_syms)) = (their_syms, base_syms) else { continue };
            let push = |out: &mut UncommittedRead, c: &Contract, renamed_from: Option<String>| {
                let n = now.as_ref().expect("a symbol of their version");
                out.peers.push(mk(file, Some(c.qualname.clone()), renamed_from, state(file, Some(&n.oid)), Some(n.mtime), Some(text_of(&n.text, c.range)), Some(c.range), Some(n.text.clone()), Some(n.oid.clone())));
            };
            if let (Some(hit), Some(n)) = (their_syms.values().find(|c| symbol_matches(c, symbol)), &now) {
                let old = base_syms.get(&hit.qualname);
                let differs = match old {
                    None => true,
                    Some(o) => !same_contract(Some(o), Some(hit)) || text_of(before.as_deref().unwrap_or(""), o.range) != text_of(&n.text, hit.range),
                };
                if differs {
                    push(&mut out, hit, None);
                }
                continue;
            }
            // Gone from their version: renamed (show the new one) or removed.
            let Some(was) = base_syms.values().find(|c| symbol_matches(c, symbol)) else { continue };
            let Some(before) = &before else { continue };
            let renamed = now.as_ref().and_then(|n| symbol_diff(before, &n.text, lang)).and_then(|d| d.into_iter().find(|c| c.qualname == was.qualname && c.renamed_to.is_some())).and_then(|c| c.renamed_to);
            if let Some(to) = renamed.as_ref().and_then(|r| their_syms.get(r)) {
                push(&mut out, to, Some(was.qualname.clone()));
            } else {
                let oid = now.as_ref().map(|n| n.oid.clone());
                out.peers.push(mk(file, Some(was.qualname.clone()), None, state(file, oid.as_deref()), now.as_ref().map(|n| n.mtime), None, None, now.as_ref().map(|n| n.text.clone()), oid));
            }
        }
    }
    // Another user's work, as the reader's user may see it (the coordinator's policy files: warn.other_users).
    if let Some(db) = db {
        crate::privacy::screen_read(db, ctx, &reader.id, &mut out)?;
    }
    Ok(out)
}

/// Every file another work changed and has not landed (its copy differs from its integration branch's, or, without
/// git, from the reader's copy), sorted, as one [`PeerVersion`] each (the whole file: `symbol` None). `mascc diff
/// --uncommitted --from <work>` without a path. Reads its workspace; writes nothing.
pub fn work_files(db: Option<&SqliteStore>, ctx: &RepoContext, reader: &Workspace, w: &PeerWork) -> StoreResult<Vec<PeerVersion>> {
    let src = PeerFiles::of(&w.workspace);
    let mut ch = changes_of(db, ctx, w, &src, true)?;
    if let (Some(db), Some(t)) = (db, w.txn_id) {
        hide_young(db, t, &w.workspace, &mut ch.files)?;
    }
    let cwd_main = ctx.cwd();
    let green = green_of(db, w.txn_id)?;
    let head = src.content().and_then(|c| c.head());
    let mut files: Vec<&String> = ch.files.iter().collect();
    files.sort_by(|a, b| utf16_cmp(a, b));
    let mut out = Vec::new();
    for rel in files {
        if let Some((oid, ranges)) = src.lines_only(rel) {
            out.push(PeerVersion {
                work: w.clone(),
                green: green.clone(),
                path: rel.clone(),
                symbol: None,
                renamed_from: None,
                state: Some("uncommitted"),
                changed_at: src.content().and_then(|c| c.modified_ms(rel)),
                text: None,
                lines: None,
                file_text: None,
                version: oid,
                private: false,
                changed_lines: Some(ranges),
            });
            continue;
        }
        let now = src.text(rel);
        let theirs = now.as_ref().map(|n| n.text.clone());
        let cmp = match ch.landed(&cwd_main, rel) {
            Some(l) => l,
            None => ch.base(&cwd_main, &reader.locator, rel),
        };
        if theirs == cmp {
            continue;
        }
        let oid = now.as_ref().map(|n| n.oid.clone());
        let committed = head.as_ref().and_then(|h| blob_at(&cwd_main, h, rel));
        let state = if oid.is_some() && committed == oid { "committed, not landed" } else { "uncommitted" };
        out.push(PeerVersion {
            work: w.clone(),
            green: green.clone(),
            path: rel.clone(),
            symbol: None,
            renamed_from: None,
            state: Some(state),
            changed_at: now.as_ref().map(|n| n.mtime),
            text: theirs.clone(),
            lines: None,
            file_text: theirs,
            version: oid,
            private: false,
            changed_lines: None,
        });
    }
    Ok(out)
}

/// An id no one reads as a name: a ULID, a UUID, a long hex string (a host's task key, a session id).
pub fn opaque_id(s: &str) -> bool {
    mascc_stig_core::agent::opaque_id(s)
}

/// What a work is called in what agents read, without store ids: `<workspace> (<task title or agent>, branch <b>)`.
/// The task is its title (an attached work's `--title`), else its key when the key reads as a name (not a ULID); else
/// the agent's label (`MASCC_AGENT`); a session without a label adds nothing. An attached work is named by its labels,
/// never by its directory or branch.
pub fn plain_name(db: Option<&SqliteStore>, w: &PeerWork) -> StoreResult<String> {
    let (Some(db), Some(t)) = (db, w.txn_id) else {
        return Ok(match &w.branch {
            Some(b) => format!("{} (branch {b})", w.workspace.short_name()),
            None => w.workspace.short_name(),
        });
    };
    let label: Option<String> = db
        .conn()
        .prepare_cached(
            "SELECT COALESCE(s.label, ps.label) FROM call c LEFT JOIN session s ON s.id = c.session_id LEFT JOIN session ps ON ps.id = s.parent_id
              WHERE c.txn_id = ? AND c.session_id IS NOT NULL ORDER BY c.id DESC LIMIT 1",
        )?
        .query_row([t], |r| r.get::<_, Option<String>>(0))
        .optional()?
        .flatten();
    let txn = db.get_txn(t)?;
    if w.workspace.kind == mascc_stig_core::workspace::ATTACHED {
        let v: Option<Value> = db.get_meta(&mascc_stig_git::attached::labels_key(&w.workspace.id))?.and_then(|j| serde_json::from_str(&j).ok());
        let f = |k: &str| v.as_ref().and_then(|v| v.get(k)).and_then(Value::as_str).map(str::to_string).filter(|x| !x.trim().is_empty());
        let who = label.or_else(|| f("agent")).unwrap_or_else(|| "an attached work".into());
        return Ok(match (f("title"), f("for")) {
            (Some(title), Some(p)) => format!("{who} (\"{title}\", for {p})"),
            (Some(title), None) => format!("{who} (\"{title}\")"),
            (None, Some(p)) => format!("{who} (for {p})"),
            (None, None) => who,
        });
    }
    let task = txn.and_then(|t| t.task_key).filter(|k| !k.trim().is_empty() && !opaque_id(k));
    let mut inner: Vec<String> = Vec::new();
    match (task, label) {
        (Some(k), _) => inner.push(format!("\"{k}\"")),
        (None, Some(l)) => inner.push(l),
        (None, None) => {}
    }
    if let Some(b) = &w.branch {
        inner.push(format!("branch {b}"));
    }
    let ws = w.workspace.short_name();
    Ok(if inner.is_empty() { ws } else { format!("{ws} ({})", inner.join(", ")) })
}

/// "just now", "12 s ago", "3 min ago", "2 h ago", "3 d ago" (from two days).
pub fn ago(ms: Option<f64>, now: i64) -> String {
    let Some(ms) = ms else { return "unknown".into() };
    let s = crate::util::js_round((now as f64 - ms) / 1000.0).max(0);
    if s < 2 {
        "just now".into()
    } else if s < 120 {
        format!("{s} s ago")
    } else if s < 7200 {
        format!("{} min ago", crate::util::js_round(s as f64 / 60.0))
    } else if s < 172_800 {
        format!("{} h ago", crate::util::js_round(s as f64 / 3600.0))
    } else {
        format!("{} d ago", crate::util::js_round(s as f64 / 86_400.0))
    }
}

/// How long a work has been idle, in words: "40 minutes", "5 hours", "3 days" (from two days).
pub fn idle_for(ms: i64) -> String {
    let m = (ms.max(0) as f64 / 60_000.0).round() as i64;
    let (n, unit) = if m < 120 {
        (m.max(1), "minute")
    } else if m < 48 * 60 {
        ((m as f64 / 60.0).round() as i64, "hour")
    } else {
        ((m as f64 / 1440.0).round() as i64, "day")
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// The facts of a peer's section: its state, when it last changed, its last passing tests.
pub fn facts(p: &PeerVersion, now: i64) -> Vec<String> {
    let mut f = vec![p.state.unwrap_or("not landed").to_string(), format!("changed {}", ago(p.changed_at, now))];
    if let Some(g) = &p.green {
        let cmd = g.command.as_ref().map(|c| format!(" (`{c}`)")).unwrap_or_default();
        f.push(format!("tests passed {}{cmd}, {} their last change", ago(Some(g.at as f64), now), if g.after_last_change { "after" } else { "before" }));
    }
    f
}

/// The SDK's text of a look: plain and short, for an agent to read.
pub fn format_peek(r: &UncommittedRead, now: i64) -> String {
    let what = if r.kind == "path" { r.path.clone().unwrap_or_default() } else { r.target.clone() };
    if r.peers.is_empty() {
        return format!("No other work is changing {what}.\n");
    }
    let n = r.peers.len();
    let mut lines = vec![format!("{what}: {}. Their current code (not landed yet):", if n == 1 { "1 other work changes it".to_string() } else { format!("{n} other works change it") })];
    for p in &r.peers {
        lines.push(String::new());
        lines.push(format!("{}: {}", p.work.who, facts(p, now).join("; ")));
        let where_ = match &p.symbol {
            None => p.path.clone(),
            Some(s) => format!(
                "{}, {s}{}{}",
                p.path,
                p.renamed_from.as_ref().map(|r| format!(" (renamed from {r})")).unwrap_or_default(),
                p.lines.map(|[a, b]| format!(", lines {a}–{b}")).unwrap_or_default()
            ),
        };
        if p.private {
            lines.push(format!("--- {where_}: {}", crate::privacy::NAMES_ONLY));
            continue;
        }
        match &p.text {
            None => lines.push(if p.symbol.is_none() { format!("--- {where_}: they deleted the file") } else { format!("--- {where_}: they removed it") }),
            Some(t) => {
                lines.push(format!("--- {where_}"));
                lines.push(t.strip_suffix('\n').unwrap_or(t).to_string());
                lines.push("---".into());
            }
        }
    }
    format!("{}\n", lines.join("\n"))
}

// ---------------------------------------------------------------- recording

/// The work a peek is recorded for.
#[derive(Debug, Clone)]
pub struct Reader {
    pub txn_id: i64,
    pub session_id: Option<String>,
    pub workspace_root: String,
}

/// A peeked symbol: its contract in the peer's version, and whether it differs from the reader's own copy.
struct PeekedSymbol {
    qualname: String,
    name: String,
    sig: String,
    returns: String,
    differs: bool,
}

impl PeekedSymbol {
    fn to_json(&self) -> Value {
        json!({ "qualname": self.qualname, "name": self.name, "sig": self.sig, "returns": self.returns, "differs": self.differs })
    }
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A tool call for a peek that no tool call ran (Transaction.read, a delivery outside a tool call).
fn peek_call(db: &SqliteStore, reader: &Reader, tool: &str, input: &Value, now: i64) -> StoreResult<i64> {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let txn = db.get_txn(reader.txn_id)?;
    let (branch, workspace_id) = (txn.as_ref().and_then(|t| t.branch.clone()), txn.map(|t| t.workspace.id));
    let call = db.insert_call_pre(&CallPre {
        call_key: format!("peek:{}:{now}:{}:{seq}", reader.txn_id, std::process::id()),
        tool_use_id: None,
        session_id: reader.session_id.clone(),
        txn_id: Some(reader.txn_id),
        tool_name: Some(tool.to_string()),
        workspace_id,
        branch,
        head_commit: None,
        cwd: Some(reader.workspace_root.clone()),
        ts_pre: now,
        input_json: Some(stringify(input)),
        pre_state_json: None,
        prompt_id: None,
    })?;
    db.complete_call(call, &CallEnd { status: "ok".into(), ts_post: now, duration_ms: Some(0), error: None })?;
    Ok(call)
}

struct PeekRow<'a> {
    peer: i64,
    peer_workspace: &'a str,
    path: &'a str,
    symbol: Option<&'a str>,
    lines: Option<[usize; 2]>,
    version: Option<&'a str>,
    content: Option<&'a str>,
    own: Option<&'a str>,
    symbols: Vec<PeekedSymbol>,
}

/// One peek: the access (a read of the peer's version, linked to the peer's work) and its row.
fn insert_peek(db: &SqliteStore, reader: &Reader, call: i64, source: &str, p: PeekRow<'_>, now: i64, extra: Option<(&str, Value)>) -> StoreResult<()> {
    let mut detail = Map::new();
    detail.insert("peer_txn".into(), json!(p.peer));
    detail.insert("peer_workspace".into(), json!(p.peer_workspace));
    detail.insert("symbol".into(), json!(p.symbol));
    detail.insert("via".into(), json!(match source {
        "warning" => "warning",
        "read" => "read",
        _ => "peek",
    }));
    if let Some((k, v)) = extra {
        detail.insert(k.into(), v);
    }
    // A look with `mascc diff` reads nobody's version: no access, only the row (the `peeked` event).
    let access_id = if source == "command" {
        None
    } else {
        let mut a = AccessRecord::new(AccessMode::Peek);
        a.resource = Some(ResourceKey::file("repo", p.path));
        a.line_start = p.lines.map(|l| l[0] as i64);
        a.line_end = p.lines.map(|l| l[1] as i64);
        a.version_before = p.version.map(str::to_string);
        a.detail = Some(detail);
        Some(db.insert_access(call, &a)?)
    };
    let symbols = Value::Array(p.symbols.iter().map(PeekedSymbol::to_json).collect());
    db.conn().execute(
        "INSERT INTO peek (txn_id, session_id, call_id, access_id, peer_txn, path, symbol, version, content, own_content, symbols_json, ts, source)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![reader.txn_id, reader.session_id, call, access_id, p.peer, p.path, p.symbol, p.version, p.content, p.own, stringify(&symbols), now, source],
    )?;
    Ok(())
}

/// Where a look or read came from: `mascc diff` (a look: the `peeked` event only), or a real read of the peer's
/// version (the SDK's `read`, a Read inside the peer's workspace: a dirty read the agent's later code may depend on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookKind {
    /// `mascc diff --uncommitted`: source 'command'.
    Look,
    /// The SDK's `read`, or a Read of the file in the peer's workspace: source 'read'.
    Read,
}

impl LookKind {
    pub fn source(self) -> &'static str {
        match self {
            LookKind::Look => "command",
            LookKind::Read => "read",
        }
    }
}

/// Record a look or a read (inside the caller's store transaction): one `peek` row per version shown, and for a read
/// an access too (a look has none). `call_id`: the tool call that ran it (a hook's shell call), else a call is made
/// for it. Returns the number recorded.
pub fn record_peek(db: &SqliteStore, reader: &Reader, r: &UncommittedRead, call_id: Option<i64>, now: i64, kind: LookKind) -> StoreResult<usize> {
    let mut n = 0;
    for p in &r.peers {
        let Some(peer) = p.work.txn_id.filter(|t| *t != reader.txn_id && !p.private) else { continue };
        // The stored tool name stays 'mascc peek' (stored data keeps its names).
        let call = match call_id {
            Some(c) => c,
            None => peek_call(db, reader, "mascc peek", &json!({ "target": r.target }), now)?,
        };
        let own = read_text(&Path::new(&reader.workspace_root).join(&p.path)).map(|t| t.text);
        let lang = lang_for(&p.path).filter(|_| crate::symbols::ready());
        let theirs = match (&p.file_text, lang) {
            (Some(t), Some(l)) => contracts(t, l),
            _ => None,
        };
        let mine = match (&own, lang) {
            (Some(o), Some(l)) => contracts(o, l),
            _ => Some(IndexMap::new()),
        };
        let mut symbols = Vec::new();
        for c in theirs.iter().flat_map(|m| m.values()) {
            if c.kind == ChangeKind::Import || c.kind == ChangeKind::Export {
                continue;
            }
            if p.symbol.as_ref().is_some_and(|s| *s != c.qualname) {
                continue;
            }
            let differs = !same_contract(mine.as_ref().and_then(|m| m.get(&c.qualname)), Some(c));
            if p.symbol.is_some() || differs {
                symbols.push(PeekedSymbol { qualname: c.qualname.clone(), name: c.name.clone(), sig: c.sig.clone(), returns: c.returns.clone(), differs });
            }
        }
        insert_peek(
            db,
            reader,
            call,
            kind.source(),
            PeekRow {
                peer,
                peer_workspace: &p.work.workspace.locator,
                path: &p.path,
                symbol: p.symbol.as_deref(),
                lines: p.lines,
                version: p.version.as_deref(),
                content: p.file_text.as_deref(),
                own: own.as_deref(),
                symbols,
            },
            now,
            None,
        )?;
        n += 1;
    }
    Ok(n)
}

/// Implicit peeks (inside the caller's store transaction, as the warnings are delivered): each delivered warning that
/// showed a peer's code for a symbol is recorded as a peek of that symbol, source 'warning'. Only peers whose work is
/// still open. Returns the number recorded.
pub fn record_warning_peeks(db: &SqliteStore, reader: &Reader, delivered: &[NotificationRow], call_id: Option<i64>, now: i64) -> StoreResult<usize> {
    let mut n = 0;
    let mut call = call_id;
    for note in delivered {
        let shown = note.detail_json.as_deref().and_then(|d| serde_json::from_str::<Value>(d).ok()).and_then(|v| v.get("shown").and_then(ShownCode::from_json));
        let (Some(shown), Some(path), Some(src)) = (shown, &note.path, note.source_txn) else { continue };
        if src == reader.txn_id {
            continue;
        }
        let Some(peer) = db.get_txn(src)?.filter(|t| t.status == "open") else { continue };
        let c = match call {
            Some(c) => c,
            None => {
                let c = peek_call(db, reader, "mascc warning", &json!({ "notification": note.id }), now)?;
                call = Some(c);
                c
            }
        };
        // The text shown: the peer's file, if it is still the version the warning showed.
        let theirs = PeerFiles::of(&peer.workspace).text(path);
        let content = theirs.filter(|t| Some(&t.oid) == shown.version.as_ref()).map(|t| t.text);
        let own = read_text(&Path::new(&reader.workspace_root).join(path)).map(|t| t.text);
        insert_peek(
            db,
            reader,
            c,
            "warning",
            PeekRow {
                peer: peer.id,
                peer_workspace: &peer.workspace.locator,
                path,
                symbol: Some(&shown.symbol),
                lines: shown.lines,
                version: shown.version.as_deref(),
                content: content.as_deref(),
                own: own.as_deref(),
                symbols: vec![PeekedSymbol { qualname: shown.symbol.clone(), name: shown.name.clone(), sig: shown.sig.clone(), returns: shown.returns.clone(), differs: shown.differs }],
            },
            now,
            Some(("notification", json!(note.id))),
        )?;
        n += 1;
    }
    Ok(n)
}

/// Was a `mascc diff --uncommitted` already recorded for this call (the command records it when it can)?
pub fn peek_recorded_for(db: &SqliteStore, call_id: i64) -> StoreResult<bool> {
    Ok(db.one::<i64>("SELECT 1 FROM peek WHERE call_id = ? AND source = 'command' LIMIT 1", [call_id])?.is_some())
}

/// The target of `mascc diff --uncommitted <target>` in a shell line (the flags in any order), or None.
pub fn peek_command_target(command: &str) -> Option<String> {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    static WORD: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r#"(?:^|[\s;&|(])(?:[^\s;&|()]*/)?mascc\s+diff((?:\s+(?:"[^"]+"|'[^']+'|[^\s;&|()]+))+)"#).expect("regex"));
    let word = WORD.get_or_init(|| regex::Regex::new(r#""[^"]+"|'[^']+'|[^\s]+"#).expect("regex"));
    let m = re.captures(command)?;
    let words: Vec<&str> = word.find_iter(m.get(1)?.as_str()).map(|w| w.as_str()).collect();
    if !words.contains(&"--uncommitted") {
        return None;
    }
    // The first word that is neither an option nor an option's value (`--from <work>`, `--context <n>`, `--against <a>`).
    let mut skip = false;
    let t = words.iter().find(|w| {
        if skip {
            skip = false;
            return false;
        }
        if ["--from", "--context", "--against"].contains(w) {
            skip = true;
            return false;
        }
        !w.starts_with('-')
    })?;
    let t = t.strip_prefix(['"', '\'']).unwrap_or(t);
    let t = t.strip_suffix(['"', '\'']).unwrap_or(t);
    Some(t.to_string())
}

/// One write, for record_dependencies: its path, the text it put in, which lines of it are new, and the file now.
#[derive(Debug, Clone)]
pub struct WrittenText {
    pub path: String,
    pub text: Option<String>,
    pub ranges: Option<Vec<[usize; 2]>>,
    pub file: Option<String>,
}

/// After the agent wrote code (inside the hook's or the SDK's store transaction): its work now depends on every peeked
/// symbol that the written text uses or copies the peer's lines of.
pub fn record_dependencies(db: &SqliteStore, txn_id: i64, writes: &[WrittenText], now: i64, workspace_root: Option<&str>) -> StoreResult<usize> {
    // A look with `mascc diff` (source 'command') is no dependency: only reads and warnings that showed the code.
    if !crate::symbols::ready() || db.one::<i64>("SELECT 1 FROM peek WHERE txn_id = ? AND source != 'command' LIMIT 1", [txn_id])?.is_none() {
        return Ok(0);
    }
    let peeks = rows(db, "SELECT id, peer_txn, path, symbols_json, version, source FROM peek WHERE txn_id = ? AND source != 'command' ORDER BY id", [txn_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, String>(5)?))
    })?;
    // The latest peek of each (peer, path, symbol); but a warning that shows again the version the agent has seen
    // already (delivered, say, by the hook of the read that just showed it) does not replace that peek: the agent
    // learned the code from the earlier one. A read, which the agent chose to make, does.
    let mut latest: IndexMap<String, (i64, i64, String, Value, Option<String>)> = IndexMap::new();
    for (id, peer, path, s, version, source) in peeks {
        let syms: Vec<Value> = serde_json::from_str(s.as_deref().unwrap_or("[]")).unwrap_or_default();
        for sym in syms.into_iter().filter(|x| x.get("differs").and_then(Value::as_bool).unwrap_or(false)) {
            let q = sym.get("qualname").and_then(Value::as_str).unwrap_or("").to_string();
            let key = format!("{peer}\0{path}\0{q}");
            if source == "warning" && latest.get(&key).is_some_and(|l| l.4 == version) {
                continue;
            }
            latest.shift_remove(&key);
            latest.insert(key, (id, peer, path.clone(), sym, version.clone()));
        }
    }
    if latest.is_empty() {
        return Ok(0);
    }
    let reader: Option<mascc_stig_lang::references::Reader> = workspace_root.map(|w| {
        let w = w.to_string();
        Box::new(move |rel: &str| read_text(&Path::new(&w).join(rel)).map(|t| t.text)) as mascc_stig_lang::references::Reader
    });
    let mut refs = NameRefs::new(reader);
    let mut written: HashSet<String> = HashSet::new();
    for w in writes {
        let Some(text) = w.text.as_deref().filter(|t| !t.is_empty()) else { continue };
        if lang_for(&w.path).is_none() {
            continue;
        }
        refs.add_write(&w.path, w.file.as_deref(), Some(text), None, w.ranges.as_deref());
        let lines: Vec<&str> = text.split('\n').collect();
        let all = [[1, lines.len()]];
        for &[a, b] in w.ranges.as_deref().unwrap_or(&all) {
            for l in lines.iter().skip(a.saturating_sub(1)).take((b + 1).saturating_sub(a.max(1))) {
                let t = mascc_stig_lang::js::trim(l);
                if !t.is_empty() {
                    written.insert(t.to_string());
                }
            }
        }
    }
    let mut n = 0;
    for (peek, peer, path, sym, _) in latest.values() {
        let q = sym.get("qualname").and_then(Value::as_str).unwrap_or("");
        if refs.resolves(path, q, &[]) != Resolution::Yes && !copies_peer(db, *peek, path, q, &written)? {
            continue;
        }
        let contract = json!({ "sig": sym.get("sig").cloned().unwrap_or(Value::Null), "returns": sym.get("returns").cloned().unwrap_or(Value::Null) });
        n += db.conn().execute(
            "INSERT INTO peek_dep (txn_id, peer_txn, path, symbol, peek_id, contract_json, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (txn_id, peer_txn, path, symbol) DO UPDATE SET peek_id = excluded.peek_id, contract_json = excluded.contract_json, warned_json = NULL
             WHERE excluded.peek_id > peek_dep.peek_id",
            params![txn_id, peer, path, q, peek, stringify(&contract), now],
        )?;
    }
    Ok(n)
}

/// The text each recorded write of a call put in (for record_dependencies): the tool's input, else the file as it is
/// now. For an Edit, only the lines it changed (`ranges` in its new_string).
pub fn written_texts(db: &SqliteStore, call_id: i64, workspace_root: &str) -> StoreResult<Vec<WrittenText>> {
    let list = rows(
        db,
        "SELECT DISTINCT r.path, c.tool_name, c.input_json FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
          WHERE a.call_id = ? AND a.mode = 'write' AND r.kind = 'file' AND r.scope = 'repo'",
        [call_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?)),
    )?;
    Ok(list
        .into_iter()
        .map(|(path, tool, input)| {
            let file = read_text(&Path::new(workspace_root).join(&path)).map(|t| t.text);
            let text = inserted_text(tool.as_deref(), input.as_deref()).or_else(|| file.clone());
            let ranges = if tool.as_deref() == Some("Edit") && text.is_some() { edited_lines(input.as_deref()) } else { None };
            WrittenText { path, text, ranges, file }
        })
        .collect())
}

/// Lines of a peeked symbol's code long enough to tell a copy from a coincidence (`return 2;` is not one).
const COPY_MIN_CHARS: usize = 24;

fn copies_peer(db: &SqliteStore, peek_id: i64, file: &str, qualname: &str, written: &HashSet<String>) -> StoreResult<bool> {
    if written.is_empty() {
        return Ok(false);
    }
    let p: Option<(Option<String>, Option<String>)> =
        db.conn().prepare_cached("SELECT content, own_content FROM peek WHERE id = ?")?.query_row([peek_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let (content, own) = p.unwrap_or((None, None));
    Ok(copied_lines(content.as_deref(), own.as_deref(), file, qualname, written))
}

fn copied_lines(peer: Option<&str>, own: Option<&str>, file: &str, qualname: &str, written: &HashSet<String>) -> bool {
    let (Some(peer), Some(lang)) = (peer, lang_for(file)) else { return false };
    let Some(c) = contracts(peer, lang).and_then(|m| m.get(qualname).cloned()) else { return false };
    let mine: HashSet<&str> = own.unwrap_or("").split('\n').map(mascc_stig_lang::js::trim).collect();
    let lines: Vec<&str> = peer.split('\n').collect();
    let (s, e) = (c.range[0].saturating_sub(1).min(lines.len()), c.range[1].min(lines.len()));
    lines[s..e.max(s)].iter().any(|l| {
        let t = mascc_stig_lang::js::trim(l);
        utf16_len(t) >= COPY_MIN_CHARS && !mine.contains(t) && written.contains(t)
    })
}

/// An Edit's changed lines, in its new_string's coordinates (None: unknown).
fn edited_lines(input_json: Option<&str>) -> Option<Vec<[usize; 2]>> {
    let i: Value = match input_json {
        Some(s) => serde_json::from_str(s).ok()?,
        None => Value::Object(Map::new()),
    };
    let (old, new) = (i.get("old_string")?.as_str()?, i.get("new_string")?.as_str()?);
    Some(
        mascc_stig_core::linediff::changed_ranges(old, new)
            .into_iter()
            .filter_map(|h| h.new.filter(|n| n.1 >= n.0).map(|n| [n.0 as usize, n.1 as usize]))
            .collect(),
    )
}

#[derive(Debug, Clone)]
struct DepRow {
    id: i64,
    peer_txn: i64,
    path: String,
    symbol: String,
    peek_id: i64,
    contract_json: Option<String>,
    warned_json: Option<String>,
    dropped_warned: bool,
}

type Shape = Option<(String, String)>;

fn shape_of(v: Option<&Value>) -> Shape {
    let v = v.filter(|v| v.is_object())?;
    Some((v.get("sig").and_then(Value::as_str).unwrap_or("").to_string(), v.get("returns").and_then(Value::as_str).unwrap_or("").to_string()))
}

fn shape_json(s: &Shape) -> Value {
    match s {
        Some((sig, ret)) => json!({ "sig": sig, "returns": ret }),
        None => Value::Null,
    }
}

fn describe(c: &Shape) -> String {
    match c {
        None => "nothing".into(),
        Some((sig, ret)) => {
            let r = if ret.is_empty() { String::new() } else { format!("; {}", ret.split('\n').map(|x| format!("`{x}`")).collect::<Vec<_>>().join(", ")) };
            format!("`{sig}`{r}")
        }
    }
}

/// Warnings for a work that depends on peeked code (inside the caller's store transaction, before a delivery): its peer
/// changed a symbol it uses again since mascc showed it, or dropped its work. Each is queued once per new version.
pub fn dependency_notices(db: &SqliteStore, txn_id: Option<i64>, recipients: &[String], now: i64, peek: bool, reader_workspace: Option<&str>) -> StoreResult<usize> {
    let Some(txn_id) = txn_id else { return Ok(0) };
    if recipients.is_empty() {
        return Ok(0);
    }
    let deps = rows(
        db,
        "SELECT d.id, d.peer_txn, d.path, d.symbol, d.peek_id, d.contract_json, d.warned_json, d.dropped_warned FROM peek_dep d WHERE d.txn_id = ? ORDER BY d.id",
        [txn_id],
        |r| {
            Ok(DepRow {
                id: r.get(0)?,
                peer_txn: r.get(1)?,
                path: r.get(2)?,
                symbol: r.get(3)?,
                peek_id: r.get(4)?,
                contract_json: r.get(5)?,
                warned_json: r.get(6)?,
                dropped_warned: r.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
            })
        },
    )?;
    let mut n = 0;
    let send = |d: &DepRow, key: &str, message: &str, shown: Option<&ShownCode>| -> StoreResult<usize> {
        let mut k = 0;
        for rec in recipients {
            let mut detail = Map::new();
            detail.insert("peek".into(), json!(true));
            detail.insert("symbol".into(), json!(d.symbol));
            detail.insert("peer_txn".into(), json!(d.peer_txn));
            if let Some(s) = shown {
                detail.insert("shown".into(), s.to_json());
            }
            if db.enqueue_notification(&NewNotification {
                recipient_session: rec.clone(),
                recipient_txn: Some(txn_id),
                source_session: None,
                source_txn: Some(d.peer_txn),
                source_call: None,
                kind: "dirty_read".into(),
                severity: "high".into(),
                path: Some(d.path.clone()),
                message: message.to_string(),
                detail_json: Some(stringify(&Value::Object(detail))),
                dedupe_key: format!("{key}:{rec}"),
                coalesce_key: Some(key.to_string()),
                created_at: now,
            })? {
                k += 1;
            }
        }
        Ok(k)
    };
    for d in deps {
        let Some(peer) = db.get_txn(d.peer_txn)? else { continue };
        if peer.status == "committed" {
            continue;
        }
        let files = PeerFiles::of(&peer.workspace);
        let gone = peer.status == "aborted" || !files.present();
        let who = work_name(db, d.peer_txn).map_err(other)?;
        if gone {
            if d.dropped_warned {
                continue;
            }
            n += send(
                &d,
                &format!("peek:dropped:{}", d.id),
                &format!(
                    "{}: {who} dropped its change to {}; your code uses the dropped version. Change your code to work with {} as the integration branch has it, or it can't land.",
                    d.path, d.symbol, d.symbol
                ),
                None,
            )?;
            db.conn().execute("UPDATE peek_dep SET dropped_warned = 1 WHERE id = ?", [d.id])?;
            continue;
        }
        let Some(lang) = lang_for(&d.path).filter(|_| crate::symbols::ready()) else { continue }; // no parser loaded in this hook call: the next one checks
        let file = files.text(&d.path);
        let seen: Option<Value> = d.warned_json.as_deref().and_then(|w| serde_json::from_str(w).ok());
        let peeked: Option<String> = db.one("SELECT version FROM peek WHERE id = ?", [d.peek_id])?.flatten();
        let version = file.as_ref().map(|f| f.oid.clone());
        let was: Option<String> = match &seen {
            Some(s) => s.get("version").and_then(Value::as_str).map(str::to_string),
            None => peeked,
        };
        if version == was {
            continue;
        }
        let before: Shape = match &seen {
            Some(s) => shape_of(s.get("contract")),
            None => shape_of(d.contract_json.as_deref().and_then(|c| serde_json::from_str::<Value>(c).ok()).as_ref()),
        };
        let parsed = match &file {
            Some(f) => contracts(&f.text, lang),
            None => Some(IndexMap::new()),
        };
        let Some(parsed) = parsed else { continue };
        // The text of the version the agent saw last (a peek of it, by command or warning), to show what changed.
        let was_text: Option<String> = db
            .one("SELECT content FROM peek WHERE txn_id = ? AND peer_txn = ? AND path = ? AND version IS ? AND content IS NOT NULL ORDER BY id DESC LIMIT 1", params![txn_id, d.peer_txn, d.path, was])?;
        let change = match (&was_text, &file) {
            (Some(w), Some(f)) => symbol_diff(w, &f.text, lang).and_then(|cs| cs.into_iter().find(|c| c.qualname == d.symbol)),
            _ => None,
        };
        let renamed_to = change.as_ref().and_then(|c| c.renamed_to.clone());
        let c = parsed.get(renamed_to.as_deref().unwrap_or(&d.symbol));
        let current: Shape = c.map(|c| (c.sig.clone(), c.returns.clone()));
        db.conn().execute("UPDATE peek_dep SET warned_json = ? WHERE id = ?", params![stringify(&json!({ "version": version, "contract": shape_json(&current) })), d.id])?;
        if renamed_to.is_none() && before.as_ref().map(|b| &b.0) == current.as_ref().map(|c| &c.0) && before.as_ref().map(|b| &b.1) == current.as_ref().map(|c| &c.1) {
            continue;
        }
        let what = match (&renamed_to, &current) {
            (Some(r), _) => format!("they renamed it to {r}"),
            (None, Some(_)) => "they changed it".into(),
            (None, None) => "they removed it or renamed it".into(),
        };
        let head = format!(
            "{}: {who} changed {} again since mascc showed it to you: {what}. Your code uses the version mascc showed you ({}); update it.",
            d.path,
            d.symbol,
            describe(&before)
        );
        // The new code: the change since the version shown, else the new signature and returns.
        let lead: Option<Lead> = c.map(|c| match change.as_ref().filter(|ch| ch.now.is_some()) {
            Some(ch) => Lead::of(ch),
            None => Lead {
                kind: c.kind,
                status: Status::Changed,
                qualname: &c.qualname,
                renamed_to: None,
                sig: Some(&c.sig),
                returns: Some(c.returns.as_str()).filter(|r| !r.is_empty()),
                diff: None,
            },
        });
        let (text, code) = code_warning(&head, lead.as_ref(), &d.path, peek);
        let own = reader_workspace.and_then(|w| read_text(&Path::new(w).join(&d.path))).map(|t| t.text);
        let mine = own.as_deref().and_then(|o| contracts(o, lang)).and_then(|m| m.get(c.map(|c| c.qualname.as_str()).unwrap_or("")).cloned());
        let shown = c.filter(|_| code).map(|c| ShownCode {
            symbol: c.qualname.clone(),
            name: c.name.clone(),
            sig: c.sig.clone(),
            returns: c.returns.clone(),
            lines: Some(c.range),
            version: version.clone(),
            differs: !same_contract(mine.as_ref(), Some(c)),
        });
        n += send(&d, &format!("peek:changed:{}:{}", d.id, version.as_deref().unwrap_or("gone")), &text, shown.as_ref())?;
    }
    Ok(n)
}

/// The txn row of a peek reader, for callers that hold only its id.
pub fn txn_of(db: &SqliteStore, id: i64) -> StoreResult<Option<TxnRow>> {
    db.get_txn(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_targets_and_opaque_ids() {
        assert_eq!(split_qualified("src/geo.py:area"), Some(("src/geo.py", "area")));
        assert_eq!(split_qualified("src/geo.py:Shape.area"), Some(("src/geo.py", "Shape.area")));
        assert_eq!(split_qualified("area"), None);
        assert_eq!(split_qualified("src/geo.py:"), None);
        assert!(opaque_id("01M92J2821YEV29CE7BR7HDZD6"));
        assert!(opaque_id("4f1c2d3e-aaaa-7bbb-8ccc-0123456789ab"));
        assert!(!opaque_id("task-a") && !opaque_id("add-units") && !opaque_id("dev-493"));
    }

    #[test]
    fn command_target() {
        assert_eq!(peek_command_target("mascc diff --uncommitted h0").as_deref(), Some("h0"));
        assert_eq!(peek_command_target("cd x && mascc diff h0 --uncommitted").as_deref(), Some("h0"));
        assert_eq!(peek_command_target("./node_modules/.bin/mascc diff --uncommitted 'pkg/a.py'").as_deref(), Some("pkg/a.py"));
        assert_eq!(peek_command_target("mascc diff h0 --uncommitted --json").as_deref(), Some("h0"));
        assert_eq!(peek_command_target("cd x && /usr/local/bin/mascc diff --uncommitted \"pkg/h0.py\" | head").as_deref(), Some("pkg/h0.py"));
        assert_eq!(peek_command_target("mascc diff --uncommitted --help"), None);
        assert_eq!(peek_command_target("mascc diff --uncommitted --from wt-a src/a.py:area").as_deref(), Some("src/a.py:area"));
        assert_eq!(peek_command_target("mascc diff --uncommitted --context 5 area --against workspace").as_deref(), Some("area"));
        assert_eq!(peek_command_target("mascc diff --uncommitted --from wt-a"), None);
        assert_eq!(peek_command_target("mascc peek h0"), None);
        assert_eq!(peek_command_target("mascc diff h0"), None);
        assert_eq!(peek_command_target("echo mascc"), None);
    }

    #[test]
    fn relative_paths() {
        assert_eq!(relative("/a/b", "/a/b/c/d.py"), "c/d.py");
        assert_eq!(relative("/a/b", "/a/x"), "../x");
        assert_eq!(relative("/a/b", "/a/b"), "");
    }

    #[test]
    fn describes() {
        assert_eq!(describe(&None), "nothing");
        assert_eq!(describe(&Some(("def f(x)".into(), "return x\nreturn 1".into()))), "`def f(x)`; `return x`, `return 1`");
        assert_eq!(ago(None, 0), "unknown");
        assert_eq!(ago(Some(0.0), 1000), "just now");
        assert_eq!(ago(Some(0.0), 30_000), "30 s ago");
        assert_eq!(ago(Some(0.0), 600_000), "10 min ago");
        assert_eq!(ago(Some(0.0), 3 * 3_600_000), "3 h ago");
        assert_eq!(ago(Some(0.0), 179 * 3_600_000), "7 d ago");
        assert_eq!(idle_for(60_000), "1 minute");
        assert_eq!(idle_for(5 * 3_600_000), "5 hours");
        assert_eq!(idle_for(179 * 3_600_000), "7 days");
    }
}
