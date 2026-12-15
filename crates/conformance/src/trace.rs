//! Golden traces: what mascc was given and what it answered, with the git state needed to replay it
//! against another build ([`crate::replay`]). Recorded by a shim in front of the mascc command, never by changing
//! mascc: every hook invocation (stdin payload, env, cwd, time, stdout, exit code) and every mascc command the bench ran.
//!
//! Git state. Before and after each event the shim snapshots the repository: every branch (refs/heads/*), and for every
//! worktree its HEAD, its branch, its index as a tree, and its working files as a tree (`git add -A` into a copy of the
//! index). The trees are kept reachable by a "pin" commit per snapshot, and at the end the whole repository goes into a
//! git bundle with the pins under refs/trace/*.
//!
//! The trace file holds no absolute path of the recording machine: the run's root directory is written as `<ROOT>`, and
//! a HOME outside it as `<HOME>`. Commit dates are fixed for mascc's processes (GIT_*_DATE), so commits mascc makes get
//! the same ids in a replay.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::names::{mascc_env_vars, FOREIGN_ENV_VARS};
use crate::{argv, process};

pub const TRACE_VERSION: u32 = 1;
pub const ROOT: &str = "<ROOT>";
pub const HOME: &str = "<HOME>";

/// Environment of the shim itself (not passed on to mascc).
pub mod shim_env {
    /// Directory the shim writes one event file per invocation into. Unset: the shim only forwards.
    pub const DIR: &str = "BENCH_TRACE_DIR";
    /// The run's root directory (paths in the trace are relative to it).
    pub const ROOT: &str = "BENCH_TRACE_ROOT";
    /// The command the shim forwards to, as a JSON array (default: the mascc binary).
    pub const TARGET: &str = "BENCH_TRACE_TARGET";
    /// Epoch ms of the start of the recording: event times are offsets from it.
    pub const T0: &str = "BENCH_TRACE_T0";
    pub const ALL: &[&str] = &[DIR, ROOT, TARGET, T0];
}

/// Fixed commit dates for mascc's processes, in recording and replay: commits it makes get the same ids.
pub const FIXED_DATES: &[(&str, &str)] = &[("GIT_AUTHOR_DATE", "1700000000 +0000"), ("GIT_COMMITTER_DATE", "1700000000 +0000")];

/// The environment variables a trace records for each event: mascc's own, the foreign ones it reads, git identity.
pub fn recorded_env() -> Vec<&'static str> {
    let mut v = mascc_env_vars();
    v.extend_from_slice(FOREIGN_ENV_VARS);
    v.extend_from_slice(&[
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_AUTHOR_DATE",
        "GIT_COMMITTER_DATE",
    ]);
    v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeState {
    /// Relative to the run root.
    pub path: String,
    pub head: Option<String>,
    /// refs/heads/<name>, or null (detached).
    pub branch: Option<String>,
    /// The index as a tree (null: it has unmerged entries).
    pub index: Option<String>,
    /// The working files (tracked and untracked, not ignored) as a tree.
    pub tree: Option<String>,
    /// A commit that keeps both trees reachable (for the bundle).
    pub pin: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitState {
    /// refs/heads/* → commit.
    pub refs: BTreeMap<String, String>,
    pub worktrees: Vec<WorktreeState>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceEvent {
    #[serde(default)]
    pub seq: usize,
    /// ms since the start of the recording.
    pub t: i64,
    /// "hook" or "command".
    pub kind: String,
    /// argv after the mascc command (e.g. ["hook", "--agent", "codex"], ["land", "--json"]).
    pub args: Vec<String>,
    /// Working directory (<ROOT>/…).
    pub cwd: String,
    pub env: Map<String, Value>,
    pub stdin: Option<String>,
    /// The local policy (policy.json in mascc's state directory) when the event ran, or null.
    #[serde(rename = "localPolicy")]
    pub local_policy: Option<String>,
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    /// The state before the event; in the file, null when it is the previous event's `after`.
    pub before: Option<GitState>,
    /// The state after the event; in the file, null when it is this event's `before`.
    pub after: Option<GitState>,
}

impl TraceEvent {
    /// The state before the event (after [`expand_states`]).
    pub fn before(&self) -> &GitState {
        self.before.as_ref().expect("an expanded trace")
    }
    /// The state after the event (after [`expand_states`]).
    pub fn after(&self) -> &GitState {
        self.after.as_ref().expect("an expanded trace")
    }
    /// A recorded environment variable.
    pub fn env_var(&self, k: &str) -> Option<&str> {
        self.env.get(k).and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trace {
    pub version: u32,
    pub name: String,
    /// How the trace was made (bench and its settings).
    pub source: String,
    /// The main worktree, relative to the root.
    pub main: String,
    /// The bundle file, next to the trace file.
    pub bundle: String,
    pub events: Vec<TraceEvent>,
}

// ---------------------------------------------------------------- git

/// What a git command did (stdout and stderr trimmed).
#[derive(Debug, Clone)]
pub struct GitRun {
    pub code: i32,
    pub out: String,
    pub err: String,
}

/// `git <args>` in `cwd` with this process's environment plus `env`.
pub fn git_run<A: AsRef<str>>(cwd: impl AsRef<Path>, args: &[A], env: &[(&str, &str)]) -> GitRun {
    git_run_input(cwd, args, env, None)
}

/// [`git_run`] with stdin.
pub fn git_run_input<A: AsRef<str>>(cwd: impl AsRef<Path>, args: &[A], env: &[(&str, &str)], input: Option<&str>) -> GitRun {
    let mut e = process::current_env();
    e.extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let r = process::spawn(&argv!["git", args], cwd.as_ref(), input, Some(&e));
    GitRun { code: r.code, out: r.stdout.trim().to_string(), err: r.stderr.trim().to_string() }
}

fn git_out<A: AsRef<str>>(cwd: &Path, args: &[A], env: &[(&str, &str)]) -> Option<String> {
    let r = git_run(cwd, args, env);
    (r.code == 0).then_some(r.out)
}

const PIN_ENV: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "trace"),
    ("GIT_AUTHOR_EMAIL", "trace@example.com"),
    ("GIT_COMMITTER_NAME", "trace"),
    ("GIT_COMMITTER_EMAIL", "trace@example.com"),
    ("GIT_AUTHOR_DATE", "1700000000 +0000"),
    ("GIT_COMMITTER_DATE", "1700000000 +0000"),
];

/// The worktrees of the repository `cwd` is in: absolute paths (as git prints them), those that exist.
pub fn list_worktrees(cwd: impl AsRef<Path>) -> Vec<PathBuf> {
    let Some(out) = git_out(cwd.as_ref(), &["worktree", "list", "--porcelain"], &[]) else { return Vec::new() };
    out.lines().filter_map(|l| l.strip_prefix("worktree ")).map(PathBuf::from).filter(|p| p.exists()).collect()
}

/// One worktree's state; `with_pin`: also a commit that keeps its trees reachable (when they differ from HEAD's).
pub fn worktree_state(abs: &Path, root: &Path, with_pin: bool) -> WorktreeState {
    // One rev-parse: HEAD, its tree, the index file, and the branch ("HEAD" when detached). Fails before the first commit.
    let info = git_out(abs, &["rev-parse", "HEAD", "HEAD^{tree}", "--path-format=absolute", "--git-path", "index", "--symbolic-full-name", "HEAD"], &[]);
    let parts: Vec<String> = info.as_deref().map(|i| i.split('\n').map(str::to_string).collect()).unwrap_or_default();
    let get = |i: usize| parts.get(i).cloned();
    let (head, head_tree, idx_path, sym) = (get(0), get(1), get(2), get(3));
    let branch = match &sym {
        Some(s) if s != "HEAD" => Some(s.clone()),
        _ if info.is_some() => None,
        _ => git_out(abs, &["symbolic-ref", "-q", "HEAD"], &[]),
    };
    let index = git_out(abs, &["write-tree"], &[]);
    // The working files: `git add -A` into a copy of the index (the copy makes it fast; the real index is untouched).
    let tmp = tempfile::Builder::new().prefix("mascc-trace-idx-").tempdir().expect("a temp dir");
    let copy = tmp.path().join("index");
    let real = idx_path.or_else(|| git_out(abs, &["rev-parse", "--path-format=absolute", "--git-path", "index"], &[]));
    if let Some(real) = real.filter(|r| Path::new(r).exists()) {
        let _ = fs::copy(real, &copy);
    }
    let copy_s = copy.to_string_lossy().into_owned();
    let env = [("GIT_INDEX_FILE", copy_s.as_str())];
    let tree = if git_run(abs, &["add", "-A", "--", "."], &env).code == 0 { git_out(abs, &["write-tree"], &env) } else { None };
    drop(tmp);
    let mut pin = None;
    if let (true, Some(tree), Some(index)) = (with_pin, &tree, &index) {
        if !(Some(tree) == head_tree.as_ref() && Some(index) == head_tree.as_ref()) {
            let mut parents: Vec<String> = head.iter().flat_map(|h| ["-p".to_string(), h.clone()]).collect();
            let idx = if Some(index) == head_tree.as_ref() {
                None
            } else {
                git_out(abs, &argv!["commit-tree", index, &parents, "-m", "trace: index"], PIN_ENV)
            };
            if let Some(i) = idx {
                parents.extend(["-p".to_string(), i]);
            }
            pin = git_out(abs, &argv!["commit-tree", tree, &parents, "-m", "trace: worktree"], PIN_ENV);
        }
    }
    WorktreeState { path: rel(root, abs), head, branch, index, tree, pin }
}

/// The whole repository's state: branches and every worktree (sorted by path as `localeCompare` sorts).
pub fn git_state(any_worktree: &Path, root: &Path, with_pin: bool) -> GitState {
    let mut refs = BTreeMap::new();
    let out = git_out(any_worktree, &["for-each-ref", "--format=%(objectname) %(refname)", "refs/heads"], &[]).unwrap_or_default();
    for line in out.lines().filter(|l| !l.is_empty()) {
        let mut it = line.split(' ');
        if let (Some(oid), Some(name)) = (it.next(), it.next()) {
            refs.insert(name.to_string(), oid.to_string());
        }
    }
    let mut worktrees: Vec<WorktreeState> = list_worktrees(any_worktree).iter().map(|w| worktree_state(w, root, with_pin)).collect();
    worktrees.sort_by(|a, b| locale_compare(&a.path, &b.path));
    GitState { refs, worktrees }
}

/// An approximation of ICU's root collation (`String.prototype.localeCompare`) for paths: punctuation before digits
/// before letters, letters case-insensitively first, then lower case before upper case.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    fn class(c: char) -> (u8, char) {
        if c.is_alphabetic() {
            (2, c.to_lowercase().next().unwrap_or(c))
        } else if c.is_numeric() {
            (1, c)
        } else {
            (0, c)
        }
    }
    let primary = a.chars().map(class).cmp(b.chars().map(class));
    primary.then_with(|| a.chars().map(|c| c.is_uppercase()).cmp(b.chars().map(|c| c.is_uppercase()))).then_with(|| a.cmp(b))
}

/// `abs` relative to `root` (both resolved), or "." for the root itself.
pub fn rel(root: &Path, abs: &Path) -> String {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let abs = abs.canonicalize().unwrap_or_else(|_| abs.to_path_buf());
    let r = relative(&root, &abs);
    if r.is_empty() {
        ".".into()
    } else {
        r
    }
}

/// Node's `path.relative` for absolute paths.
fn relative(from: &Path, to: &Path) -> String {
    let f: Vec<Component> = from.components().collect();
    let t: Vec<Component> = to.components().collect();
    let common = f.iter().zip(&t).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec!["..".into(); f.len() - common];
    parts.extend(t[common..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

// ---------------------------------------------------------------- paths

/// The forms a directory's path can take in output (as given, and its real path: /var vs /private/var on macOS),
/// longest first.
pub fn path_forms(dir: &Path) -> Vec<String> {
    let mut forms: Vec<String> = vec![dir.to_string_lossy().into_owned()];
    if let Ok(real) = dir.canonicalize() {
        forms.push(real.to_string_lossy().into_owned());
    }
    for f in forms.clone() {
        if let Some(rest) = f.strip_prefix("/private/") {
            forms.push(format!("/{rest}"));
        }
    }
    forms.sort();
    forms.dedup();
    forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
    forms
}

/// Replace every form of `dir` in `text` by `token`.
pub fn replace_paths(text: &str, dir: &Path, token: &str) -> String {
    let mut out = text.to_string();
    for f in path_forms(dir) {
        out = out.replace(&f, token);
    }
    out
}

// ---------------------------------------------------------------- normalization for comparison

struct Patterns {
    iso: Regex,
    clock: Regex,
    epoch: Regex,
    dur: Regex,
    just_now: Regex,
    key: Regex,
    time_key: Regex,
    rev_key: Regex,
    size_key: Regex,
    version_key: Regex,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| {
        let r = |s: &str| Regex::new(s).expect("regex");
        // JavaScript's \b and \d are ASCII.
        Patterns {
            iso: r(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?Z?"),
            clock: r(r"(?-u:\b)[0-9]{2}:[0-9]{2}:[0-9]{2}(?-u:\b)"),
            epoch: r(r"(?-u:\b)[0-9]{12,14}(?-u:\b)"),
            dur: r(r"(?-u:\b)[0-9]+(\.[0-9]+)?\s?(ms|s|m|h|min)(?-u:\b)( ago)?"),
            just_now: r(r"(?-u:\b)just now(?-u:\b)"),
            // mascc's state directory is named after a hash of the repository's path, which differs in a replay.
            key: r(r#"(repos/)[^/\s"']*-[0-9a-f]{12}(?-u:\b)"#),
            // JSON keys whose values are times or durations (they differ between runs).
            time_key: r(r"(^|_)(at|ts|ms|time|age|ago)$|^ts_|[a-z](Ms|At|Ts)$|^duration|^elapsed|^when$"),
            // JSON keys whose values are store revisions: how many store transactions ran depends on timing.
            rev_key: r(r"^(revision|asOf)$|(^|_)rev(_|$)"),
            // JSON keys whose values are storage sizes.
            size_key: r(r"^(size|bytes)$|_bytes$"),
            // JSON keys whose values are the build's format versions: the store's schema (`status --json`'s
            // `db.schema_version`) and the host log's format. A trace records what a build answered, not which schema
            // it wrote: a schema bump changes no answer, and must not break every trace that ran `status --json`
            // (claude-warn-sync-land broke at 17 and at 18). What a schema or format means is tested where it is
            // (conformance store.rs, log_format.rs).
            version_key: r(r"^(schema_version|schemaVersion|store_schema|log_format|logFormat)$"),
        }
    })
}

/// Text with times, durations and the state directory's key normalized.
pub fn normalize_text(text: &str) -> String {
    let p = patterns();
    let t = p.iso.replace_all(text, "<iso>");
    let t = p.clock.replace_all(&t, "<clock>");
    let t = p.epoch.replace_all(&t, "<epoch>");
    let t = p.dur.replace_all(&t, "<dur>");
    let t = p.just_now.replace_all(&t, "<dur>");
    p.key.replace_all(&t, "${1}<key>").into_owned()
}

/// A JSON value with times normalized (by key) and text normalized.
pub fn normalize_json(v: &Value) -> Value {
    let p = patterns();
    match v {
        Value::String(s) => Value::String(normalize_text(s)),
        // An epoch time in ms (2001 to 5138), whatever its key.
        Value::Number(n) if n.as_f64().is_some_and(|f| f > 1e12 && f < 1e14) => Value::String("<t>".into()),
        Value::Array(a) => Value::Array(a.iter().map(normalize_json).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| {
                    let scalar = matches!(x, Value::Number(_) | Value::String(_) | Value::Null);
                    let v = if scalar && p.time_key.is_match(k) {
                        if x.is_null() {
                            Value::Null
                        } else {
                            Value::String("<t>".into())
                        }
                    } else if scalar && p.rev_key.is_match(k) {
                        if x.is_null() {
                            Value::Null
                        } else {
                            Value::String("<rev>".into())
                        }
                    } else if scalar && p.size_key.is_match(k) {
                        Value::String("<size>".into())
                    } else if scalar && p.version_key.is_match(k) {
                        if x.is_null() {
                            Value::Null
                        } else {
                            Value::String("<version>".into())
                        }
                    } else {
                        normalize_json(x)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// An output (stdout), normalized: JSON by structure, else as text (a JSON string).
pub fn normalize_output(text: &str) -> Value {
    let t = text.trim();
    if t.starts_with('{') || t.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            return normalize_json(&v);
        }
    }
    Value::String(normalize_text(text))
}

// ---------------------------------------------------------------- states in the file

/// Drop the states a reader can rebuild (before = the previous after, after = before), to keep trace files small.
pub fn compact_states(events: &[TraceEvent]) -> Vec<TraceEvent> {
    let mut prev: Option<GitState> = None;
    events
        .iter()
        .map(|e| {
            let mut out = e.clone();
            if e.before == prev {
                out.before = None;
            }
            if e.after == e.before {
                out.after = None;
            }
            prev = e.after.clone();
            out
        })
        .collect()
}

/// The inverse of [`compact_states`]: every event with both states.
pub fn expand_states(events: Vec<TraceEvent>) -> Vec<TraceEvent> {
    let mut prev = GitState::default();
    events
        .into_iter()
        .map(|mut e| {
            let before = e.before.take().unwrap_or_else(|| prev.clone());
            let after = e.after.take().unwrap_or_else(|| before.clone());
            prev = after.clone();
            e.before = Some(before);
            e.after = Some(after);
            e
        })
        .collect()
}
