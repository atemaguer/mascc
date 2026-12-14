//! The outer level: coordination between branches of one shared repository through git alone.
//!
//! - **Summaries.** A branch's summary says what its commits since the merge base with the shared target (`main`)
//!   wrote and read: files, lines and symbols written (from the diff), the reads of the works mascc recorded landing
//!   into the branch (from the store), and which commits mascc did not record (their reads are unknown). It is a JSON
//!   file (spec/store.md §8) in a commit at `refs/mascc/obs/<branch>`, pushed to the shared remote. It is a function of
//!   the branch's history and the store: built again, it is the same text.
//! - **News.** A machine fetches the other branches' summaries and compares them with its own branch and its open inner
//!   works: a change on another branch to something one of them reads or uses is queued to exactly the inner agents
//!   concerned (a warning of kind `branch`, with its envelope), and kept for `mascc status` (`branches/news.json`).
//! - **The outer check.** A branch against the target's history since their merge base, and the summaries of the
//!   branches that landed there meanwhile: what `mascc branch check` runs, also on a git host (no store needed).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use mascc_stig_core::{NewNotification, TxnRow};
use mascc_stig_git::git::{git, git_bytes, git_maybe, is_ancestor, merge_base, parse_hunks, rev_parse};
// `names`: headings, keys and other names in files without a parser; `symbols`: parsed code.
use mascc_stig_lang::{
    names,
    parse::{lang_for, parse_scope, Lang},
    symbols::{extract_symbols, referenced_names, signature_changes, symbols_touching, Facet, SignatureChangeKind},
};
use mascc_stig_store::rusqlite::params;
use mascc_stig_store::Store;
use serde_json::{json, Map, Value};

use crate::{Db, Result};

/// The summary's format (its `format` field).
pub const FORMAT: &str = "mascc.branch-summary/1";
/// The file in the summary's commit.
pub const SUMMARY_FILE: &str = "summary.json";
/// The kind of the warnings about other branches.
pub const KIND: &str = "branch";
/// The author and committer of summary commits.
const SUMMARY_AUTHOR: (&str, &str) = ("mascc", "mascc@localhost");
/// At most this many names a file's changed lines use are kept in a summary.
const MAX_USES: usize = 200;

/// A branch's published summary: `refs/mascc/obs/<branch>`.
pub fn obs_ref(branch: &str) -> String {
    format!("refs/mascc/obs/{branch}")
}

/// Where `mascc branch fetch` keeps the summaries it fetched from `remote`.
pub fn fetched_prefix(remote: &str) -> String {
    format!("refs/mascc/fetched/{}/", sanitize(remote))
}

fn sanitize(remote: &str) -> String {
    remote.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect()
}

/// The state directory's part for the outer level: its existence turns the background fetch on.
pub fn state_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("branches")
}

/// The news of the last fetch, for `mascc status`.
pub fn news_file(data_dir: &Path) -> PathBuf {
    state_dir(data_dir).join("news.json")
}

/// Run git, the error as text.
fn g(cwd: &Path, args: &[&str]) -> std::result::Result<String, String> {
    git(cwd, args).map_err(|e| e.to_string())
}

fn text_at(cwd: &Path, commit: &str, path: &str) -> Option<String> {
    git_bytes(cwd, &["cat-file", "blob", &format!("{commit}:{path}")], &[]).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn blob_id(cwd: &Path, commit: &str, path: &str) -> Option<String> {
    git_maybe(cwd, &["rev-parse", "--verify", "--quiet", &format!("{commit}:{path}")]).filter(|s| !s.is_empty())
}

fn ranges_json(r: &[(i64, i64)]) -> Value {
    Value::Array(r.iter().map(|(a, b)| json!([a, b])).collect())
}

fn ranges_of(v: Option<&Value>) -> Vec<(i64, i64)> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|r| Some((r.get(0)?.as_i64()?, r.get(1)?.as_i64()?))).collect())
        .unwrap_or_default()
}

fn overlaps(a: (i64, i64), b: (i64, i64)) -> bool {
    // A pure insertion (p, p-1) is "before line p": it touches the line before and the line at p.
    let b = if b.1 < b.0 { (b.1.max(1), b.0) } else { b };
    let a = if a.1 < a.0 { (a.1.max(1), a.0) } else { a };
    a.0 <= b.1 && b.0 <= a.1
}

fn usize_ranges(r: &[(i64, i64)]) -> Vec<[usize; 2]> {
    r.iter().filter(|(a, b)| b >= a && *a >= 1).map(|(a, b)| [*a as usize, *b as usize]).collect()
}

/// Whether `word` is on `line` as a whole word.
fn has_word(line: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut from = 0;
    while let Some(i) = line[from..].find(word) {
        let at = from + i;
        let before = line[..at].chars().next_back();
        let after = line[at + word.len()..].chars().next();
        if !before.is_some_and(ident) && !after.is_some_and(ident) {
            return true;
        }
        from = at + word.len();
    }
    false
}

// ---------------------------------------------------------------- which branches

/// The target branches land into: `branches.target`, else `main` (or `master`) as the remote or this repository has it.
pub fn outer_target(cwd: &Path, configured: Option<&str>, remote: &str) -> Option<String> {
    if let Some(t) = configured.filter(|t| !t.is_empty()) {
        return Some(t.to_string());
    }
    ["main", "master"]
        .into_iter()
        .find(|b| rev_parse(cwd, &format!("refs/remotes/{remote}/{b}")).is_some() || rev_parse(cwd, &format!("refs/heads/{b}")).is_some())
        .map(str::to_string)
}

/// The commit of the target as this machine knows it: the remote's branch when it has one, else the local branch;
/// or any commit-ish (`origin/main`, a commit id).
pub fn resolve_target(cwd: &Path, target: &str, remote: &str) -> Option<(String, String)> {
    for r in [format!("refs/remotes/{remote}/{target}"), format!("refs/heads/{target}"), target.to_string()] {
        if let Some(c) = git_maybe(cwd, &["rev-parse", "--verify", "--quiet", &format!("{r}^{{commit}}")]).filter(|s| !s.is_empty()) {
            return Some((r, c));
        }
    }
    None
}

/// A branch's tip: its local branch, else the remote's, else any commit-ish.
pub fn resolve_branch(cwd: &Path, branch: &str, remote: &str) -> Option<String> {
    for r in [format!("refs/heads/{branch}"), format!("refs/remotes/{remote}/{branch}"), branch.to_string()] {
        if let Some(c) = git_maybe(cwd, &["rev-parse", "--verify", "--quiet", &format!("{r}^{{commit}}")]).filter(|s| !s.is_empty()) {
            return Some(c);
        }
    }
    None
}

// ---------------------------------------------------------------- the summary

/// The commits mascc landed into `branch` (by its landing records): commit → transaction.
fn recorded_commits(db: Option<&Db>, cwd: &Path, branch: &str) -> Result<BTreeMap<String, i64>> {
    let mut out = BTreeMap::new();
    let Some(db) = db else { return Ok(out) };
    let mut st = db.conn().prepare_cached(
        "SELECT txn_id, target_tip, candidate FROM commit_rec WHERE target = ? AND result IN ('landed', 'partial') AND candidate IS NOT NULL ORDER BY id",
    )?;
    let rows: Vec<(i64, Option<String>, String)> = st.query_map(params![branch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?;
    for (txn, tip, candidate) in rows {
        let range: Vec<String> = match &tip {
            Some(t) => vec![candidate.clone(), format!("^{t}")],
            None => vec![candidate.clone(), "-1".into()],
        };
        // `rev-list <candidate> ^<tip>`: the commits that landing brought.
        let args: Vec<&str> = std::iter::once("rev-list").chain(range.iter().map(|r| r.as_str())).collect();
        for c in git_maybe(cwd, &args).unwrap_or_default().lines().filter(|l| !l.is_empty()) {
            out.entry(c.to_string()).or_insert(txn);
        }
    }
    Ok(out)
}

/// The file reads of the works mascc recorded landing into the branch, in a stable order.
fn recorded_reads(db: Option<&Db>, txns: &BTreeSet<i64>) -> Result<Vec<Value>> {
    let Some(db) = db else { return Ok(vec![]) };
    let mut seen: BTreeSet<(String, Option<i64>, Option<i64>, Option<String>, i64)> = BTreeSet::new();
    let mut st = db.conn().prepare_cached(
        "SELECT r.path, a.line_start, a.line_end, a.version_before FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
          WHERE c.txn_id = ? AND r.kind = 'file' AND r.scope = 'repo' AND a.mode = 'read' ORDER BY a.id",
    )?;
    for &t in txns {
        let rows: Vec<(String, Option<i64>, Option<i64>, Option<String>)> =
            st.query_map(params![t], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<std::result::Result<_, _>>()?;
        for (p, a, b, v) in rows {
            seen.insert((p, a, b, v, t));
        }
    }
    Ok(seen
        .into_iter()
        .map(|(path, a, b, version, txn)| {
            let lines = match (a, b) {
                (Some(a), Some(b)) => json!([a, b]),
                _ => Value::Null,
            };
            json!({ "path": path, "lines": lines, "version": version, "txn": txn })
        })
        .collect())
}

/// The changes of one file between two commits: hunks, symbols, removed names, and the names its new lines use.
fn file_change(cwd: &Path, from: &str, to: &str, path: &str) -> Value {
    let diff = git_maybe(cwd, &["diff", "--no-renames", "--no-color", "-U0", from, to, "--", path]).unwrap_or_default();
    let hunks = parse_hunks(&diff);
    let old: Vec<(i64, i64)> = hunks.iter().map(|h| h.old).collect();
    let new: Vec<(i64, i64)> = hunks.iter().map(|h| h.new).collect();
    let before = text_at(cwd, from, path);
    let after = text_at(cwd, to, path);
    let status = match (&before, &after) {
        (None, Some(_)) => "added",
        (Some(_), None) => "deleted",
        _ => "modified",
    };
    let mut symbols: Vec<Value> = vec![];
    let mut removed: BTreeSet<String> = BTreeSet::new();
    let mut uses: BTreeSet<String> = BTreeSet::new();
    match lang_for(path) {
        Some(lang) => {
            let b = before.clone().unwrap_or_default();
            let a = after.clone().unwrap_or_default();
            let sig: BTreeMap<String, (String, Option<String>, SignatureChangeKind)> =
                signature_changes(&b, &a, lang).into_iter().map(|c| (c.qualname.clone(), (c.before, c.after, c.change))).collect();
            let mut touched: BTreeMap<String, (String, BTreeSet<&'static str>)> = BTreeMap::new();
            let old_syms = extract_symbols(&b, lang);
            for r in usize_ranges(&old) {
                for t in symbols_touching(&old_syms, r) {
                    let e = touched.entry(t.symbol.qualname.clone()).or_insert_with(|| (t.symbol.name.clone(), BTreeSet::new()));
                    e.1.extend(t.facets.iter().map(|f| if *f == Facet::Signature { "signature" } else { "body" }));
                }
            }
            let new_syms = extract_symbols(&a, lang);
            let old_names: BTreeSet<&str> = old_syms.iter().map(|s| s.qualname.as_str()).collect();
            for r in usize_ranges(&new) {
                for t in symbols_touching(&new_syms, r) {
                    let e = touched.entry(t.symbol.qualname.clone()).or_insert_with(|| (t.symbol.name.clone(), BTreeSet::new()));
                    if !old_names.contains(t.symbol.qualname.as_str()) {
                        e.1.insert("added");
                    } else {
                        e.1.extend(t.facets.iter().map(|f| if *f == Facet::Signature { "signature" } else { "body" }));
                    }
                }
            }
            for (q, (before_sig, after_sig, kind)) in &sig {
                let name = q.rsplit('.').next().unwrap_or(q).to_string();
                let e = touched.entry(q.clone()).or_insert_with(|| (name, BTreeSet::new()));
                e.1.insert(if *kind == SignatureChangeKind::Removed { "removed" } else { "signature" });
                let _ = (before_sig, after_sig);
            }
            for (q, (name, facets)) in touched {
                let change = if facets.contains("removed") {
                    "removed"
                } else if facets.contains("added") {
                    "added"
                } else if sig.contains_key(&q) {
                    "signature"
                } else {
                    "body"
                };
                let (bs, asg) = match sig.get(&q) {
                    Some((b, a, _)) => (Some(b.clone()), a.clone()),
                    None => (None, None),
                };
                symbols.push(json!({ "qualname": q, "name": name, "change": change, "before": bs, "after": asg }));
            }
            if let Some(a) = &after {
                uses.extend(referenced_names(a, lang, &usize_ranges(&new)));
            }
        }
        None => {
            let b = before.clone().unwrap_or_default();
            let a = after.clone().unwrap_or_default();
            removed.extend(names::removed_names(path, &b, &a, true).into_iter().map(|n| n.text));
            let lines: Vec<&str> = a.lines().collect();
            for (s, e) in &new {
                for i in (*s).max(1)..=*e {
                    if let Some(l) = lines.get(i as usize - 1) {
                        uses.extend(names::refs_of(path, l).into_iter().map(|n| n.text));
                    }
                }
            }
        }
    }
    let uses: Vec<String> = uses.into_iter().take(MAX_USES).collect();
    json!({
        "path": path, "status": status, "old": ranges_json(&old), "new": ranges_json(&new),
        "symbols": symbols, "removedNames": removed.into_iter().collect::<Vec<_>>(), "uses": uses,
    })
}

/// One commit: `sha`, author name and email, subject, committer time (seconds).
fn commit_info(cwd: &Path, c: &str) -> (String, String, String, i64) {
    let s = git_maybe(cwd, &["show", "-s", "--format=%an%x00%ae%x00%s%x00%ct", c]).unwrap_or_default();
    let mut p = s.split('\0');
    let (a, e, subj, t) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or("0"));
    (a.to_string(), e.to_string(), subj.to_string(), t.trim().parse().unwrap_or(0))
}

/// Build a branch's summary (spec/store.md §8). `db`: the store, for the reads of the works mascc recorded landing
/// into the branch; None (a git host): from the diff only.
pub fn build_summary(db: Option<&Db>, cwd: &Path, branch: &str, tip: &str, target: &str, target_tip: &str) -> Result<Value> {
    let base = merge_base(cwd, tip, target_tip).ok_or_else(|| crate::Error::Msg(format!("{branch} and {target} have no common history")))?;
    let recorded = recorded_commits(db, cwd, branch)?;
    let list = git_maybe(cwd, &["rev-list", "--reverse", "--topo-order", tip, &format!("^{base}")]).unwrap_or_default();
    let commits: Vec<String> = list.lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
    let mut txns: BTreeSet<i64> = BTreeSet::new();
    let mut commit_rows = vec![];
    let mut all_recorded = true;
    let mut any_recorded = false;
    for c in &commits {
        let (author, email, subject, time) = commit_info(cwd, c);
        let txn = recorded.get(c).copied();
        if let Some(t) = txn {
            txns.insert(t);
            any_recorded = true;
        } else {
            all_recorded = false;
        }
        let merge = git_maybe(cwd, &["rev-list", "--parents", "-n", "1", c]).is_some_and(|l| l.split_whitespace().count() > 2);
        commit_rows.push(json!({ "commit": c, "author": author, "email": email, "subject": subject, "time": time, "merge": merge, "txn": txn }));
    }
    let files_out = git_maybe(cwd, &["-c", "core.quotePath=false", "diff", "--no-renames", "--name-only", &base, tip]).unwrap_or_default();
    let mut files: Vec<&str> = files_out.lines().filter(|l| !l.is_empty()).collect();
    files.sort();
    let mut writes = vec![];
    parse_scope(|| {
        for f in &files {
            let mut w = file_change(cwd, &base, tip, f);
            let by = git_maybe(cwd, &["log", "--format=%H", tip, &format!("^{base}"), "--", f]).unwrap_or_default();
            let by: Vec<&str> = by.lines().filter(|l| !l.is_empty()).collect();
            let source = if !by.is_empty() && by.iter().all(|c| recorded.contains_key(*c)) { "store" } else { "diff" };
            w["commits"] = json!(by);
            w["source"] = json!(source);
            writes.push(w);
        }
    });
    let reads = recorded_reads(db, &txns)?;
    // The person: the author of the newest commit that is not a merge (a landing's merge commit is mascc's).
    let person = commit_rows.iter().rev().find(|c| c["merge"] != json!(true)).and_then(|c| c["commit"].as_str()).unwrap_or(tip).to_string();
    let (author, email, _, _) = commit_info(cwd, &person);
    let reads_known = if commits.is_empty() || all_recorded {
        "all"
    } else if any_recorded {
        "some"
    } else {
        "none"
    };
    Ok(json!({
        "format": FORMAT,
        "branch": branch,
        "target": target,
        "tip": tip,
        "mergeBase": base,
        "author": { "name": author, "email": email },
        "commits": commit_rows,
        "readsKnown": reads_known,
        "writes": writes,
        "reads": reads,
    }))
}

/// The summary's file text: JSON with two-space indents and a final newline (its blob is what "the same" means).
pub fn summary_text(s: &Value) -> String {
    format!("{}\n", mascc_stig_core::json::pretty(s))
}

/// The summary at a ref (`refs/mascc/obs/<branch>` or a fetched one).
pub fn read_summary(cwd: &Path, refname: &str) -> Option<Value> {
    let text = git_bytes(cwd, &["cat-file", "blob", &format!("{refname}:{SUMMARY_FILE}")], &[]).ok()?;
    let v: Value = serde_json::from_slice(&text).ok()?;
    (v.get("format").and_then(Value::as_str) == Some(FORMAT)).then_some(v)
}

/// Record `summary` at `refs/mascc/obs/<branch>` as a new commit on `parent` (None: the ref's own tip), unless the
/// file there is the same text. The commit's author and dates are fixed (mascc, the branch tip's committer time), so
/// the same summary on the same parent is the same commit. Returns (commit, changed).
pub fn record_summary(cwd: &Path, branch: &str, summary: &Value, parent: Option<&str>) -> std::result::Result<(String, bool), String> {
    let refname = obs_ref(branch);
    let parent = parent.map(str::to_string).or_else(|| rev_parse(cwd, &refname));
    let text = summary_text(summary);
    let blob = git_stdin(cwd, &["hash-object", "-w", "--stdin"], text.as_bytes(), &[])?;
    if let Some(p) = &parent {
        if blob_id(cwd, p, SUMMARY_FILE).as_deref() == Some(blob.as_str()) {
            if rev_parse(cwd, &refname).as_deref() != Some(p.as_str()) {
                g(cwd, &["update-ref", &refname, p])?;
            }
            return Ok((p.clone(), false));
        }
    }
    let tree = git_stdin(cwd, &["mktree"], format!("100644 blob {blob}\t{SUMMARY_FILE}\n").as_bytes(), &[])?;
    let tip = summary.get("tip").and_then(Value::as_str).unwrap_or("");
    let when = git_maybe(cwd, &["show", "-s", "--format=%ct", tip]).unwrap_or_else(|| "0".into());
    let date = format!("{} +0000", when.trim());
    let msg = format!("mascc: summary of {branch} at {}\n", &tip.chars().take(12).collect::<String>());
    let mut args = vec!["commit-tree", tree.as_str(), "-F", "-"];
    if let Some(p) = &parent {
        args.push("-p");
        args.push(p);
    }
    let env = [
        ("GIT_AUTHOR_NAME", SUMMARY_AUTHOR.0),
        ("GIT_AUTHOR_EMAIL", SUMMARY_AUTHOR.1),
        ("GIT_COMMITTER_NAME", SUMMARY_AUTHOR.0),
        ("GIT_COMMITTER_EMAIL", SUMMARY_AUTHOR.1),
        ("GIT_AUTHOR_DATE", date.as_str()),
        ("GIT_COMMITTER_DATE", date.as_str()),
    ];
    let commit = git_stdin(cwd, &args, msg.as_bytes(), &env)?;
    g(cwd, &["update-ref", &refname, &commit])?;
    Ok((commit, true))
}

fn git_stdin(cwd: &Path, args: &[&str], input: &[u8], env: &[(&str, &str)]) -> std::result::Result<String, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    child.stdin.take().ok_or("no stdin")?.write_all(input).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// ---------------------------------------------------------------- the changes of a summary, and what they touch

/// One change of another branch to one file, as news matches it.
#[derive(Debug, Clone)]
pub struct Change {
    pub path: String,
    pub old: Vec<(i64, i64)>,
    /// Symbols whose signature changed or that were removed: (name, qualname, change, before, after).
    pub signatures: Vec<(String, String, String, Option<String>, Option<String>)>,
    /// Symbols whose body changed (by name).
    pub bodies: Vec<String>,
    /// Names the change removed (headings, keys: files without a parser).
    pub removed: Vec<String>,
    /// The newest commit that touched the file, its subject and committer time (ms).
    pub commit: Option<String>,
    pub subject: Option<String>,
    pub time_ms: i64,
}

/// The changes a summary carries, file by file.
pub fn changes_of(summary: &Value) -> Vec<Change> {
    let commits: BTreeMap<&str, (&str, i64)> = summary["commits"]
        .as_array()
        .map(|a| a.iter().filter_map(|c| Some((c["commit"].as_str()?, (c["subject"].as_str().unwrap_or(""), c["time"].as_i64().unwrap_or(0))))).collect())
        .unwrap_or_default();
    summary["writes"]
        .as_array()
        .map(|ws| {
            ws.iter()
                .filter_map(|w| {
                    let path = w["path"].as_str()?.to_string();
                    let mut signatures = vec![];
                    let mut bodies = vec![];
                    for s in w["symbols"].as_array().into_iter().flatten() {
                        let name = s["name"].as_str().unwrap_or("").to_string();
                        match s["change"].as_str() {
                            Some(c @ ("signature" | "removed")) => signatures.push((
                                name,
                                s["qualname"].as_str().unwrap_or("").to_string(),
                                c.to_string(),
                                s["before"].as_str().map(str::to_string),
                                s["after"].as_str().map(str::to_string),
                            )),
                            Some("body") => bodies.push(name),
                            _ => {}
                        }
                    }
                    let removed = w["removedNames"].as_array().map(|a| a.iter().filter_map(|n| n.as_str().map(str::to_string)).collect()).unwrap_or_default();
                    let commit = w["commits"].as_array().and_then(|a| a.first()).and_then(Value::as_str).map(str::to_string);
                    let (subject, time) = commit.as_deref().and_then(|c| commits.get(c)).map(|(s, t)| (Some(s.to_string()), *t * 1000)).unwrap_or((None, 0));
                    Some(Change { path, old: ranges_of(w.get("old")), signatures, bodies, removed, commit, subject, time_ms: time })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What a piece of work (an open inner work, or this machine's branch) has: its reads and the lines it changed.
#[derive(Debug, Clone, Default)]
pub struct Interest {
    /// (path, lines or None for the whole file, the blob it read, when: ms).
    pub reads: Vec<(String, Option<(i64, i64)>, Option<String>, i64)>,
    /// Its changed files: path → (its text now, its changed line ranges, when it last wrote it: ms).
    pub changed: BTreeMap<String, (String, Vec<(i64, i64)>, i64)>,
}

/// A reason a change concerns a work: the envelope's "why you".
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Touch {
    pub path: String,
    pub lines: Option<(i64, i64)>,
    /// `calls` (its parsed code uses a changed symbol), `uses` (a line it wrote has the name), `read`, `wrote`.
    pub how: String,
    pub word: Option<String>,
}

/// The lines of `text` in `ranges` that use `word` (parsed: an identifier; else a whole word or a name reference).
fn uses_in(path: &str, text: &str, ranges: &[(i64, i64)], word: &str) -> Option<(i64, &'static str)> {
    let lines: Vec<&str> = text.lines().collect();
    let lang: Option<Lang> = lang_for(path);
    for (s, e) in ranges {
        for i in (*s).max(1)..=*e {
            let Some(l) = lines.get(i as usize - 1) else { continue };
            if !has_word(l, word) && !l.contains(word) {
                continue;
            }
            match lang {
                Some(lang) => {
                    if referenced_names(text, lang, &[[i as usize, i as usize]]).contains(word) {
                        return Some((i, "calls"));
                    }
                }
                None => {
                    let n = names::Name::definition(word);
                    if names::refs_of(path, l).iter().any(|r| names::refers(r, &n)) || has_word(l, word) {
                        return Some((i, "uses"));
                    }
                }
            }
        }
    }
    None
}

/// Why `change` (of another branch, from merge base `their_base`) concerns `interest`, if it does.
pub fn touches(cwd: &Path, change: &Change, their_base: &str, interest: &Interest) -> Vec<Touch> {
    let mut out: BTreeSet<Touch> = BTreeSet::new();
    // The names the change took away: changed or removed signatures, and removed headings and keys.
    let words: Vec<&str> = change.signatures.iter().map(|s| s.0.as_str()).chain(change.removed.iter().map(|r| r.as_str())).filter(|w| !w.is_empty()).collect();
    for (path, (text, ranges, _)) in &interest.changed {
        for w in &words {
            if let Some((line, how)) = uses_in(path, text, ranges, w) {
                out.insert(Touch { path: path.clone(), lines: Some((line, line)), how: how.into(), word: Some(w.to_string()) });
            }
        }
    }
    let base_blob = blob_id(cwd, their_base, &change.path);
    for (path, lines, version, _) in &interest.reads {
        if *path != change.path {
            continue;
        }
        let hit = match (lines, version, &base_blob) {
            // The same version as the other branch's base: the line numbers compare.
            (Some(r), Some(v), Some(b)) if v == b => change.old.iter().any(|o| overlaps(*o, *r)),
            _ => true,
        };
        if hit {
            out.insert(Touch { path: path.clone(), lines: *lines, how: "read".into(), word: None });
        }
    }
    if interest.changed.contains_key(&change.path) && out.iter().all(|t| t.path != change.path) {
        out.insert(Touch { path: change.path.clone(), lines: None, how: "wrote".into(), word: None });
    }
    out.into_iter().collect()
}

/// An open inner work's reads (from the store) and changed lines (its workspace against its base).
pub fn interest_of_txn(db: &Db, cwd: &Path, txn: &TxnRow, target_tip: Option<&str>) -> Result<Interest> {
    let mut it = Interest::default();
    let mut st = db.conn().prepare_cached(
        "SELECT r.path, a.line_start, a.line_end, a.version_before, c.ts_pre, a.mode FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
          WHERE c.txn_id = ? AND r.kind = 'file' AND r.scope = 'repo' AND a.mode IN ('read', 'write') ORDER BY a.id",
    )?;
    let rows: Vec<(String, Option<i64>, Option<i64>, Option<String>, Option<i64>, String)> =
        st.query_map(params![txn.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<std::result::Result<_, _>>()?;
    let mut written_at: BTreeMap<String, i64> = BTreeMap::new();
    for (p, a, b, v, ts, mode) in rows {
        if mode == "read" {
            let lines = match (a, b) {
                (Some(a), Some(b)) => Some((a, b)),
                _ => None,
            };
            it.reads.push((p, lines, v, ts.unwrap_or(0)));
        } else {
            let e = written_at.entry(p).or_insert(0);
            *e = (*e).max(ts.unwrap_or(0));
        }
    }
    let Some(content) = crate::workspaces::content(&txn.workspace) else { return Ok(it) };
    let head = content.head();
    let base = match (target_tip, &head) {
        (Some(t), _) => content.base(t, head.as_deref()),
        _ => None,
    }
    .or_else(|| txn.base_commit.clone());
    let Some(base) = base else { return Ok(it) };
    let _ = cwd;
    for path in content.changed_since(&base) {
        let Ok(Some(text)) = content.read_text(&path) else { continue };
        let ranges: Vec<(i64, i64)> = content.hunks_since(&base, &path).iter().map(|h| h.new).filter(|(a, b)| b >= a).collect();
        if ranges.is_empty() {
            continue;
        }
        let when = written_at.get(&path).copied().unwrap_or(0);
        it.changed.insert(path, (text, ranges, when));
    }
    Ok(it)
}

/// This machine's branch's own work since the merge base with the target: its changed lines (from git) and the
/// reads its summary has.
pub fn interest_of_branch(cwd: &Path, summary: &Value) -> Interest {
    let mut it = Interest::default();
    let tip = summary["tip"].as_str().unwrap_or("");
    for w in summary["writes"].as_array().into_iter().flatten() {
        let Some(path) = w["path"].as_str() else { continue };
        let ranges: Vec<(i64, i64)> = ranges_of(w.get("new")).into_iter().filter(|(a, b)| b >= a).collect();
        if ranges.is_empty() {
            continue;
        }
        if let Some(text) = text_at(cwd, tip, path) {
            it.changed.insert(path.to_string(), (text, ranges, 0));
        }
    }
    for r in summary["reads"].as_array().into_iter().flatten() {
        let Some(path) = r["path"].as_str() else { continue };
        let lines = ranges_of(Some(&json!([r["lines"].clone()]))).first().copied();
        it.reads.push((path.to_string(), lines, r["version"].as_str().map(str::to_string), 0));
    }
    it
}

// ---------------------------------------------------------------- news

/// One piece of news: a change of another branch that concerns a work here.
#[derive(Debug, Clone)]
pub struct News {
    pub branch: String,
    pub author: String,
    pub email: String,
    pub tip: String,
    pub change: Change,
    pub touches: Vec<Touch>,
    /// The inner work it concerns (None: this machine's branch itself).
    pub txn: Option<i64>,
    /// Its state for this machine: `committed` (on its branch, not on the target) or `landed` (on the target).
    pub state: &'static str,
    /// When this machine first had it (ms): the first fetch of a summary that carries the change's commit (the
    /// earliest news queued for that commit, else this fetch). Orders the change against a read or a write in the
    /// second of its commit time, which git keeps to the second only.
    pub seen_ms: i64,
}

impl News {
    /// What changed, in words: "changed the signature of `h0`" (the first symbol), else "changed lines 3–9".
    pub fn what(&self) -> String {
        if let Some((name, _, kind, before, after)) = self.change.signatures.first() {
            let more = if self.change.signatures.len() > 1 { format!(" (and {} more)", self.change.signatures.len() - 1) } else { String::new() };
            return match (kind.as_str(), before, after) {
                ("removed", _, _) => format!("removed or renamed `{name}`{more}"),
                (_, Some(b), Some(a)) => format!("changed the signature of `{name}`{more}: `{b}` → `{a}`"),
                _ => format!("changed the signature of `{name}`{more}"),
            };
        }
        if let Some(n) = self.change.removed.first() {
            return format!("removed or renamed `{n}`");
        }
        if let Some(b) = self.change.bodies.first() {
            return format!("changed the body of `{b}`");
        }
        match (self.change.old.first(), self.change.old.last()) {
            (Some(a), Some(b)) => {
                let (s, e) = (a.0.min(a.1.max(1)), b.1.max(b.0));
                if s == e {
                    format!("changed line {s}")
                } else {
                    format!("changed lines {s}–{e}")
                }
            }
            _ => "changed it".into(),
        }
    }

    fn who(&self) -> String {
        if self.author.is_empty() {
            format!("Branch {}", self.branch)
        } else {
            format!("Branch {} ({})", self.branch, self.author)
        }
    }

    /// The warning's text (its first line).
    pub fn message(&self, target: &str) -> String {
        let place = if self.state == "landed" { format!("landed on {target}") } else { format!("committed on {}, not on {target}", self.branch) };
        let why: Vec<String> = self
            .touches
            .iter()
            .take(3)
            .map(|t| {
                let at = match t.lines {
                    Some((a, b)) if a == b => format!("{} line {a}", t.path),
                    Some((a, b)) => format!("{} lines {a}–{b}", t.path),
                    None => t.path.clone(),
                };
                match (t.how.as_str(), &t.word) {
                    ("calls", Some(w)) => format!("your {at} calls `{w}`"),
                    ("uses", Some(w)) => format!("your {at} uses `{w}`"),
                    ("read", _) => format!("you read {at}"),
                    _ => format!("you changed {at}"),
                }
            })
            .collect();
        let mut s = format!("{}: {} {} ({place}).", self.change.path, self.who(), self.what());
        if !why.is_empty() {
            s.push(' ');
            let mut w = why.join("; ");
            if let Some(first) = w.get(..1) {
                w = format!("{}{}", first.to_uppercase(), &w[1..]);
            }
            s.push_str(&w);
            s.push('.');
        }
        s
    }

    fn severity(&self) -> &'static str {
        if self.touches.iter().any(|t| t.how == "calls" || t.how == "uses") && !self.change.signatures.is_empty() || !self.change.removed.is_empty() && self.touches.iter().any(|t| t.how == "uses") {
            "high"
        } else {
            "medium"
        }
    }

    /// Before or after the work's read and write (by time: the other branch's commit against the work's calls).
    fn relation(&self, interest: &Interest) -> &'static str {
        let c = self.change.time_ms;
        // The files of the work the change touches, and its newest write and read of them.
        let touched_paths: BTreeSet<&str> = self.touches.iter().map(|t| t.path.as_str()).collect();
        let write = touched_paths.iter().filter_map(|p| interest.changed.get(*p).map(|x| x.2)).filter(|t| *t > 0).max();
        let read = interest.reads.iter().filter(|r| touched_paths.contains(r.0.as_str())).map(|r| r.3).filter(|t| *t > 0).max();
        match (c, write, read) {
            (0, _, _) => "none",
            (c, Some(w), _) if self.came_after(c, w) => "after-write",
            (_, Some(_), _) => "before-write",
            (c, None, Some(r)) if self.came_after(c, r) => "after-read",
            (_, None, Some(_)) => "before-read",
            _ => "none",
        }
    }

    /// Did the change (committed in the second starting at `c` ms) come after the event at `t` ms? By the commit's
    /// time when the event is in another second; within the same second, git cannot tell (a commit made 0.4 s after
    /// the write has a time before it), so by when this machine first had the change: news can only follow that.
    fn came_after(&self, c: i64, t: i64) -> bool {
        if t < c {
            true
        } else if t >= c + 1000 {
            false
        } else {
            self.seen_ms > t
        }
    }

    /// The envelope, made when it is queued: mascc-stig-live delivers it as it is.
    pub fn envelope(&self, target: &str, remote: &str, interest: &Interest) -> Value {
        let commit = self.change.commit.clone().unwrap_or_else(|| self.tip.clone());
        let short: String = commit.chars().take(12).collect();
        let todo = if self.state == "landed" {
            format!("it is on {target}: merge {remote}/{target} into your branch when you are ready (`git fetch {remote} {target}`), then re-read {}.", self.change.path)
        } else {
            format!("see it with `git fetch {remote} {}` and `git show {short} -- {}`; it reaches you when it lands on {target}.", self.branch, self.change.path)
        };
        let mut who = Map::new();
        who.insert("agent".into(), Value::Null);
        who.insert("user".into(), json!(if self.author.is_empty() { None } else { Some(&self.author) }));
        who.insert("workspace".into(), Value::Null);
        who.insert("branch".into(), json!(self.branch));
        json!({
            "who": Value::Object(who),
            "why": { "task": null, "commitMessage": self.change.subject },
            "state": self.state,
            "notOn": if self.state == "landed" { Value::Null } else { json!(target) },
            "active": null,
            "whyYou": self.touches.iter().map(|t| json!({ "path": t.path, "lines": t.lines.map(|(a, b)| json!([a, b])), "how": t.how, "word": t.word })).collect::<Vec<_>>(),
            "order": { "change": null, "read": null, "write": null, "relation": self.relation(interest) },
            "merged": false,
            "blocksLanding": false,
            "todo": todo,
        })
    }

    pub fn to_json(&self, recipients: &[String]) -> Value {
        json!({
            "branch": self.branch, "author": self.author, "email": self.email, "tip": self.tip, "state": self.state,
            "path": self.change.path, "what": self.what(), "commit": self.change.commit, "subject": self.change.subject,
            "txn": self.txn, "recipients": recipients,
            "why": self.touches.iter().map(|t| json!({ "path": t.path, "lines": t.lines.map(|(a, b)| json!([a, b])), "how": t.how, "word": t.word })).collect::<Vec<_>>(),
        })
    }
}

/// What `mascc branch fetch` did.
#[derive(Debug, Clone, Default)]
pub struct FetchReport {
    pub remote: String,
    pub target: String,
    pub here: Vec<String>,
    /// The other branches' summaries: (branch, author, tip, landed on the target, files, commits).
    pub branches: Vec<Value>,
    pub news: Vec<Value>,
    pub queued: usize,
    /// The remote's other branches with no summary (listen-only or private): nothing of them is shown.
    pub not_shown: Vec<String>,
    pub error: Option<String>,
}

impl FetchReport {
    pub fn to_json(&self) -> Value {
        json!({ "remote": self.remote, "target": self.target, "here": self.here, "branches": self.branches, "notShown": self.not_shown, "news": self.news, "queued": self.queued, "error": self.error })
    }
}

/// Fetch the remote's branches and summaries (`refs/mascc/obs/*` into [`fetched_prefix`]).
pub fn fetch(cwd: &Path, remote: &str) -> std::result::Result<(), String> {
    let prefix = fetched_prefix(remote);
    g(cwd, &["fetch", "--quiet", "--prune", "--no-tags", remote, &format!("+refs/heads/*:refs/remotes/{remote}/*"), &format!("+refs/mascc/obs/*:{prefix}*")]).map(|_| ())
}

/// The summaries under a ref prefix: (branch, ref).
pub fn summaries_under(cwd: &Path, prefix: &str) -> Vec<(String, String)> {
    let out = git_maybe(cwd, &["for-each-ref", "--format=%(refname)", prefix]).unwrap_or_default();
    out.lines().filter(|l| !l.is_empty()).map(|r| (r.trim_start_matches(prefix).to_string(), r.to_string())).collect()
}

/// The branches this machine works on: its main checkout's branch and the targets of its open works.
pub fn here_branches(db: &Db, cwd: &Path, open: &[TxnRow]) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    if let Some(b) = git_maybe(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]).filter(|b| !b.is_empty()) {
        out.insert(b);
    }
    for t in open {
        if let Some(w) = db.get_workspace(&t.workspace.id)? {
            if let Some(tg) = w.target {
                out.insert(tg);
            }
        }
    }
    Ok(out)
}

/// When this machine first queued news of `commit` of `branch` (ms), if it has.
fn first_seen(db: &Db, branch: &str, commit: &str) -> Result<Option<i64>> {
    let like = format!("branch:{}:{}:%", like_escape(branch), like_escape(commit));
    Ok(db.conn().query_row("SELECT MIN(created_at) FROM notification WHERE dedupe_key LIKE ? ESCAPE '\\'", params![like], |r| r.get(0))?)
}

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// When a summary last moved (ms): its commit's date, which is the branch tip's committer time (record_summary).
pub fn summary_moved_ms(cwd: &Path, refname: &str) -> Option<i64> {
    git_maybe(cwd, &["show", "-s", "--format=%ct", refname])?.trim().parse::<i64>().ok().map(|s| s * 1000)
}

/// Is a source dormant: its summary has not moved for `dormant_after_ms` (0: never dormant)?
pub fn is_dormant(moved_ms: Option<i64>, now: i64, dormant_after_ms: i64) -> bool {
    dormant_after_ms > 0 && moved_ms.is_some_and(|m| now - m > dormant_after_ms)
}

/// Compare the other branches' fetched summaries with this machine's branch and open works; queue news to the
/// works' agents. `cwd`: the main checkout. A dormant source (its summary has not moved for `dormant_after_ms`) is
/// listed with its state, and gives no news until it moves again.
pub fn analyse(db: &Db, cwd: &Path, remote: &str, target: &str, now: i64, dormant_after_ms: i64) -> Result<FetchReport> {
    let mut rep = FetchReport { remote: remote.into(), target: target.into(), ..Default::default() };
    let Some((_, target_tip)) = resolve_target(cwd, target, remote) else {
        rep.error = Some(format!("no branch {target} here or on {remote}"));
        return Ok(rep);
    };
    let open: Vec<TxnRow> = db.list_txns(Some("open"), None)?;
    let here = here_branches(db, cwd, &open)?;
    rep.here = here.iter().cloned().collect();
    // This machine's own branches, as summaries (to match their committed work).
    let mut own: Vec<(String, Interest, String)> = vec![];
    for b in &here {
        if b == target {
            continue;
        }
        if let Some(tip) = resolve_branch(cwd, b, remote) {
            if let Ok(s) = build_summary(Some(db), cwd, b, &tip, target, &target_tip) {
                own.push((b.clone(), interest_of_branch(cwd, &s), tip));
            }
        }
    }
    let mut works: Vec<(TxnRow, Interest, Option<String>)> = vec![];
    for t in open {
        let tg = db.get_workspace(&t.workspace.id)?.and_then(|w| w.target);
        let tip = tg.as_deref().and_then(|b| resolve_branch(cwd, b, remote));
        let head = crate::workspaces::content(&t.workspace).and_then(|c| c.head());
        let it = parse_scope(|| interest_of_txn(db, cwd, &t, tip.as_deref()))?;
        works.push((t, it, head));
    }
    let summarised: BTreeSet<String> = summaries_under(cwd, &fetched_prefix(remote)).into_iter().map(|(b, _)| b).collect();
    let heads = format!("refs/remotes/{remote}/");
    rep.not_shown = summaries_under(cwd, &heads).into_iter().map(|(b, _)| b).filter(|b| b != "HEAD" && b != target && !here.contains(b) && !summarised.contains(b)).collect();
    for (branch, refname) in summaries_under(cwd, &fetched_prefix(remote)) {
        if here.contains(&branch) || branch == target {
            continue;
        }
        let Some(s) = read_summary(cwd, &refname) else { continue };
        let moved = summary_moved_ms(cwd, &refname);
        let dormant = is_dormant(moved, now, dormant_after_ms);
        let tip = s["tip"].as_str().unwrap_or("").to_string();
        let base = s["mergeBase"].as_str().unwrap_or("").to_string();
        let landed = !tip.is_empty() && is_ancestor(cwd, &tip, &target_tip);
        let author = s["author"]["name"].as_str().unwrap_or("").to_string();
        let email = s["author"]["email"].as_str().unwrap_or("").to_string();
        rep.branches.push(json!({
            "branch": branch, "author": author, "tip": tip, "landed": landed,
            "commits": s["commits"].as_array().map(Vec::len).unwrap_or(0),
            "files": s["writes"].as_array().map(|w| w.iter().filter_map(|x| x["path"].as_str()).collect::<Vec<_>>()).unwrap_or_default(),
            "readsKnown": s["readsKnown"],
            "state": if dormant { "dormant" } else { "active" }, "movedAt": moved,
        }));
        if dormant {
            continue; // no news until it moves again
        }
        let state: &'static str = if landed { "landed" } else { "committed" };
        let changes = parse_scope(|| changes_of(&s));
        for change in changes {
            let seen_ms = first_seen(db, &branch, change.commit.as_deref().unwrap_or(&tip))?.unwrap_or(now);
            // This machine's branches: news for people (status), when the branch lacks the change.
            for (b, it, own_tip) in &own {
                if is_ancestor(cwd, &tip, own_tip) {
                    continue;
                }
                let t = parse_scope(|| touches(cwd, &change, &base, it));
                if !t.is_empty() {
                    let n = News { branch: branch.clone(), author: author.clone(), email: email.clone(), tip: tip.clone(), change: change.clone(), touches: t, txn: None, state, seen_ms };
                    let mut j = n.to_json(&[]);
                    j["for"] = json!(b);
                    rep.news.push(j);
                }
            }
            for (txn, it, head) in &works {
                if head.as_deref().is_some_and(|h| is_ancestor(cwd, &tip, h)) {
                    continue; // the work has it already
                }
                let t = parse_scope(|| touches(cwd, &change, &base, it));
                if t.is_empty() {
                    continue;
                }
                let n = News { branch: branch.clone(), author: author.clone(), email: email.clone(), tip: tip.clone(), change: change.clone(), touches: t, txn: Some(txn.id), state, seen_ms };
                let recipients = crate::notify::txn_recipients(db, txn.id)?;
                let message = n.message(target);
                let envelope = n.envelope(target, remote, it);
                let first = n.touches.first();
                let mut queued_to = vec![];
                for r in &recipients {
                    let detail = json!({
                        "branch": branch, "author": author, "email": email, "tip": tip, "commit": n.change.commit, "state": state, "target": target,
                        "lines": first.and_then(|t| t.lines).map(|(a, b)| json!([a, b])),
                        "envelope": envelope.clone(),
                    });
                    let key = format!("branch:{branch}:{}:{}:{}:{r}", n.change.commit.as_deref().unwrap_or(&tip), n.change.path, txn.id);
                    let row = NewNotification {
                        recipient_session: r.clone(),
                        recipient_txn: Some(txn.id),
                        source_session: None,
                        source_txn: None,
                        source_call: None,
                        kind: KIND.into(),
                        severity: n.severity().into(),
                        path: Some(n.change.path.clone()),
                        message: message.clone(),
                        detail_json: Some(detail.to_string()),
                        dedupe_key: key,
                        coalesce_key: None,
                        created_at: now,
                    };
                    if db.with_tx(|db| db.enqueue_notification(&row))? {
                        rep.queued += 1;
                    }
                    queued_to.push(r.clone());
                }
                let mut j = n.to_json(&queued_to);
                j["for"] = json!(format!("txn #{}", txn.id));
                rep.news.push(j);
            }
        }
    }
    Ok(rep)
}

// ---------------------------------------------------------------- the outer landing check

/// What `mascc branch check` found.
#[derive(Debug, Clone, Default)]
pub struct CheckReport {
    pub branch: String,
    pub target: String,
    pub tip: String,
    pub target_tip: String,
    pub merge_base: String,
    pub findings: Vec<Value>,
    /// The branches that landed on the target since the merge base (with a summary).
    pub landed: Vec<Value>,
}

impl CheckReport {
    pub fn passed(&self) -> bool {
        !self.findings.iter().any(|f| f["level"] == json!("error"))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "result": if self.passed() { "pass" } else { "fail" },
            "branch": self.branch, "target": self.target, "tip": self.tip, "targetTip": self.target_tip, "mergeBase": self.merge_base,
            "landedMeanwhile": self.landed, "findings": self.findings,
        })
    }
}

/// Who made the target's change to `path`: the summary of a branch that landed meanwhile and wrote it, else the
/// newest commit on the target since the merge base that touched it.
fn by_of(cwd: &Path, base: &str, target_tip: &str, path: &str, meanwhile: &[(String, Value)]) -> Value {
    let newest = git_maybe(cwd, &["log", "-1", "--format=%H%x00%an%x00%s", target_tip, &format!("^{base}"), "--", path]).unwrap_or_default();
    let mut p = newest.split('\0');
    let (commit, author, subject) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""));
    for (b, s) in meanwhile {
        if s["writes"].as_array().is_some_and(|w| w.iter().any(|x| x["path"].as_str() == Some(path))) {
            return json!({ "branch": b, "author": s["author"]["name"], "commit": if commit.is_empty() { Value::Null } else { json!(commit) }, "subject": subject });
        }
    }
    json!({ "branch": null, "author": if author.is_empty() { Value::Null } else { json!(author) }, "commit": if commit.is_empty() { Value::Null } else { json!(commit) }, "subject": subject })
}

fn by_words(by: &Value, target: &str) -> String {
    let short = by["commit"].as_str().map(|c| c.chars().take(10).collect::<String>()).unwrap_or_default();
    match (by["branch"].as_str(), by["author"].as_str()) {
        (Some(b), Some(a)) if !a.is_empty() => format!("{b} ({a}), landed on {target} in {short}"),
        (Some(b), _) => format!("{b}, landed on {target} in {short}"),
        (None, Some(a)) => format!("{a} on {target} in {short}"),
        _ => format!("{target} in {short}"),
    }
}

/// The outer landing check: `branch` (its tip `tip`) against `target` (its tip `target_tip`). `summaries`: the
/// summaries known here (published and fetched), to name the branches that landed meanwhile and to find the branch's
/// own reads.
pub fn check_branch(cwd: &Path, branch: &str, tip: &str, target: &str, target_tip: &str, summaries: &[(String, Value)], own: Option<&Value>) -> Result<CheckReport> {
    let base = merge_base(cwd, tip, target_tip).ok_or_else(|| crate::Error::Msg(format!("{branch} and {target} have no common history")))?;
    let mut rep = CheckReport { branch: branch.into(), target: target.into(), tip: tip.into(), target_tip: target_tip.into(), merge_base: base.clone(), ..Default::default() };
    if base == target_tip {
        return Ok(rep); // the target has nothing the branch lacks
    }
    // The other branches that landed on the target since the merge base: their tip is on the target, not in the base.
    let meanwhile: Vec<(String, Value)> = summaries
        .iter()
        .filter(|(b, s)| {
            b != branch && s["tip"].as_str().is_some_and(|t| is_ancestor(cwd, t, target_tip) && !is_ancestor(cwd, t, &base))
        })
        .cloned()
        .collect();
    rep.landed = meanwhile.iter().map(|(b, s)| json!({ "branch": b, "author": s["author"]["name"], "tip": s["tip"] })).collect();
    // Textual conflicts: git can't merge them.
    let mt = std::process::Command::new("git")
        .args(["merge-tree", "--write-tree", "--name-only", "--no-messages", target_tip, tip])
        .current_dir(cwd)
        .output();
    if let Ok(o) = &mt {
        if o.status.code() == Some(1) {
            let text = String::from_utf8_lossy(&o.stdout);
            for path in text.lines().skip(1).filter(|l| !l.is_empty()) {
                let by = by_of(cwd, &base, target_tip, path, &meanwhile);
                rep.findings.push(json!({
                    "kind": "conflict", "severity": "high", "level": "error", "path": path, "line": null, "symbol": null, "by": by,
                    "message": format!("{path}: {branch} and {target} changed the same lines (changed by {}); git can't merge them. Merge {target} into {branch} and resolve it.", by_words(&by, target)),
                }));
            }
        }
    }
    let main_side = summarise_range(cwd, &base, target_tip);
    let mine = summarise_range(cwd, &base, tip);
    let mine_changes = changes_of(&json!({ "writes": mine, "commits": [] }));
    let main_changes = changes_of(&json!({ "writes": main_side, "commits": [] }));
    let mine_interest = interest_of_branch(cwd, &json!({ "tip": tip, "writes": mine, "reads": own.map(|o| o["reads"].clone()).unwrap_or(json!([])) }));
    let main_interest = interest_of_branch(cwd, &json!({ "tip": target_tip, "writes": main_side, "reads": [] }));
    parse_scope(|| {
        // Incoming: the target changed something the branch's new lines use.
        for c in &main_changes {
            for t in touches(cwd, c, &base, &mine_interest) {
                let by = by_of(cwd, &base, target_tip, &c.path, &meanwhile);
                let (kind, severity, level, msg) = match (t.how.as_str(), &t.word) {
                    ("calls" | "uses", Some(w)) => (
                        "write_skew",
                        "high",
                        "error",
                        format!(
                            "{}:{}: {branch} uses `{w}`, which {} changed in {} ({}). Merge {target} into {branch} and update the use.",
                            t.path,
                            t.lines.map(|l| l.0).unwrap_or(0),
                            by_words(&by, target),
                            c.path,
                            describe_change(c, w)
                        ),
                    ),
                    ("read", _) => (
                        "stale_read",
                        "medium",
                        "warn",
                        format!("{}: {branch}'s work read it, and {} changed it since ({}).", t.path, by_words(&by, target), describe_lines(c)),
                    ),
                    _ => continue, // both changed the file: git's merge (above) judges the lines
                };
                rep.findings.push(json!({
                    "kind": kind, "severity": severity, "level": level, "direction": "incoming", "path": t.path, "line": t.lines.map(|l| l.0),
                    "symbol": t.word, "by": by, "changedIn": c.path, "message": msg,
                }));
            }
        }
        // Outgoing: the branch changed something the target's new lines (since the merge base) use.
        for c in &mine_changes {
            for t in touches(cwd, c, &base, &main_interest) {
                let (Some(w), "calls" | "uses") = (&t.word, t.how.as_str()) else { continue };
                let by = by_of(cwd, &base, target_tip, &t.path, &meanwhile);
                rep.findings.push(json!({
                    "kind": "write_skew", "severity": "high", "level": "error", "direction": "outgoing", "path": t.path, "line": t.lines.map(|l| l.0),
                    "symbol": w, "by": by, "changedIn": c.path,
                    "message": format!(
                        "{}:{}: {} added a use of `{w}`, which {branch} changes in {} ({}). Merge {target} into {branch} and update that use.",
                        t.path, t.lines.map(|l| l.0).unwrap_or(0), by_words(&by, target), c.path, describe_change(c, w)
                    ),
                }));
            }
        }
    });
    rep.findings.sort_by(|a, b| {
        let k = |f: &Value| (f["level"] != json!("error"), f["path"].as_str().unwrap_or("").to_string(), f["line"].as_i64().unwrap_or(0), f["kind"].as_str().unwrap_or("").to_string());
        k(a).cmp(&k(b))
    });
    rep.findings.dedup();
    Ok(rep)
}

fn describe_change(c: &Change, w: &str) -> String {
    match c.signatures.iter().find(|s| s.0 == w) {
        Some((_, _, k, _, _)) if k == "removed" => "removed or renamed".into(),
        Some((_, _, _, Some(b), Some(a))) => format!("`{b}` → `{a}`"),
        Some(_) => "its signature changed".into(),
        None => "removed or renamed".into(),
    }
}

fn describe_lines(c: &Change) -> String {
    match (c.old.first(), c.old.last()) {
        (Some(a), Some(b)) => format!("lines {}–{}", a.0.min(a.1.max(1)), b.1.max(b.0)),
        _ => "its lines".into(),
    }
}

/// The writes of a range of history, as a summary has them.
fn summarise_range(cwd: &Path, from: &str, to: &str) -> Vec<Value> {
    let files = git_maybe(cwd, &["-c", "core.quotePath=false", "diff", "--no-renames", "--name-only", from, to]).unwrap_or_default();
    let mut files: Vec<&str> = files.lines().filter(|l| !l.is_empty()).collect();
    files.sort();
    // One parse per file version for the whole range.
    parse_scope(|| files.into_iter().map(|f| file_change(cwd, from, to, f)).collect())
}

/// Every summary this repository has: published ones (`refs/mascc/obs/*`) and fetched ones, by branch (a published
/// one wins).
pub fn known_summaries(cwd: &Path) -> Vec<(String, Value)> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    let fetched = git_maybe(cwd, &["for-each-ref", "--format=%(refname)", "refs/mascc/fetched/"]).unwrap_or_default();
    for r in fetched.lines().filter(|l| !l.is_empty()) {
        // refs/mascc/fetched/<remote>/<branch>
        let rest = r.trim_start_matches("refs/mascc/fetched/");
        let Some((_, branch)) = rest.split_once('/') else { continue };
        if let Some(s) = read_summary(cwd, r) {
            out.insert(branch.to_string(), s);
        }
    }
    for (branch, r) in summaries_under(cwd, "refs/mascc/obs/") {
        if let Some(s) = read_summary(cwd, &r) {
            out.insert(branch, s);
        }
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_ranges() {
        assert!(has_word("x = h0(1)", "h0"));
        assert!(!has_word("x = h01(1)", "h0"));
        assert!(!has_word("x = ah0(1)", "h0"));
        assert!(overlaps((3, 5), (5, 9)));
        assert!(!overlaps((3, 5), (6, 9)));
        // An insertion before line 6 touches lines 5 and 6.
        assert!(overlaps((6, 5), (5, 5)));
        assert_eq!(obs_ref("feature/alice"), "refs/mascc/obs/feature/alice");
        assert_eq!(fetched_prefix("git@host:x"), "refs/mascc/fetched/git_host_x/");
        let day = 24 * 3_600_000;
        assert!(is_dormant(Some(0), 15 * day, 14 * day) && !is_dormant(Some(2 * day), 15 * day, 14 * day));
        assert!(!is_dormant(Some(0), 15 * day, 0) && !is_dormant(None, 15 * day, 14 * day));
    }

    // The branch-coord worker's case: Alice committed 0.4 s after Bob's write, in the same second; git's commit time
    // (10 s) put it before the write (10.4 s), and the envelope said "your write came after it".
    #[test]
    fn the_order_within_one_second_follows_when_the_change_reached_this_machine() {
        let n = |seen_ms: i64| News {
            branch: "feature/alice".into(),
            author: "Alice".into(),
            email: String::new(),
            tip: "t".into(),
            change: Change { path: "lib/h.py".into(), old: vec![], signatures: vec![], bodies: vec![], removed: vec![], commit: None, subject: None, time_ms: 10_000 },
            touches: vec![Touch { path: "lib/m10.py".into(), lines: Some((6, 6)), how: "calls".into(), word: Some("h0".into()) }],
            txn: Some(1),
            state: "committed",
            seen_ms,
        };
        let mut it = Interest::default();
        it.changed.insert("lib/m10.py".into(), (String::new(), vec![(6, 6)], 10_400));
        assert_eq!(n(10_900).relation(&it), "after-write", "fetched after the write: it came after it");
        assert_eq!(n(10_200).relation(&it), "before-write", "had here before the write");
        // Another second: the commit's time decides, whenever it was fetched.
        it.changed.insert("lib/m10.py".into(), (String::new(), vec![(6, 6)], 9_990));
        assert_eq!(n(0).relation(&it), "after-write");
        it.changed.insert("lib/m10.py".into(), (String::new(), vec![(6, 6)], 11_000));
        assert_eq!(n(20_000).relation(&it), "before-write");
    }

    #[test]
    fn news_text_names_the_branch_the_change_and_the_use() {
        let n = News {
            branch: "feature/alice".into(),
            author: "Alice".into(),
            email: "a@x".into(),
            tip: "t".into(),
            change: Change {
                path: "pkg/h.py".into(),
                old: vec![(4, 5)],
                signatures: vec![("h0".into(), "h0".into(), "signature".into(), Some("def h0(x)".into()), Some("def h0(x, y)".into()))],
                bodies: vec![],
                removed: vec![],
                commit: Some("c0ffee".into()),
                subject: Some("h0 takes y".into()),
                time_ms: 0,
            },
            touches: vec![Touch { path: "pkg/m10.py".into(), lines: Some((14, 14)), how: "calls".into(), word: Some("h0".into()) }],
            txn: Some(3),
            state: "committed",
            seen_ms: 0,
        };
        assert_eq!(
            n.message("main"),
            "pkg/h.py: Branch feature/alice (Alice) changed the signature of `h0`: `def h0(x)` → `def h0(x, y)` (committed on feature/alice, not on main). Your pkg/m10.py line 14 calls `h0`."
        );
        assert_eq!(n.severity(), "high");
        let e = n.envelope("main", "origin", &Interest::default());
        assert_eq!(e["who"]["branch"], json!("feature/alice"));
        assert_eq!(e["notOn"], json!("main"));
        assert!(e["todo"].as_str().unwrap().contains("git show c0ffee -- pkg/h.py"));
    }
}
