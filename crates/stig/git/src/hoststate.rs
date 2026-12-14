//! A work's state as its host reports it (spec/distributed.md §11 item 6, spec/hooks.md §12 "A work with no
//! directory"): for a workspace attached with no directory (`workspace attach --no-dir`: the agent works in a sandbox
//! mascc can't read), each file that differs from the work's base, with its blob id at the base and now and the hunks
//! between them, as one command run in the sandbox prints them (`git diff -U0 --full-index <base>`). The host sends it
//! with the generic hook's writing events (`state`); it is **cumulative**: every file that differs from the base, so
//! each report replaces the last, and a file it doesn't list is at its base.
//!
//! mascc keeps the last report per workspace (a file in the state directory) and reads the work through it
//! ([`StateContent`]): which files changed, their hunks and their blob ids are exact; the text of a changed file is
//! known only when its blob is in the repository's objects (the host may have pushed it), else reading it is an error,
//! so nothing quotes code it hasn't got. A call's writes are what its report changed against the report before
//! ([`delta`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use mascc_stig_core::workspace::{Content, ContentError, Hunk, Workspace};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::git::{blob_at, diff_hunks, git_maybe, merge_base, parse_hunks, sort_js};

/// The file, in a local attachment's private git dir, that holds its last state.
pub const STATE_FILE: &str = "mascc-state.json";
/// The directory of the state directory holding the last state of other hosts' works (applied from their logs).
pub const FOREIGN_DIR: &str = "host-state";
/// The most files one report may list.
pub const MAX_FILES: usize = 20_000;
/// The most hunks one file may have.
pub const MAX_HUNKS: usize = 100_000;

/// One file of a report: its path (relative to the work's checkout), its blob at the base (None: added) and now
/// (None: deleted), and its hunks against the base as `git diff -U0` numbers them, `[oldStart, oldCount, newStart,
/// newCount]` (None: not given, a binary file: the whole file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    pub path: String,
    pub base: Option<String>,
    pub blob: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hunks: Option<Vec<[i64; 4]>>,
    /// The symbols its host computed from the text it has (a work under `sync.content: metadata`, spec/distributed.md
    /// §7): what another host judges the file's definitions and uses by, without its text. None: not computed (a
    /// sandbox's state, a file mascc can't parse).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbols: Option<FileSymbols>,
}

/// A file's symbols as its host computed them (names, kinds and lines: never their text).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSymbols {
    /// Definitions of the base whose signature the work changed, or which it removed or renamed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<ReportedChange>,
    /// Definitions of the work's version whose lines it changed: `[start, end]` in its version, and which facets
    /// (`signature`, `body`) the changed lines touch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touched: Vec<ReportedSymbol>,
    /// The names its changed lines call (sorted, unique).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
}

/// A definition whose signature a work changed (`change`: `changed`) or which it removed or renamed (`removed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedChange {
    pub qualname: String,
    pub name: String,
    pub kind: String,
    pub change: String,
    /// Its lines in the base.
    pub lines: [i64; 2],
}

/// A definition of a work's version that its changed lines touch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedSymbol {
    pub qualname: String,
    pub kind: String,
    pub lines: [i64; 2],
    pub facets: Vec<String>,
}

impl FileState {
    /// Its hunks as mascc's [`Hunk`]s (a zero-length side is "before line start + 1", as [`parse_hunks`] makes it).
    pub fn hunks(&self) -> Option<Vec<Hunk>> {
        Some(self.hunks.as_ref()?.iter().map(|h| to_hunk(*h)).collect())
    }
}

fn to_hunk([os, ol, ns, nl]: [i64; 4]) -> Hunk {
    Hunk { old: if ol == 0 { (os + 1, os) } else { (os, os + ol - 1) }, new: if nl == 0 { (ns + 1, ns) } else { (ns, ns + nl - 1) } }
}

/// A work's last report, as kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkState {
    /// The work's base commit (the attach's).
    pub base: String,
    /// A checkout of the repository: where mascc runs git for it.
    pub coordinator: String,
    pub files: Vec<FileState>,
    /// When it was reported (ms).
    pub at: i64,
}

impl WorkState {
    pub fn file(&self, path: &str) -> Option<&FileState> {
        self.files.iter().find(|f| f.path == path)
    }
}

fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The generic event's `state`, checked: what is wrong with it (one line), else its files.
pub fn parse(v: &Value) -> Result<Vec<FileState>, String> {
    let Value::Array(items) = v else { return Err("`state` is not an array".into()) };
    if items.len() > MAX_FILES {
        return Err(format!("`state` lists more than {MAX_FILES} files"));
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        let at = |what: &str| format!("`state[{i}]` {what}");
        let Value::Object(o) = it else { return Err(at("is not an object")) };
        let path = match o.get("path") {
            Some(Value::String(p)) => p.clone(),
            _ => return Err(at("has no `path` (a string)")),
        };
        let bad_path = path.is_empty()
            || path.starts_with('/')
            || path.contains('\\')
            || path.chars().any(char::is_control)
            || path.split('/').any(|c| c.is_empty() || c == "." || c == "..");
        if bad_path {
            return Err(at(&format!("has `path` {}: give it relative to the work's checkout, with no `.` or `..`", Value::String(path))));
        }
        if !seen.insert(path.clone()) {
            return Err(at(&format!("repeats the path {}", Value::String(path))));
        }
        let oid = |k: &str| match o.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if is_oid(s) => Ok(Some(s.clone())),
            Some(_) => Err(at(&format!("has a `{k}` that is not a blob id (40 or 64 lowercase hex digits) or null"))),
        };
        let (base, blob) = (oid("base")?, oid("blob")?);
        if base.is_none() && blob.is_none() {
            return Err(at("has neither `base` nor `blob`: a file is at least at one of them"));
        }
        if base.is_some() && base == blob {
            return Err(at("has `blob` equal to `base`: list only files that differ from the base"));
        }
        let hunks = match o.get("hunks") {
            None | Some(Value::Null) => None,
            Some(Value::Array(hs)) if hs.len() <= MAX_HUNKS => {
                let mut v = Vec::with_capacity(hs.len());
                for h in hs {
                    let n: Option<Vec<i64>> = h.as_array().map(|a| a.iter().filter_map(Value::as_i64).filter(|n| *n >= 0).collect());
                    match n.as_deref() {
                        Some(&[a, b, c, d]) if h.as_array().is_some_and(|x| x.len() == 4) => v.push([a, b, c, d]),
                        _ => return Err(at("has a hunk that is not [oldStart, oldCount, newStart, newCount] (whole numbers, 0 or more)")),
                    }
                }
                Some(v)
            }
            Some(_) => return Err(at(&format!("has `hunks` that is not an array of at most {MAX_HUNKS} hunks"))),
        };
        out.push(FileState { path, base, blob, hunks, symbols: None });
    }
    Ok(out)
}

/// The files that differ between the commits `base` and `commit` (run in `cwd`, a repository with both), as a state
/// reports them: each with its blob at `base` and at `commit` and its hunks (None for a binary file). None when git
/// fails. What a host sends for a work under `sync.content: metadata` (spec/distributed.md §7) instead of its text.
pub fn of_commits(cwd: impl AsRef<std::path::Path>, base: &str, commit: &str) -> Option<Vec<FileState>> {
    let cwd = cwd.as_ref();
    let raw = git_maybe(cwd, &["-c", "core.quotePath=false", "diff-tree", "-r", "-z", "--no-renames", "--no-abbrev", base, commit])?;
    let zero = |o: &str| o.bytes().all(|b| b == b'0');
    let mut out = vec![];
    let mut it = raw.split('\0').filter(|s| !s.is_empty());
    while let (Some(meta), Some(path)) = (it.next(), it.next()) {
        // `:<old mode> <new mode> <old blob> <new blob> <status>`
        let f: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let (Some(old), Some(new)) = (f.get(2), f.get(3)) else { continue };
        let (old_mode, new_mode) = (f.first().copied().unwrap_or(""), f.get(1).copied().unwrap_or(""));
        // A submodule or a symlink is not a file whose lines mascc reads.
        if [old_mode, new_mode].iter().any(|m| m.starts_with("16") || m.starts_with("12")) {
            continue;
        }
        let base_blob = (!zero(old)).then(|| old.to_string());
        let blob = (!zero(new)).then(|| new.to_string());
        let hunks: Vec<[i64; 4]> = crate::git::diff_hunks(cwd, base, commit, path).into_iter().map(from_hunk).collect();
        let binary = hunks.is_empty() && base_blob.is_some() && blob.is_some();
        out.push(FileState { path: path.to_string(), base: base_blob, blob, hunks: (!binary).then_some(hunks), symbols: None });
    }
    Some(out)
}

/// A [`Hunk`] as a state numbers it (`[oldStart, oldCount, newStart, newCount]`, as `git diff -U0`): the inverse of
/// [`FileState::hunks`].
fn from_hunk(h: Hunk) -> [i64; 4] {
    let side = |(a, b): (i64, i64)| if b < a { (a - 1, 0) } else { (a, b - a + 1) };
    let ((os, ol), (ns, nl)) = (side(h.old), side(h.new));
    [os, ol, ns, nl]
}

/// Where the last state of `ws` is kept: in its attachment's private git dir when it is this machine's (closing the
/// attachment removes it), else (another host's work, from its log) under [`FOREIGN_DIR`].
pub fn file_of(ws: &Workspace) -> PathBuf {
    let data = crate::attached::repository_dir_of(ws);
    if ws.is_here() {
        crate::attached::git_dir(&data, &ws.id).join(STATE_FILE)
    } else {
        data.join(FOREIGN_DIR).join(format!("{}.json", ws.id))
    }
}

/// The last state of `ws` (None: none reported).
pub fn load(ws: &Workspace) -> Option<WorkState> {
    serde_json::from_str(&fs::read_to_string(file_of(ws)).ok()?).ok()
}

/// Keep `s` as the last state of `ws`.
pub fn save(ws: &Workspace, s: &WorkState) -> std::io::Result<()> {
    let f = file_of(ws);
    if let Some(d) = f.parent() {
        fs::create_dir_all(d)?;
    }
    let tmp = f.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(s).map_err(std::io::Error::other)?)?;
    fs::rename(&tmp, &f)
}

/// The text of `path` at the base of `ws`'s last state (None: no state, or not there): what symbol judgement takes for
/// a file whose text is in the sandbox, so that its definitions are judged unchanged rather than removed.
pub fn base_text(ws: &Workspace, path: &str) -> Option<String> {
    let s = load(ws)?;
    crate::git::blob_bytes(&s.coordinator, &s.base, path).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Forget the last state of `ws`.
pub fn clear(ws: &Workspace) {
    let _ = fs::remove_file(file_of(ws));
}

/// What one report changed in one file, against the report before: a call's write of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    pub path: String,
    /// The file's blob before (None: it didn't exist) and after (None: deleted).
    pub before: Option<String>,
    pub after: Option<String>,
    /// The changed lines: `old` in the version before, `new` in the version after. None: not known (no hunks given,
    /// a binary file): the whole file.
    pub hunks: Option<Vec<Hunk>>,
}

/// The base line `x`'s line in a version whose hunks against the base are `hs`: (first, last) line it may be (a line
/// inside a changed range may be any of its new lines).
fn map_line(hs: &[Hunk], x: i64) -> (i64, i64) {
    let mut shift = 0;
    for h in hs {
        let (oa, ob) = h.old;
        let (na, nb) = h.new;
        if ob >= oa && (oa..=ob).contains(&x) {
            return (na, nb.max(na));
        }
        // A range entirely before x (an insertion before x included) moves it.
        if ob < x {
            shift += (nb - na + 1) - (ob - oa + 1);
        }
    }
    (x + shift, x + shift)
}

/// The changes of `now`'s hunks (against the base) that `prev`'s (the version before, against the same base) don't
/// have, in the coordinates of the version before (`old`) and of `now` (`new`). A hunk of both, with the same base
/// lines and the same number of new lines, is the earlier change (its place may have moved). When every hunk is one of
/// both but the file still changed (an edit inside an earlier change's lines), the hunks that cover an earlier change
/// are the call's.
fn changed_hunks(prev: &[Hunk], now: &[Hunk]) -> Vec<Hunk> {
    let key = |h: &Hunk| (h.old, h.new.1 - h.new.0);
    let before: BTreeSet<((i64, i64), i64)> = prev.iter().map(key).collect();
    let mut new: Vec<&Hunk> = now.iter().filter(|h| !before.contains(&key(h))).collect();
    if new.is_empty() {
        new = now.iter().collect();
    }
    new.into_iter()
        .map(|h| {
            let (a, b) = h.old;
            let old = if b < a {
                // An insertion before base line a: before its line in the version before.
                let p = map_line(prev, a).0;
                (p, p - 1)
            } else {
                (map_line(prev, a).0, map_line(prev, b).1)
            };
            Hunk { old, new: h.new }
        })
        .collect()
}

/// What `now` (a report) changed against `prev` (the report before; None: none, the work is at its base): one
/// [`Delta`] per file whose blob differs, in path order.
pub fn delta(prev: Option<&[FileState]>, now: &[FileState]) -> Vec<Delta> {
    let prev: BTreeMap<&str, &FileState> = prev.unwrap_or(&[]).iter().map(|f| (f.path.as_str(), f)).collect();
    let now_by: BTreeMap<&str, &FileState> = now.iter().map(|f| (f.path.as_str(), f)).collect();
    let paths: BTreeSet<&str> = prev.keys().chain(now_by.keys()).copied().collect();
    let mut out = vec![];
    for p in paths {
        match (prev.get(p), now_by.get(p)) {
            (None, Some(n)) => out.push(Delta { path: p.into(), before: n.base.clone(), after: n.blob.clone(), hunks: n.hunks() }),
            (Some(b), None) => {
                // Back at its base: the earlier change undone (its lines the other way round).
                let hunks = b.hunks().map(|hs| hs.iter().map(|h| Hunk { old: h.new, new: h.old }).collect());
                out.push(Delta { path: p.into(), before: b.blob.clone(), after: b.base.clone(), hunks });
            }
            (Some(b), Some(n)) if b.blob != n.blob => {
                let hunks = match (b.hunks(), n.hunks()) {
                    (Some(bh), Some(nh)) if b.base == n.base && b.blob.is_some() && n.blob.is_some() => Some(changed_hunks(&bh, &nh)),
                    _ => None,
                };
                out.push(Delta { path: p.into(), before: b.blob.clone(), after: n.blob.clone(), hunks });
            }
            _ => {}
        }
    }
    out
}

/// A work read through its host's last report: the base commit's files, but those the report lists.
pub struct StateContent {
    s: WorkState,
}

impl StateContent {
    pub fn new(s: WorkState) -> StateContent {
        StateContent { s }
    }

    fn has_object(&self, oid: &str) -> bool {
        git_maybe(&self.s.coordinator, &["cat-file", "-e", &format!("{oid}^{{blob}}")]).is_some()
    }

    fn base_blob(&self, path: &str) -> Option<String> {
        blob_at(&self.s.coordinator, &self.s.base, path)
    }

    /// The blob of `path` at `commit`.
    fn blob_in(&self, commit: &str, path: &str) -> Option<String> {
        if commit == self.s.base {
            return self.base_blob(path);
        }
        blob_at(&self.s.coordinator, commit, path)
    }
}

impl Content for StateContent {
    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ContentError> {
        match self.s.file(path) {
            Some(f) => match &f.blob {
                None => Ok(None),
                Some(b) if self.has_object(b) => Ok(crate::git::git_bytes(&self.s.coordinator, &["cat-file", "blob", b], &[]).ok()),
                Some(b) => Err(ContentError::Other(format!("{path}: its text is in its host's sandbox (blob {}); mascc has its changed lines and blob ids only", &b[..10]))),
            },
            None => Ok(crate::git::blob_bytes(&self.s.coordinator, &self.s.base, path)),
        }
    }

    fn blob_oid(&self, path: &str) -> Result<Option<String>, ContentError> {
        Ok(match self.s.file(path) {
            Some(f) => f.blob.clone(),
            None => self.base_blob(path),
        })
    }

    /// A file it lists: when its host reported it.
    fn modified_ms(&self, path: &str) -> Option<f64> {
        self.s.file(path).map(|_| self.s.at as f64)
    }

    fn describe(&self) -> String {
        "the state its host reported (its directory is in a sandbox)".into()
    }

    fn head(&self) -> Option<String> {
        Some(self.s.base.clone())
    }

    fn base(&self, target_tip: &str, head: Option<&str>) -> Option<String> {
        merge_base(&self.s.coordinator, target_tip, head.unwrap_or(&self.s.base))
    }

    fn changed_since(&self, commit: &str) -> Vec<String> {
        let mut out: Vec<String> = if commit == self.s.base {
            self.s.files.iter().map(|f| f.path.clone()).collect()
        } else {
            // A file the report doesn't list is at the base: it differs from `commit` where the base does; one it
            // lists, where its blob does.
            let listed: BTreeSet<&str> = self.s.files.iter().map(|f| f.path.as_str()).collect();
            let mut v: Vec<String> = crate::git::changed_files(&self.s.coordinator, commit, &self.s.base).into_iter().filter(|p| !listed.contains(p.as_str())).collect();
            v.extend(self.s.files.iter().filter(|f| self.blob_in(commit, &f.path) != f.blob).map(|f| f.path.clone()));
            v
        };
        sort_js(&mut out);
        out.dedup();
        out
    }

    fn hunks_since(&self, commit: &str, path: &str) -> Vec<Hunk> {
        let Some(f) = self.s.file(path) else {
            return diff_hunks(&self.s.coordinator, commit, &self.s.base, path);
        };
        let from = self.blob_in(commit, path);
        if from == f.base {
            return f.hunks().unwrap_or_default();
        }
        // Another starting point: a diff of the two blobs when both are here, else the report's hunks (the lines it
        // changed against its base: the closest it has).
        let at = |o: &Option<String>| o.as_deref().filter(|b| self.has_object(b)).map(str::to_string);
        match (at(&from), at(&f.blob)) {
            (Some(a), Some(b)) => parse_hunks(&git_maybe(&self.s.coordinator, &["diff", "-U0", "--no-color", &a, &b]).unwrap_or_default()),
            _ => f.hunks().unwrap_or_default(),
        }
    }

    fn list_files(&self, under: &str) -> Option<Vec<String>> {
        let mut args = vec!["ls-tree", "-r", "--name-only", "--full-tree", self.s.base.as_str()];
        if !under.is_empty() {
            args.push("--");
            args.push(under);
        }
        let mut files: BTreeSet<String> = git_maybe(&self.s.coordinator, &args)?.lines().filter(|f| !f.is_empty()).map(str::to_string).collect();
        for f in self.s.files.iter().filter(|f| f.path.starts_with(under)) {
            if f.blob.is_some() {
                files.insert(f.path.clone());
            } else {
                files.remove(&f.path);
            }
        }
        Some(files.into_iter().collect())
    }

    /// Not known: the text of its changed files is in the sandbox.
    fn grep(&self, _pattern: &str, _ignore_case: bool, _pathspecs: &[String]) -> Option<Vec<String>> {
        None
    }

    /// None: its files are not in the repository.
    fn snapshot(&self) -> Option<String> {
        None
    }

    fn status(&self) -> Option<String> {
        let lines: Vec<String> = self
            .s
            .files
            .iter()
            .map(|f| match (&f.base, &f.blob) {
                (None, _) => format!("?? {}", f.path),
                (_, None) => format!(" D {}", f.path),
                _ => format!(" M {}", f.path),
            })
            .collect();
        Some(lines.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_state_s_hunks_round_trip_through_mascc_s() {
        for h in [[3, 1, 3, 1], [0, 0, 1, 4], [5, 2, 4, 0], [7, 0, 8, 3]] {
            assert_eq!(from_hunk(to_hunk(h)), h, "{h:?}");
        }
    }

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";
    const C: &str = "3333333333333333333333333333333333333333";

    fn f(path: &str, base: Option<&str>, blob: Option<&str>, hunks: &[[i64; 4]]) -> FileState {
        FileState { path: path.into(), base: base.map(str::to_string), blob: blob.map(str::to_string), hunks: Some(hunks.to_vec()), symbols: None }
    }

    #[test]
    fn a_report_is_checked() {
        let ok = parse(&json!([{ "path": "src/a.py", "base": A, "blob": B, "hunks": [[3, 1, 3, 2]] }, { "path": "new.txt", "base": null, "blob": C }])).unwrap();
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].hunks(), Some(vec![Hunk { old: (3, 3), new: (3, 4) }]));
        assert_eq!(ok[1].hunks, None);
        for bad in [
            json!({}),
            json!([{ "path": "/abs", "base": A, "blob": B }]),
            json!([{ "path": "a/../b", "base": A, "blob": B }]),
            json!([{ "path": "a", "base": null, "blob": null }]),
            json!([{ "path": "a", "base": A, "blob": A }]),
            json!([{ "path": "a", "base": "xyz", "blob": B }]),
            json!([{ "path": "a", "base": A, "blob": B, "hunks": [[1, 2, 3]] }]),
            json!([{ "path": "a", "base": A, "blob": B, "hunks": [[1, -2, 3, 4]] }]),
            json!([{ "path": "a", "base": A, "blob": B }, { "path": "a", "base": A, "blob": C }]),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_calls_writes_are_what_its_report_changed() {
        // First change of a file: its hunks against the base, exactly.
        let one = [f("a.py", Some(A), Some(B), &[[10, 2, 10, 3]])];
        let d = delta(None, &one);
        assert_eq!(d, vec![Delta { path: "a.py".into(), before: Some(A.into()), after: Some(B.into()), hunks: Some(vec![Hunk { old: (10, 11), new: (10, 12) }]) }]);
        // A second change above it: only the new hunk, in the earlier version's lines (the earlier hunk moved down).
        let two = [f("a.py", Some(A), Some(C), &[[2, 0, 3, 2], [10, 2, 12, 3]])];
        let d = delta(Some(&one), &two);
        assert_eq!(d[0].hunks, Some(vec![Hunk { old: (3, 2), new: (3, 4) }]));
        assert_eq!((d[0].before.as_deref(), d[0].after.as_deref()), (Some(B), Some(C)));
        // A change below the earlier one: in the earlier version, its lines moved by the earlier change's growth.
        let three = [f("a.py", Some(A), Some(C), &[[10, 2, 10, 3], [20, 1, 21, 1]])];
        assert_eq!(delta(Some(&one), &three)[0].hunks, Some(vec![Hunk { old: (21, 21), new: (21, 21) }]));
        // The same report again: nothing.
        assert!(delta(Some(&one), &one).is_empty());
        // Back at the base: the earlier change undone.
        let d = delta(Some(&one), &[]);
        assert_eq!(d[0].hunks, Some(vec![Hunk { old: (10, 12), new: (10, 11) }]));
        assert_eq!(d[0].after.as_deref(), Some(A));
        // Edited inside its earlier change (same lines, new text): that change's lines.
        let again = [f("a.py", Some(A), Some(C), &[[10, 2, 10, 3]])];
        assert_eq!(delta(Some(&one), &again)[0].hunks, Some(vec![Hunk { old: (10, 12), new: (10, 12) }]));
        // Deleted, and no hunks: the whole file.
        let gone = [FileState { path: "a.py".into(), base: Some(A.into()), blob: None, hunks: None, symbols: None }];
        assert_eq!(delta(Some(&one), &gone)[0].hunks, None);
    }
}
