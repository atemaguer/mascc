//! Tool call → observed accesses. `capture_pre` runs in PreToolUse (sees the file before the
//! tool runs); `capture_accesses` runs in PostToolUse and combines the pre-state with the post-state and the tool's
//! response. Tool inputs and responses are JSON values; every response field is optional.
//!
//! The access types (`AccessRecord`, `ResourceKey`, `FileSnap`, `PreState`) are mascc-stig-core's.

use std::collections::HashSet;
use std::sync::OnceLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::js::{escape_regex, posix, slice_utf16_prefix, stable_json, utf16_cmp, utf16_len};
pub use mascc_stig_core::types::{AccessMode, AccessRecord, FileSnap, PreState, ResourceKey};
use mascc_stig_core::linediff::changed_ranges;
use mascc_stig_core::patch::{parse_patch, patch_text, PatchFile};
use mascc_stig_core::ranges::{count_lines, edit_ranges, patch_ranges, read_range, EditRange};
use crate::shell::{analyze_shell, parse_search_output, Command, ReadRange, ShellAnalysis, ShellRead};
use crate::Range;

const MAX_HASH_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MATCHES: usize = 500;
const MAX_GREP_READS: i64 = 100;
const MAX_PREIMAGE_UNITS: usize = 512 * 1024;
const MAX_WATCHED: usize = 200;
const MAX_WRITTEN_TEXT: usize = 4096;

/// Git blob object id (sha1 of "blob <len>\0<content>"); matches `git hash-object`. mascc-stig-core's.
pub use mascc_stig_core::home::blob_oid;

/// Where a tool call runs: its directory and the repository's workspace roots (real paths).
#[derive(Clone, Debug, Default)]
pub struct ExtractCtx {
    pub cwd: String,
    pub workspaces: Vec<String>,
    /// The ids of the workspaces among `workspaces` that aren't of the local kind (clones), by root.
    pub ids: std::collections::HashMap<String, String>,
}

// ---------------------------------------------------------------- paths

/// `path.resolve(p)` (absolute `p`) or `path.resolve(cwd, p)`.
pub fn resolve(cwd: &str, p: &str) -> String {
    let joined = if p.starts_with('/') { p.to_string() } else { format!("{cwd}/{p}") };
    let n = posix::normalize(&joined);
    if n.len() > 1 {
        n.trim_end_matches('/').to_string()
    } else {
        n
    }
}

fn abs_path(p: &str, cwd: &str) -> String {
    if p.starts_with('/') {
        p.to_string()
    } else {
        resolve(cwd, p)
    }
}

/// realpath of p, or of its nearest existing ancestor with the rest re-appended (for not-yet-created files).
pub fn real_path_loose(p: &str) -> String {
    let start = resolve("/", p);
    let mut cur = start.clone();
    let mut rest: Vec<String> = Vec::new();
    loop {
        if let Ok(r) = std::fs::canonicalize(&cur) {
            let mut out = r.to_string_lossy().into_owned();
            for part in rest.iter().rev() {
                out = posix::join(&[&out, part]);
            }
            return out;
        }
        let parent = posix::dirname(&cur);
        if parent == cur {
            return start;
        }
        rest.push(posix::basename(&cur));
        cur = parent;
    }
}

/// A path's workspace and workspace-relative path (longest-prefix match, so nested workspaces win).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Located {
    pub workspace_root: String,
    pub rel: String,
}

pub fn locate(abs: &str, roots: &[String]) -> Option<Located> {
    let real = real_path_loose(abs);
    let mut best: Option<&String> = None;
    for root in roots {
        if (real == *root || real.starts_with(&format!("{root}/"))) && best.is_none_or(|b| root.len() > b.len()) {
            best = Some(root);
        }
    }
    let best = best?;
    let rel = if real == *best { String::new() } else { real[best.len() + 1..].to_string() };
    Some(Located { workspace_root: best.clone(), rel })
}

/// The id of the workspace on this machine whose root is `root`: a clone's (`ctx.ids`), else the local kind's.
fn workspace_id(root: &str, ctx: &ExtractCtx) -> String {
    ctx.ids.get(root).cloned().unwrap_or_else(|| mascc_stig_git::kinds::local().id(mascc_stig_core::this_machine(), root))
}

/// A path's resource, and the id of the workspace whose copy it is (None: outside every workspace).
fn file_resource(abs: &str, ctx: &ExtractCtx) -> (ResourceKey, Option<String>) {
    let key = |scope: &str, path: String| ResourceKey { kind: "file".into(), scope: scope.into(), path, symbol: String::new(), facet: String::new(), predicate: String::new() };
    match locate(abs, &ctx.workspaces) {
        Some(l) => (key("repo", l.rel), Some(workspace_id(&l.workspace_root, ctx))),
        None => (key("external", resolve("/", abs)), None),
    }
}

/// Workspace-relative form of a path for predicates, so the same search in two workspaces compares equal.
fn portable_path(abs: &str, ctx: &ExtractCtx) -> (String, &'static str, Option<String>) {
    match locate(abs, &ctx.workspaces) {
        Some(l) => (if l.rel.is_empty() { ".".into() } else { l.rel }, "repo", Some(workspace_id(&l.workspace_root, ctx))),
        None => (resolve("/", abs), "external", None),
    }
}

fn predicate_key(scope: &str, predicate: String) -> ResourceKey {
    ResourceKey { kind: "predicate".into(), scope: scope.into(), path: String::new(), symbol: String::new(), facet: String::new(), predicate }
}

// ---------------------------------------------------------------- snapshots

/// A file's state now, with its text (None: binary, too large, unreadable).
pub fn snapshot(abs: &str) -> (FileSnap, Option<String>) {
    let missing = |exists| (FileSnap { abs: abs.into(), exists, oid: None, lines: None }, None);
    let Ok(st) = std::fs::metadata(abs) else { return missing(false) };
    if !st.is_file() || st.len() > MAX_HASH_BYTES {
        return missing(st.is_file());
    }
    let Ok(buf) = std::fs::read(abs) else { return missing(false) };
    let binary = buf[..buf.len().min(8000)].contains(&0);
    let text = (!binary).then(|| String::from_utf8_lossy(&buf).into_owned());
    let lines = text.as_deref().map(count_lines);
    (FileSnap { abs: abs.into(), exists: true, oid: Some(blob_oid(&buf)), lines }, text)
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn obj(v: &Value) -> Option<&Map<String, Value>> {
    v.as_object()
}

fn finite_num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|x| x.is_finite())
}

/// The file a Read/Edit/Write/MultiEdit/NotebookEdit call names.
pub fn target_path<'a>(tool: &str, input: &'a Value) -> Option<&'a str> {
    match tool {
        "NotebookEdit" => str_of(input, "notebook_path"),
        "Read" | "Edit" | "Write" | "MultiEdit" => str_of(input, "file_path"),
        _ => None,
    }
}

// ---------------------------------------------------------------- PreToolUse

/// Snapshot files a describing-less writer will touch, keeping their text for the Post diff.
fn pre_images(paths: &[String], ctx: &ExtractCtx) -> PreState {
    let mut state = PreState { files: Vec::new(), texts: Some(IndexMap::new()), ..Default::default() };
    let uniq: IndexSet<String> = paths.iter().map(|x| abs_path(x, &ctx.cwd)).collect();
    for p in uniq {
        let (file, text) = snapshot(&p);
        state.files.push(file);
        if let Some(t) = text.filter(|t| utf16_len(t) <= MAX_PREIMAGE_UNITS) {
            state.texts.as_mut().unwrap().insert(p, t);
        }
    }
    state
}

/// Files an apply_patch will touch (sources, destinations of moves).
pub fn patch_targets(input: &Value) -> Vec<PatchFile> {
    patch_text(input).map(|t| parse_patch(&t)).unwrap_or_default()
}

fn patch_paths(targets: &[PatchFile]) -> Vec<String> {
    targets.iter().flat_map(|t| std::iter::once(t.path.clone()).chain(t.move_to.clone())).collect()
}

/// Files a tool call will write, as absolute paths (any agent): the basis for write leases.
pub fn write_targets(tool: &str, input: &Value, cwd: &str) -> Vec<String> {
    match tool {
        "apply_patch" => patch_paths(&patch_targets(input)).iter().map(|p| abs_path(p, cwd)).collect(),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => target_path(tool, input).map(|p| vec![abs_path(p, cwd)]).unwrap_or_default(),
        "Bash" => shell_of(input).map(|a| a.writes.iter().map(|w| abs_path(&w.path, cwd)).collect()).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Shell analysis of a Bash call's command (Claude Code: string; Codex: string or argv).
pub fn shell_of(input: &Value) -> Option<ShellAnalysis> {
    match input.get("command") {
        Some(Value::String(s)) => Some(analyze_shell(Command::Line(s))),
        Some(Value::Array(a)) => {
            let argv: Option<Vec<&str>> = a.iter().map(Value::as_str).collect();
            Some(match argv {
                Some(v) => analyze_shell(Command::Argv(&v)),
                None => ShellAnalysis { opaque: true, ..Default::default() },
            })
        }
        _ => None,
    }
}

pub fn capture_pre(tool: &str, input: &Value, ctx: &ExtractCtx) -> Option<PreState> {
    if unseen(input) {
        return None; // its name may be any tool's: only its watch (watch_files) says what it changed
    }
    if tool == "Bash" {
        // Reads/writes understood from the command. Writes keep pre-image texts for the Post diff; reads only need a
        // version stamp of what the command will see.
        let a = shell_of(input)?;
        if a.reads.is_empty() && a.writes.is_empty() {
            return None;
        }
        let mut state = pre_images(&a.writes.iter().map(|w| w.path.clone()).collect::<Vec<_>>(), ctx);
        for r in &a.reads {
            let abs = abs_path(&r.path, &ctx.cwd);
            if state.file(&abs).is_some() {
                continue;
            }
            state.files.push(snapshot(&abs).0);
        }
        return Some(state);
    }
    if tool == "apply_patch" {
        let targets = patch_targets(input);
        return (!targets.is_empty()).then(|| pre_images(&patch_paths(&targets), ctx));
    }
    let p = target_path(tool, input)?;
    // Write replaces the whole file but usually changes a few lines: keep the pre-image to diff in Post.
    if tool == "Write" {
        return Some(pre_images(&[p.to_string()], ctx));
    }
    let (file, text) = snapshot(&abs_path(p, &ctx.cwd));
    let mut state = PreState { files: vec![file], ..Default::default() };
    match (text, tool) {
        (Some(text), "Edit") => {
            let replace_all = input.get("replace_all") == Some(&Value::Bool(true));
            state.edits = Some(edit_ranges(&text, str_of(input, "old_string").unwrap_or(""), str_of(input, "new_string").unwrap_or(""), replace_all));
        }
        (Some(text), "MultiEdit") if input.get("edits").is_some_and(Value::is_array) => {
            // Sequential edits: later ranges are in intermediate coordinates (approximate).
            let mut cur = text;
            let mut edits = Vec::new();
            for e in input["edits"].as_array().unwrap() {
                let old = str_of(e, "old_string").unwrap_or("");
                let new = str_of(e, "new_string").unwrap_or("");
                let all = e.as_object().and_then(|o| o.get("replace_all")) == Some(&Value::Bool(true));
                edits.extend(edit_ranges(&cur, old, new, all));
                cur = if all { crate::js::split_join(&cur, old, new) } else { cur.replacen(old, new, 1) };
            }
            state.edits = Some(edits);
        }
        _ => {}
    }
    Some(state)
}

/// Git commands that rewrite the workspace from the repository: what they change is not the agent's writing.
fn git_rewrites() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let s = r"[\t\n\x0B\x0C\r \xA0\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";
        let ns = r"[^\t\n\x0B\x0C\r \xA0\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";
        Regex::new(&format!(r"(?-u:\b)git{s}+(?:-{ns}+{s}+)*(?:stash|merge|rebase|cherry-pick|revert|pull|reset|checkout|restore|switch)(?-u:\b)")).unwrap()
    })
}

/// The `tool_input` key that marks a host's tool mascc knows nothing of (a generic `other`, spec/hooks.md §12): it may
/// have written anything, so it is watched as a shell command mascc can't follow is, whatever its tool name.
pub const UNSEEN: &str = "mascc_unseen";

/// Is this call a host's tool mascc knows nothing of ([`UNSEEN`])?
pub fn unseen(input: &Value) -> bool {
    input.get(UNSEEN) == Some(&Value::Bool(true))
}

/// Is this a shell command mascc can't follow, and not one that rewrites the workspace from git, or a host's tool mascc
/// knows nothing of ([`unseen`])? Such a call is watched: what it changes in the workspace is recorded as the work's
/// writes ([`watch_files`], [`watch_clean`]).
pub fn watches(tool: &str, input: &Value) -> bool {
    if unseen(input) {
        return true;
    }
    if tool != "Bash" {
        return false;
    }
    shell_of(input).is_some_and(|a| a.opaque) && !rewrites_from_git(input)
}

/// Does this shell command run a git command that rewrites the workspace from the repository (a merge, a rebase, a
/// pull, a checkout...)? What it changes there is git's, not the agent's writing.
pub fn rewrites_from_git(input: &Value) -> bool {
    let cmd = match input.get("command") {
        Some(Value::Array(v)) => v.iter().map(|x| if x.is_null() { String::new() } else { crate::js::to_js_string(x) }).collect::<Vec<_>>().join(" "),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    git_rewrites().is_match(&cmd)
}

/// Post of a watched command (PreState `dirty` set at Pre): the files `dirty_now` lists that were not dirty at Pre were
/// HEAD's then, so HEAD's text (`head_text`; None: not in HEAD, the command created it) is their exact pre-image. They
/// are added to the watched files, so the command's changes to a file the work had not written before are recorded
/// with their text and time, as for one it had. `root`: the workspace root the paths are relative to.
pub fn watch_clean(state: &mut PreState, root: &str, dirty_now: &[String], head_text: impl Fn(&str) -> Option<Vec<u8>>) {
    let Some(before) = state.dirty.take() else { return };
    let before: HashSet<&str> = before.iter().map(String::as_str).collect();
    let mut watched = state.watched.take().unwrap_or_default();
    let mut texts = state.texts.take().unwrap_or_default();
    for rel in dirty_now.iter().filter(|r| !before.contains(r.as_str())) {
        if watched.len() >= MAX_WATCHED {
            break;
        }
        let abs = resolve("/", &crate::js::posix::join(&[root, rel]));
        if state.file(&abs).is_some() {
            continue; // snapshotted at Pre: diffed against that
        }
        match head_text(rel) {
            Some(bytes) => {
                let binary = bytes[..bytes.len().min(8000)].contains(&0);
                let text = std::str::from_utf8(&bytes).ok().filter(|t| !binary && utf16_len(t) <= MAX_PREIMAGE_UNITS).map(str::to_string);
                let Some(text) = text else { continue }; // binary or too large: nothing to diff
                state.files.push(FileSnap { abs: abs.clone(), exists: true, oid: Some(blob_oid(&bytes)), lines: Some(count_lines(&text)) });
                texts.insert(abs.clone(), text);
            }
            None => {
                if snapshot(&abs).1.is_none() {
                    continue; // a binary file it made (`__pycache__/*.pyc`), or one it made and removed: no lines
                }
                state.files.push(FileSnap { abs: abs.clone(), exists: false, oid: None, lines: None });
            }
        }
        watched.push(abs);
    }
    state.watched = Some(watched);
    state.texts = Some(texts);
}

/// A pre-image of `abs` from what the work had before the call as far as mascc knows, for a write whose PreToolUse
/// gave none (no pre event, or one that came after the write): `bytes` is that version of the file (None: the work
/// had no such file). A binary or too large file gets no text: its write is a whole-file write. [`diff_write`] then
/// diffs it against the file now.
pub fn known_pre(state: &mut PreState, abs: &str, bytes: Option<&[u8]>) {
    let abs = resolve("/", abs);
    state.files.retain(|f| f.abs != abs);
    let texts = state.texts.get_or_insert_with(IndexMap::new);
    texts.shift_remove(&abs);
    match bytes {
        None => state.files.push(FileSnap { abs, exists: false, oid: None, lines: None }),
        Some(bytes) => {
            let binary = bytes[..bytes.len().min(8000)].contains(&0);
            let text = std::str::from_utf8(bytes).ok().filter(|t| !binary && utf16_len(t) <= MAX_PREIMAGE_UNITS).map(str::to_string);
            state.files.push(FileSnap { abs: abs.clone(), exists: true, oid: Some(blob_oid(bytes)), lines: text.as_deref().map(count_lines) });
            if let Some(t) = text {
                texts.insert(abs, t);
            }
        }
    }
}

/// A shell command mascc can't follow (`python3 -c '…'`, a script) can still rewrite files: snapshot the ones the
/// transaction already wrote (`paths`: absolute), so Post can record what the command changed in them. Not for
/// commands that rewrite the workspace from git.
pub fn watch_files(tool: &str, input: &Value, state: Option<PreState>, paths: impl FnOnce() -> Vec<String>, ctx: &ExtractCtx) -> Option<PreState> {
    if !watches(tool, input) {
        return state;
    }
    let known: HashSet<String> = state.as_ref().map(|s| s.files.iter().map(|f| f.abs.clone()).collect()).unwrap_or_default();
    let fresh: Vec<String> = paths().iter().map(|p| resolve("/", p)).collect::<IndexSet<_>>().into_iter().filter(|p| !known.contains(p)).take(MAX_WATCHED).collect();
    if fresh.is_empty() {
        return state;
    }
    let more = pre_images(&fresh, ctx);
    let mut out = state.unwrap_or_default();
    out.files.extend(more.files);
    let more_texts = more.texts.unwrap_or_default();
    let mut texts = out.texts.take().unwrap_or_default();
    for (k, v) in &more_texts {
        texts.insert(k.clone(), v.clone());
    }
    out.texts = Some(texts);
    out.watched = Some(fresh.into_iter().filter(|p| more_texts.contains_key(p)).collect());
    Some(out)
}

// --------------------------------------------------------------- PostToolUse

pub fn capture_accesses(tool: &str, input: &Value, response: &Value, pre: Option<&PreState>, ctx: &ExtractCtx) -> Vec<AccessRecord> {
    if unseen(input) {
        return unseen_accesses(pre, ctx);
    }
    match tool {
        "Read" => read_accesses(input, response, pre, ctx),
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => write_accesses(tool, input, response, pre, ctx),
        "Grep" => grep_accesses(input, response, ctx),
        "Glob" => glob_accesses(input, response, ctx),
        "Bash" => bash_accesses(input, response, ctx, pre),
        "apply_patch" => patch_accesses(input, pre, ctx),
        _ => Vec::new(),
    }
}

fn detail(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn read_accesses(input: &Value, response: &Value, pre: Option<&PreState>, ctx: &ExtractCtx) -> Vec<AccessRecord> {
    let Some(p) = target_path("Read", input) else { return Vec::new() };
    let abs = abs_path(p, &ctx.cwd);
    let before = pre.and_then(|s| s.files.first().cloned()).unwrap_or_else(|| snapshot(&abs).0);
    let (resource, workspace_id) = file_resource(&abs, ctx);
    // Prefer the response's own account of what was returned, when it has one.
    let file = response.get("file").and_then(obj).or_else(|| obj(response));
    let start = finite_num(file.and_then(|f| f.get("startLine")));
    let num = finite_num(file.and_then(|f| f.get("numLines")));
    let range: Option<[i64; 2]> = match (start, num) {
        (Some(s), Some(n)) if n > 0.0 => Some([s as i64, (s + n - 1.0) as i64]),
        _ => before.lines.and_then(|l| read_range(l, &input["offset"], &input["limit"])).map(|(a, b)| [a, b]),
    };
    let mut a = AccessRecord::new(AccessMode::Read);
    a.resource = Some(resource);
    a.workspace_id = workspace_id;
    a.line_start = range.map(|r| r[0]);
    a.line_end = range.map(|r| r[1]);
    a.version_before = before.oid.clone();
    a.detail = (before.lines.is_none() && before.exists).then(|| detail(vec![("binary", json!(true))]));
    vec![a]
}

fn opt_lines(n: Option<i64>) -> (Option<i64>, Option<i64>) {
    match n {
        Some(n) if n > 0 => (Some(1), Some(n)),
        _ => (None, None),
    }
}

fn write_accesses(tool: &str, input: &Value, response: &Value, pre: Option<&PreState>, ctx: &ExtractCtx) -> Vec<AccessRecord> {
    let Some(p) = target_path(tool, input) else { return Vec::new() };
    let abs = abs_path(p, &ctx.cwd);
    let before = pre.and_then(|s| s.files.first());
    let (after, after_text) = snapshot(&abs);
    let (resource, workspace_id) = file_resource(&abs, ctx);
    // Edit responses carry the full pre-image as `originalFile`: use it when there was no Pre snapshot.
    let original = str_of(response, "originalFile");
    let version_before = before.and_then(|b| b.oid.clone()).or_else(|| original.map(|o| blob_oid(o.as_bytes())));
    let base = || {
        let mut a = AccessRecord::new(AccessMode::Write);
        a.resource = Some(resource.clone());
        a.workspace_id = workspace_id.clone();
        a.version_before = version_before.clone();
        a.version_after = after.oid.clone();
        a
    };
    if tool == "Write" && pre.and_then(|s| s.texts.as_ref()).is_some_and(|t| t.contains_key(&resolve("/", &abs))) {
        // Exact changed lines, not the whole file.
        return diff_write(&abs, pre, ctx, detail(vec![("via", json!("Write")), ("created", json!(false))]));
    }
    if tool == "Write" {
        let mut a = base();
        (a.line_start, a.line_end) = opt_lines(after.lines);
        (a.old_start, a.old_end) = opt_lines(before.and_then(|b| b.lines));
        a.detail = Some(detail(vec![("created", before.map_or(Value::Null, |b| json!(!b.exists)))]));
        return vec![a];
    }
    if tool == "NotebookEdit" {
        let mut a = base();
        a.detail = Some(detail(vec![
            ("cell_id", input.get("cell_id").cloned().unwrap_or(Value::Null)),
            ("edit_mode", input.get("edit_mode").cloned().unwrap_or(Value::Null)),
        ]));
        return vec![a];
    }
    // Edit / MultiEdit: structured patch from the response > pre-image ranges > locate new_string in the post-image.
    let mut ranges = response.get("structuredPatch").and_then(patch_ranges);
    let mut source = "patch";
    if ranges.is_none() {
        if let Some(e) = pre.and_then(|s| s.edits.as_ref()).filter(|e| !e.is_empty()) {
            ranges = Some(e.clone());
            source = "pre-image";
        }
    }
    if ranges.is_none() && tool == "Edit" {
        if let Some(t) = after_text.as_deref().filter(|t| !t.is_empty()) {
            let new = str_of(input, "new_string").unwrap_or("");
            let found = if new.is_empty() { Vec::new() } else { edit_ranges(t, new, new, input.get("replace_all") == Some(&Value::Bool(true))) };
            ranges = Some(found.into_iter().map(|r| EditRange { old: r.old, new: Some(r.old) }).collect());
            source = "post-image";
        }
    }
    let ranges = match ranges {
        Some(r) if !r.is_empty() => r,
        _ => {
            let mut a = base();
            a.detail = Some(detail(vec![("ranges", json!("unknown"))]));
            return vec![a];
        }
    };
    // The whole lines written, not only new_string.
    let lines: Option<Vec<&str>> = after_text.as_deref().map(|t| t.split('\n').collect());
    ranges
        .iter()
        .map(|r| {
            let mut a = base();
            a.line_start = r.new.map(|n| n.0);
            a.line_end = r.new.map(|n| n.1);
            if source != "post-image" {
                a.old_start = Some(r.old.0);
                a.old_end = Some(r.old.1);
            }
            let mut d = detail(vec![("source", json!(source))]);
            if tool == "MultiEdit" && source == "pre-image" {
                d.insert("approx".into(), json!(true));
            }
            if let (Some(lines), Some(n), "Edit") = (&lines, r.new, tool) {
                written_text(&slice_lines(lines, n), &mut d);
            }
            a.detail = Some(d);
            a
        })
        .collect()
}

/// `lines.slice(r[0] - 1, r[1])`, with JavaScript's `slice` (a negative index counts from the end).
fn slice_lines<'a>(lines: &[&'a str], r: (i64, i64)) -> Vec<&'a str> {
    let len = lines.len() as i64;
    let at = |i: i64| (if i < 0 { (len + i).max(0) } else { i.min(len) }) as usize;
    let (s, e) = (at(r.0 - 1), at(r.1));
    if s >= e {
        return Vec::new();
    }
    lines[s..e].to_vec()
}

/// Candidate file list from a Grep/Glob response: `filenames` array, or the response itself as an array.
fn response_files(response: &Value) -> Vec<String> {
    if let Some(a) = response.get("filenames").and_then(Value::as_array).filter(|_| response.is_object()) {
        return a.iter().filter_map(Value::as_str).map(str::to_string).collect();
    }
    if let Some(a) = response.as_array() {
        return a.iter().filter_map(Value::as_str).map(str::to_string).collect();
    }
    Vec::new()
}

fn is_dir(p: &str) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_dir())
}

fn is_file(p: &str) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file())
}

/// Is `c` matched by JavaScript's `.` (anything but a line terminator)?
fn dot(c: char) -> bool {
    !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// `/^(.+?):(\d+)[:-]/`: the path and line number of a content-mode match line.
fn content_hit(line: &str) -> Option<(&str, &str)> {
    for (i, c) in line.char_indices() {
        if !dot(c) {
            return None;
        }
        if c == ':' && i > 0 {
            let rest = &line[i + 1..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 && matches!(rest.as_bytes().get(digits), Some(b':' | b'-')) {
                return Some((&line[..i], &rest[..digits]));
            }
        }
    }
    None
}

/// `/^(.+?):\d+$/`: the path of a count-mode line.
fn count_hit(line: &str) -> Option<&str> {
    for (i, c) in line.char_indices() {
        if !dot(c) {
            return None;
        }
        if c == ':' && i > 0 {
            let rest = &line[i + 1..];
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                return Some(&line[..i]);
            }
        }
    }
    None
}

fn matches_detail(matches: &[String], count: Value) -> Vec<(&'static str, Value)> {
    vec![
        ("matches", json!(matches.iter().take(MAX_MATCHES).collect::<Vec<_>>())),
        ("count", count),
        ("truncated", json!(matches.len() > MAX_MATCHES)),
    ]
}

fn num_files(response: &Value) -> Option<Value> {
    response.get("numFiles").filter(|v| v.as_f64().is_some_and(f64::is_finite)).cloned()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort_by(|a, b| utf16_cmp(a, b));
    v
}

fn or_null(v: Option<&Value>) -> Value {
    v.cloned().unwrap_or(Value::Null)
}

fn grep_accesses(input: &Value, response: &Value, ctx: &ExtractCtx) -> Vec<AccessRecord> {
    let search_root = abs_path(str_of(input, "path").unwrap_or("."), &ctx.cwd);
    let (wpath, wscope, wroot) = portable_path(&search_root, ctx);
    let mode = str_of(input, "output_mode").unwrap_or("files_with_matches");
    let predicate = stable_json(&json!({
        "tool": "Grep", "pattern": or_null(input.get("pattern")), "path": wpath, "glob": or_null(input.get("glob")), "type": or_null(input.get("type")),
        "output_mode": mode, "i": or_null(input.get("-i")), "multiline": or_null(input.get("multiline")),
    }));
    let mut files: IndexSet<String> = IndexSet::new();
    let mut hits: IndexMap<String, Vec<usize>> = IndexMap::new();
    let base_dir = if is_dir(&search_root) { search_root.clone() } else { ctx.cwd.clone() };
    let resolve_hit = |f: &str| if f.starts_with('/') { f.to_string() } else { resolve(&base_dir, f) };
    for f in response_files(response) {
        files.insert(resolve_hit(&f));
    }
    if let Some(content) = str_of(response, "content").filter(|c| !c.is_empty()) {
        for line in content.split('\n') {
            if line.is_empty() {
                continue;
            }
            match content_hit(line) {
                Some((p, n)) if mode == "content" => {
                    let abs = resolve_hit(p);
                    files.insert(abs.clone());
                    hits.entry(abs).or_default().push(n.parse().unwrap_or(usize::MAX));
                }
                _ if mode == "count" => {
                    if let Some(p) = count_hit(line) {
                        files.insert(resolve_hit(p));
                    }
                }
                _ if mode == "files_with_matches" => {
                    files.insert(resolve_hit(crate::js::trim(line)));
                }
                _ => {}
            }
        }
    }
    let matches = sorted(files.iter().map(|f| portable_path(f, ctx).0).collect());
    let count = num_files(response).unwrap_or_else(|| json!(matches.len()));
    let mut p = AccessRecord::new(AccessMode::Predicate);
    p.resource = Some(predicate_key(wscope, predicate));
    p.workspace_id = wroot;
    p.detail = Some(detail(matches_detail(&matches, count)));
    let mut out = vec![p];
    // Content-mode results reveal the matching lines themselves: record them as reads.
    let mut budget = MAX_GREP_READS;
    for (abs, lines) in &hits {
        let (resource, workspace_id) = file_resource(abs, ctx);
        let oid = snapshot(abs).0.oid;
        for [s, e] in clusters(lines) {
            budget -= 1;
            if budget < 0 {
                break;
            }
            let mut a = AccessRecord::new(AccessMode::Read);
            a.resource = Some(resource.clone());
            a.workspace_id = workspace_id.clone();
            a.line_start = Some(s as i64);
            a.line_end = Some(e as i64);
            a.version_before = oid.clone();
            a.detail = Some(detail(vec![("via", json!("Grep"))]));
            out.push(a);
        }
    }
    out
}

/// Collapse line numbers into sorted contiguous ranges.
fn clusters(lines: &[usize]) -> Vec<Range> {
    let mut sorted: Vec<usize> = lines.iter().copied().collect::<HashSet<_>>().into_iter().collect();
    sorted.sort_unstable();
    let mut out: Vec<Range> = Vec::new();
    for l in sorted {
        match out.last_mut() {
            Some(last) if l == last[1] + 1 => last[1] = l,
            _ => out.push([l, l]),
        }
    }
    out
}

fn glob_accesses(input: &Value, response: &Value, ctx: &ExtractCtx) -> Vec<AccessRecord> {
    let root = abs_path(str_of(input, "path").unwrap_or("."), &ctx.cwd);
    let (wpath, wscope, wroot) = portable_path(&root, ctx);
    let predicate = stable_json(&json!({ "tool": "Glob", "pattern": or_null(input.get("pattern")), "path": wpath }));
    let matches = sorted(response_files(response).iter().map(|f| portable_path(&if f.starts_with('/') { f.clone() } else { resolve(&root, f) }, ctx).0).collect());
    let count = num_files(response).unwrap_or_else(|| json!(matches.len()));
    let mut p = AccessRecord::new(AccessMode::Predicate);
    p.resource = Some(predicate_key(wscope, predicate));
    p.workspace_id = wroot;
    p.detail = Some(detail(matches_detail(&matches, count)));
    vec![p]
}

fn bash_accesses(input: &Value, response: &Value, ctx: &ExtractCtx, pre: Option<&PreState>) -> Vec<AccessRecord> {
    let command = str_of(input, "command").unwrap_or("");
    let shown = if utf16_len(command) > 2000 { format!("{}…", slice_utf16_prefix(command, 2000)) } else { command.to_string() };
    let mut exec = AccessRecord::new(AccessMode::Exec);
    exec.workspace_id = locate(&ctx.cwd, &ctx.workspaces).map(|l| workspace_id(&l.workspace_root, ctx));
    exec.detail = Some(detail(vec![
        ("command", json!(shown)),
        ("description", or_null(input.get("description"))),
        ("background", json!(input.get("run_in_background") == Some(&Value::Bool(true)))),
    ]));
    let mut out = vec![exec];
    // Writes reported by Claude Code's bashEditDiff (coverage unverified; shape treated loosely).
    let mut changed: IndexSet<String> = IndexSet::new();
    if let Some(diff) = response.get("bashEditDiff").and_then(obj) {
        for key in ["changedFiles", "files"] {
            let Some(list) = diff.get(key).and_then(Value::as_array) else { continue };
            for item in list {
                let p = item.as_str().or_else(|| obj(item).and_then(|o| ["path", "filePath", "file"].iter().find_map(|k| o.get(*k).and_then(Value::as_str))));
                if let Some(p) = p.filter(|p| !p.is_empty()) {
                    changed.insert(abs_path(p, &ctx.cwd));
                }
            }
        }
    }
    // What the command itself says it reads, searches and writes.
    if let Some(a) = shell_of(input) {
        out[0].detail.as_mut().unwrap().insert("opaque".into(), json!(a.opaque));
        let shell = shell_accesses(&a, &response_text(response), pre, ctx);
        // Files the diff already covered with ranges: don't also record them from bashEditDiff.
        for w in &a.writes {
            let abs = abs_path(&w.path, &ctx.cwd);
            let rel = file_resource(&abs, ctx).0.path;
            if shell.iter().any(|x| x.mode == AccessMode::Write && x.resource.as_ref().is_some_and(|r| r.path == rel)) {
                changed.shift_remove(&abs);
            }
        }
        out.extend(shell);
        // What the command changed in the files it was watched for, without saying so.
        let said: HashSet<String> = a.writes.iter().map(|w| abs_path(&w.path, &ctx.cwd)).collect();
        if let Some(pre) = pre {
            for abs in watched_changed(pre, &said) {
                out.extend(diff_write(abs, Some(pre), ctx, detail(vec![("via", json!("shell")), ("cmd", json!("unparsed"))])));
                changed.shift_remove(abs);
            }
        }
    }
    for abs in &changed {
        let (resource, workspace_id) = file_resource(abs, ctx);
        let mut a = AccessRecord::new(AccessMode::Write);
        a.resource = Some(resource);
        a.workspace_id = workspace_id;
        a.version_after = snapshot(abs).0.oid;
        a.detail = Some(detail(vec![("via", json!("bashEditDiff"))]));
        out.push(a);
    }
    out
}

/// The files a watched call changed of those it was watched for ([`watch_files`], [`watch_clean`]), except `said`
/// (absolute paths it named itself).
fn watched_changed<'a>(pre: &'a PreState, said: &'a HashSet<String>) -> impl Iterator<Item = &'a String> + 'a {
    pre.watched.iter().flatten().filter(move |abs| !said.contains(*abs) && snapshot(abs).0.oid != pre.file(abs).and_then(|f| f.oid.clone()))
}

/// What a host's tool mascc knows nothing of ([`unseen`]) changed in the files it was watched for.
fn unseen_accesses(pre: Option<&PreState>, ctx: &ExtractCtx) -> Vec<AccessRecord> {
    let Some(pre) = pre else { return Vec::new() };
    let none = HashSet::new();
    watched_changed(pre, &none).flat_map(|abs| diff_write(abs, Some(pre), ctx, detail(vec![("via", json!("other"))]))).collect()
}

/// Command output: Claude Code's Bash returns {stdout, stderr}; Codex returns a string.
fn response_text(response: &Value) -> String {
    if let Some(s) = response.as_str() {
        return s.to_string();
    }
    let parts: Vec<&str> = ["stdout", "output"].iter().filter_map(|k| str_of(response, k)).filter(|s| !s.is_empty()).collect();
    parts.join("\n")
}

fn shell_range(r: &ShellRead, lines: Option<i64>) -> Option<[i64; 2]> {
    let lines = lines.filter(|l| *l > 0)?;
    Some(match r.range {
        ReadRange::Whole => [1, lines],
        ReadRange::Lines([a, b]) => {
            if a as i64 > lines {
                return None;
            }
            [(a as i64).max(1), lines.min(b as i64)]
        }
        ReadRange::Head(n) => [1, lines.min((n as i64).max(1))],
        ReadRange::Tail(n) => [(lines - n as i64 + 1).max(1), lines],
    })
}

fn shell_accesses(a: &ShellAnalysis, stdout: &str, pre: Option<&PreState>, ctx: &ExtractCtx) -> Vec<AccessRecord> {
    let mut out = Vec::new();
    for r in &a.reads {
        let abs = abs_path(&r.path, &ctx.cwd);
        let snap = pre.and_then(|p| p.file(&abs).cloned()).unwrap_or_else(|| snapshot(&abs).0);
        if !snap.exists {
            continue;
        }
        let (resource, workspace_id) = file_resource(&abs, ctx);
        let range = shell_range(r, snap.lines);
        let mut x = AccessRecord::new(AccessMode::Read);
        x.resource = Some(resource);
        x.workspace_id = workspace_id;
        x.line_start = range.map(|r| r[0]);
        x.line_end = range.map(|r| r[1]);
        x.version_before = snap.oid.clone();
        x.detail = Some(detail(vec![("via", json!("shell")), ("cmd", json!(r.via))]));
        out.push(x);
    }
    for q in &a.searches {
        let roots: Vec<String> = if q.paths.is_empty() { vec![".".into()] } else { q.paths.clone() };
        for root in &roots {
            let (wpath, wscope, wroot) = portable_path(&abs_path(root, &ctx.cwd), ctx);
            let grep = q.tool == "Grep";
            let predicate = if grep {
                stable_json(&json!({
                    "tool": "Grep", "pattern": if q.fixed { escape_regex(&q.pattern) } else { q.pattern.clone() }, "path": wpath, "glob": q.glob,
                    "type": q.r#type, "output_mode": q.output_mode, "i": if q.i { json!(true) } else { Value::Null }, "multiline": Value::Null,
                }))
            } else {
                stable_json(&json!({ "tool": "Glob", "pattern": q.pattern, "path": wpath }))
            };
            let hits: IndexMap<String, Vec<usize>> = if grep {
                let single = (q.paths.len() == 1 && is_file(&abs_path(root, &ctx.cwd))).then_some(root.as_str());
                parse_search_output(stdout, single)
            } else {
                IndexMap::new()
            };
            let matches = sorted(hits.keys().map(|f| portable_path(&abs_path(f, &ctx.cwd), ctx).0).collect());
            let mut p = AccessRecord::new(AccessMode::Predicate);
            p.resource = Some(predicate_key(wscope, predicate));
            p.workspace_id = wroot;
            let mut d = matches_detail(&matches, json!(matches.len()));
            d.push(("via", json!("shell")));
            d.push(("cmd", json!(q.via)));
            p.detail = Some(detail(d));
            out.push(p);
            if grep && q.output_mode == "content" {
                let mut budget = MAX_GREP_READS;
                for (f, lines) in &hits {
                    let abs = abs_path(f, &ctx.cwd);
                    let (resource, workspace_id) = file_resource(&abs, ctx);
                    let oid = pre.and_then(|p| p.file(&abs).cloned()).unwrap_or_else(|| snapshot(&abs).0).oid;
                    for [s, e] in clusters(lines) {
                        budget -= 1;
                        if budget < 0 {
                            break;
                        }
                        let mut x = AccessRecord::new(AccessMode::Read);
                        x.resource = Some(resource.clone());
                        x.workspace_id = workspace_id.clone();
                        x.line_start = Some(s as i64);
                        x.line_end = Some(e as i64);
                        x.version_before = oid.clone();
                        x.detail = Some(detail(vec![("via", json!("shell-search")), ("cmd", json!(q.via))]));
                        out.push(x);
                    }
                }
            }
        }
    }
    for w in &a.writes {
        let d = detail(vec![("via", json!("shell")), ("cmd", json!(w.via)), ("kind", json!(w.kind))]);
        out.extend(diff_write(&abs_path(&w.path, &ctx.cwd), pre, ctx, d));
    }
    out
}

/// Write accesses for changes nothing described: diff the pre-image against the file now.
pub fn diff_write(abs: &str, pre: Option<&PreState>, ctx: &ExtractCtx, detail: Map<String, Value>) -> Vec<AccessRecord> {
    let key = resolve("/", abs);
    let before = pre.and_then(|p| p.file(&key));
    let before_text = pre.and_then(|p| p.texts.as_ref()).and_then(|t| t.get(&key));
    let (after, after_text) = snapshot(abs);
    let (resource, workspace_id) = file_resource(abs, ctx);
    let base = || {
        let mut a = AccessRecord::new(AccessMode::Write);
        a.resource = Some(resource.clone());
        a.workspace_id = workspace_id.clone();
        a.version_before = before.and_then(|b| b.oid.clone());
        a.version_after = after.oid.clone();
        a
    };
    if !after.exists {
        // Deleted: the whole pre-image was replaced by nothing.
        let mut a = base();
        (a.old_start, a.old_end) = opt_lines(before.and_then(|b| b.lines));
        let mut d = detail;
        d.insert("deleted".into(), json!(true));
        a.detail = Some(d);
        return vec![a];
    }
    let (Some(before_text), Some(after_text)) = (before_text, after_text.as_deref()) else {
        // No usable pre-image (new file, binary, or too large): whole-file write.
        let mut a = base();
        (a.line_start, a.line_end) = opt_lines(after.lines);
        let mut d = detail;
        d.insert("created".into(), before.map_or(Value::Null, |b| json!(!b.exists)));
        d.insert("ranges".into(), json!("whole"));
        if let Some(t) = after_text.as_deref() {
            written_text(&t.split('\n').collect::<Vec<_>>(), &mut d);
        }
        a.detail = Some(d);
        return vec![a];
    };
    let hunks = changed_ranges(before_text, after_text);
    let lines: Vec<&str> = after_text.split('\n').collect();
    hunks
        .iter()
        .map(|h| {
            let mut a = base();
            a.line_start = h.new.map(|n| n.0);
            a.line_end = h.new.map(|n| n.1);
            a.old_start = Some(h.old.0);
            a.old_end = Some(h.old.1);
            let mut d = detail.clone();
            d.insert("source".into(), json!("diff"));
            if let Some(n) = h.new {
                written_text(&slice_lines(&lines, n), &mut d);
            }
            a.detail = Some(d);
            a
        })
        .collect()
}

/// The text a write without a described new text put in the file; omitted when longer than a tool input may be.
fn written_text(lines: &[&str], d: &mut Map<String, Value>) {
    let text = lines.join("\n");
    if utf16_len(&text) <= MAX_WRITTEN_TEXT {
        d.insert("text".into(), json!(text));
    }
}

fn patch_accesses(input: &Value, pre: Option<&PreState>, ctx: &ExtractCtx) -> Vec<AccessRecord> {
    let mut out = Vec::new();
    for t in patch_targets(input) {
        let base = || detail(vec![("via", json!("apply_patch")), ("op", json!(t.op))]);
        if let Some(m) = &t.move_to {
            let mut d = base();
            d.insert("moved_to".into(), json!(m));
            out.extend(diff_write(&abs_path(&t.path, &ctx.cwd), pre, ctx, d));
            let mut d = base();
            d.insert("moved_from".into(), json!(t.path));
            out.extend(diff_write(&abs_path(m, &ctx.cwd), pre, ctx, d));
        } else {
            out.extend(diff_write(&abs_path(&t.path, &ctx.cwd), pre, ctx, base()));
        }
    }
    out
}

// --------------------------------------------------------------- traced access

/// Where traced accesses are kept out, and how HEAD is read, for [`merge_traced`]. Paths are a workspace root and a
/// path relative to it.
pub struct TraceSources<'a> {
    /// Leave this file out: `workspaces.trace_ignore`, or ignored by git (it never lands, so it can't be stale).
    pub ignored: &'a dyn Fn(&str, &str) -> bool,
    /// The file's text in the workspace's HEAD (None: not in HEAD).
    pub head_text: &'a dyn Fn(&str, &str) -> Option<Vec<u8>>,
    /// Before the call, the files of the call's workspace (the one its cwd is in) that differed from HEAD
    /// (`PreState::dirty`, as PreToolUse saw them), when known: every other file was HEAD's, so HEAD's text is its
    /// exact pre-image.
    pub dirty_before: Option<&'a [String]>,
}

/// A file's text as a version, for line numbers (None: binary or too large).
fn text_of(bytes: &[u8]) -> Option<String> {
    let binary = bytes[..bytes.len().min(8000)].contains(&0);
    std::str::from_utf8(bytes).ok().filter(|t| !binary && utf16_len(t) <= MAX_PREIMAGE_UNITS).map(str::to_string)
}

/// Line ranges (1-based, inclusive) of `text` that the byte ranges `bytes` (half-open) touch, merged when adjacent.
pub fn byte_lines(text: &str, bytes: &[(u64, u64)]) -> Vec<[i64; 2]> {
    let starts: Vec<usize> = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).filter(|&i| i < text.len() || i == 0).collect();
    let line_of = |b: usize| starts.partition_point(|&s| s <= b) as i64; // 1-based
    let mut out: Vec<[i64; 2]> = Vec::new();
    for &(s, e) in bytes {
        let (s, e) = (s as usize, (e as usize).min(text.len()));
        if s >= e {
            continue;
        }
        let r = [line_of(s), line_of(e - 1)];
        match out.last_mut() {
            Some(last) if r[0] <= last[1] + 1 => last[1] = last[1].max(r[1]),
            _ => out.push(r),
        }
    }
    out
}

/// Is `program` git (or one of its helpers)? What git does in a workspace is git's, not the work's: it reads every
/// file to tell their status, and what it writes (a checkout, a merge) is not the agent's writing, as for the shell
/// commands the hook watches.
fn is_git(program: Option<&str>) -> bool {
    program.is_some_and(|p| p == "git" || p.starts_with("git-"))
}

/// The traced accesses without git's, one per file and way (a write and a removal are one write; reads by several
/// programs are one read, of every byte any of them read).
fn regroup(traced: &[mascc_stig_core::trace::TracedAccess]) -> Vec<mascc_stig_core::trace::TracedAccess> {
    use mascc_stig_core::trace::TraceOp;
    let mut out: Vec<mascc_stig_core::trace::TracedAccess> = Vec::new();
    for t in traced.iter().filter(|t| !is_git(t.program.as_deref())) {
        let read = t.op == TraceOp::Read;
        match out.iter_mut().find(|o| o.path == t.path && (o.op == TraceOp::Read) == read) {
            Some(o) => {
                o.whole |= t.whole;
                o.bytes.extend(t.bytes.iter().copied());
                o.bytes.sort();
            }
            None => out.push(t.clone()),
        }
    }
    out
}

/// Merge what a trace saw a tool call do (`traced`, from a kind with traced access) into its accesses (`out`, what
/// the hook parsed). Rules:
/// - What git processes did is left out (see [`is_git`]).
/// - Only files inside a workspace are kept: the toolchain, caches outside it, `/tmp` are not the work's. Never `.git`;
///   never a file `sources.ignored` names.
/// - What the hook already recorded wins: a read (or write) of a file it recorded a read (or write) of is not added
///   again (its line ranges come from the command's meaning, `sed -n 5p`, finer than the bytes the process read).
/// - A read is of the version the call saw: the file before the call when the call also wrote it (the Pre snapshot,
///   else HEAD's when the file did not differ from HEAD before the call), else the file now. Its lines are those of
///   the bytes read; a read whose offsets are unknown, a mapped or run file, is of the whole file.
/// - A write is recorded when the file changed (version before ≠ after): with its changed lines when the version
///   before is known as text, else as a write of unknown ranges.
/// - The call's `exec` access then says `traced: true` and is no longer opaque: its reads are known.
pub fn merge_traced(out: &mut Vec<AccessRecord>, traced: &[mascc_stig_core::trace::TracedAccess], pre: Option<&PreState>, ctx: &ExtractCtx, sources: &TraceSources) {
    use mascc_stig_core::trace::TraceOp;
    let same = |a: &AccessRecord, mode: AccessMode, r: &ResourceKey, ws: &Option<String>| {
        a.mode == mode && a.resource.as_ref().is_some_and(|x| x.path == r.path && x.scope == r.scope) && (a.workspace_id.is_none() || ws.is_none() || a.workspace_id == *ws)
    };
    let traced = regroup(traced);
    // `dirty_before` lists the call's own workspace's files.
    let own_root = locate(&ctx.cwd, &ctx.workspaces).map(|l| l.workspace_root);
    let written: HashSet<String> = traced.iter().filter(|t| t.op != TraceOp::Read).map(|t| t.path.clone()).collect();
    let mut added: Vec<AccessRecord> = Vec::new();
    for t in &traced {
        let Some(loc) = locate(&t.path, &ctx.workspaces) else { continue };
        let rel = loc.rel.as_str();
        if rel.is_empty() || rel == ".git" || rel.starts_with(".git/") || rel.contains("/.git/") || (sources.ignored)(&loc.workspace_root, rel) {
            continue;
        }
        let is_read = t.op == TraceOp::Read;
        let abs = resolve("/", &crate::js::posix::join(&[&loc.workspace_root, rel]));
        let (resource, workspace_id) = file_resource(&abs, ctx);
        let mode = if is_read { AccessMode::Read } else { AccessMode::Write };
        if out.iter().any(|a| same(a, mode, &resource, &workspace_id)) {
            continue;
        }
        let snap_before = pre.and_then(|p| p.file(&abs).or_else(|| p.file(&t.path)));
        let clean_before = own_root.as_deref() == Some(loc.workspace_root.as_str()) && sources.dirty_before.is_some_and(|d| !d.iter().any(|x| x == rel));
        // The file before the call: Some(Some(bytes)) known, Some(None) known absent, None unknown.
        let before_text = || -> Option<Option<String>> {
            let texts = pre.and_then(|p| p.texts.as_ref());
            if let Some(t) = texts.and_then(|m| m.get(&abs)) {
                return Some(Some(t.clone()));
            }
            clean_before.then(|| (sources.head_text)(&loc.workspace_root, rel).and_then(|b| text_of(&b)))
        };
        let before_oid: Option<Option<String>> = match snap_before {
            Some(s) => Some(s.oid.clone()),
            None if clean_before => Some((sources.head_text)(&loc.workspace_root, rel).map(|b| blob_oid(&b))),
            None => None,
        };
        let mut d = detail(vec![("via", json!("trace")), ("pid", json!(t.pid))]);
        if let Some(p) = &t.program {
            d.insert("program".into(), json!(p));
        }
        if is_read {
            let (oid, text): (Option<String>, Option<String>) = if written.contains(&t.path) {
                match (before_oid, before_text()) {
                    (Some(o), Some(tx)) => (o, tx),
                    (Some(o), None) => (o, None),
                    _ => (None, None),
                }
            } else {
                let (now, text) = snapshot(&abs);
                if !now.exists {
                    continue;
                }
                (now.oid, text)
            };
            let ranges: Vec<[i64; 2]> = match &text {
                Some(tx) if !t.whole => byte_lines(tx, &t.bytes),
                Some(tx) => match count_lines(tx) {
                    0 => vec![],
                    n => vec![[1, n]],
                },
                None => vec![],
            };
            if text.is_none() {
                d.insert("binary".into(), json!(true));
            }
            let base = || {
                let mut a = AccessRecord::new(AccessMode::Read);
                a.resource = Some(resource.clone());
                a.workspace_id = workspace_id.clone();
                a.version_before = oid.clone();
                a.detail = Some(d.clone());
                a
            };
            if ranges.is_empty() {
                added.push(base());
            }
            for r in ranges {
                let mut a = base();
                a.line_start = Some(r[0]);
                a.line_end = Some(r[1]);
                added.push(a);
            }
            continue;
        }
        // A write or a removal.
        let after = snapshot(&abs).0;
        if let Some(b) = &before_oid {
            if *b == after.oid {
                continue; // unchanged, or a temporary file made and removed
            }
        } else if !after.exists {
            continue; // removed, and what it was is unknown: a temporary file, most likely
        }
        match before_text() {
            Some(text) => {
                // The exact pre-image: diff it.
                let mut st = PreState::default();
                st.files.push(FileSnap { abs: abs.clone(), exists: text.is_some() || before_oid.as_ref().is_some_and(Option::is_some), oid: before_oid.clone().flatten(), lines: text.as_deref().map(count_lines) });
                if let Some(tx) = text {
                    st.texts = Some(IndexMap::from([(abs.clone(), tx)]));
                }
                added.extend(diff_write(&abs, Some(&st), ctx, d));
            }
            None => {
                let mut a = AccessRecord::new(AccessMode::Write);
                a.resource = Some(resource);
                a.workspace_id = workspace_id;
                a.version_before = before_oid.flatten();
                a.version_after = after.oid;
                d.insert("ranges".into(), json!("unknown"));
                if !after.exists {
                    d.insert("deleted".into(), json!(true));
                }
                a.detail = Some(d);
                added.push(a);
            }
        }
    }
    if let Some(exec) = out.iter_mut().find(|a| a.mode == AccessMode::Exec) {
        let d = exec.detail.get_or_insert_with(Map::new);
        d.insert("opaque".into(), json!(false));
        d.insert("traced".into(), json!(true));
    }
    out.extend(added);
}
