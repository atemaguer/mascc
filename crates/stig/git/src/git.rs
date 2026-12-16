//! Thin wrappers around the git CLI.
//!
//! The hook's hot path never uses this module: it must not spawn processes (see [`crate::gitinfo`]).

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fmt;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::ranges::Range;

/// A git command that failed: its message (`git <args>: <stderr>`), its arguments and its exit code (None when git
/// could not be started or was killed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitError {
    pub message: String,
    pub args: Vec<String>,
    pub code: Option<i32>,
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GitError {}

impl GitError {
    fn new(args: &[String], stderr: &str, code: Option<i32>) -> GitError {
        let err = stderr.trim();
        GitError {
            message: format!("git {}: {}", args.join(" "), if err.is_empty() { "failed" } else { err }),
            args: args.to_vec(),
            code,
        }
    }
}

fn to_strings<S: AsRef<str>>(args: &[S]) -> Vec<String> {
    args.iter().map(|a| a.as_ref().to_string()).collect()
}

/// Remove one trailing newline, as the TypeScript build does with git's output.
fn chomp(mut s: String) -> String {
    if s.ends_with('\n') {
        s.pop();
    }
    s
}

// ---------------------------------------------------------------- the memo

// Memo of read-only queries about fixed commits and blobs, whose answer can't change: an analysis (`mascc history`,
// `check`, `land`) asks the same ones many times over, and each costs a git process.
const MEMO_MAX: usize = 4096;

#[derive(Default)]
struct Memo {
    map: HashMap<String, Result<String, GitError>>,
    order: VecDeque<String>,
}

fn memo() -> &'static Mutex<Memo> {
    static MEMO: OnceLock<Mutex<Memo>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(Memo::default()))
}

const PURE: [&str; 8] = ["show", "diff", "merge-base", "rev-list", "rev-parse", "cat-file", "log", "ls-tree"];

fn oid_rev_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // An object id, optionally with parent/ancestor steps, ^{commit}, or :path.
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{40}(?:[0-9a-f]{24})?(?:\^\d?|~\d+|\^\{commit\})*(?::.*)?$").unwrap())
}

fn is_oid_rev(a: &str) -> bool {
    if oid_rev_re().is_match(a) {
        return true;
    }
    if a.contains(':') {
        return false;
    }
    static RANGE: OnceLock<Regex> = OnceLock::new();
    let range = RANGE.get_or_init(|| Regex::new(r"^([^.]+)\.\.\.?([^.]+)$").unwrap());
    if !range.is_match(a) {
        return false;
    }
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    let split = SPLIT.get_or_init(|| Regex::new(r"\.\.\.?").unwrap());
    split.split(a).all(|x| oid_rev_re().is_match(x))
}

/// Whether a git command's answer is fixed: a read-only query whose revisions are all object ids.
pub fn is_fixed<S: AsRef<str>>(args: &[S]) -> bool {
    let Some(cmd) = args.first().map(|a| a.as_ref()) else { return false };
    if !PURE.contains(&cmd) {
        return false;
    }
    static VOLATILE: OnceLock<Regex> = OnceLock::new();
    let volatile = VOLATILE
        .get_or_init(|| Regex::new(r"relative|--all|--branches|--tags|--remotes|--glob|--stdin|--reflog|--no-index|--not|%[ac]r").unwrap());
    static OBJ_TYPE: OnceLock<Regex> = OnceLock::new();
    let obj_type = OBJ_TYPE.get_or_init(|| Regex::new(r"^(blob|commit|tree)$").unwrap());
    let mut revs = 0;
    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_ref();
        if a == "--" {
            break; // paths
        }
        if a.starts_with('-') {
            if volatile.is_match(a) {
                return false;
            }
            if a == "-n" {
                i += 1;
            }
            i += 1;
            continue;
        }
        if cmd == "cat-file" && i == 1 && obj_type.is_match(a) {
            i += 1;
            continue;
        }
        if !is_oid_rev(a) {
            return false;
        }
        revs += 1;
        i += 1;
    }
    // `git diff <rev>` compares with the workspace; every other command here needs one revision.
    revs >= if cmd == "diff" { 2 } else { 1 }
}

/// Forget every memoised answer (tests; a long-running process after a `gc --prune` would not need it either, since
/// only answers about existing objects are kept).
pub fn clear_memo() {
    let mut m = memo().lock().unwrap_or_else(|e| e.into_inner());
    m.map.clear();
    m.order.clear();
}

// ---------------------------------------------------------------- running git

/// Run git in `cwd` and return stdout (one trailing newline trimmed, decoded as UTF-8 with replacement).
/// Errors with [`GitError`] on a non-zero exit. Answers about fixed objects are memoised ([`is_fixed`]).
pub fn git<S: AsRef<str>>(cwd: impl AsRef<Path>, args: &[S]) -> Result<String, GitError> {
    let cwd = cwd.as_ref();
    let args = to_strings(args);
    let key = if is_fixed(&args) { Some(format!("{}\0{}{}", cwd.display(), args.join("\0"), view_tag())) } else { None };
    if let Some(k) = &key {
        let m = memo().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = m.map.get(k) {
            return hit.clone();
        }
    }
    let out = run_plain(cwd, &args);
    if let Some(k) = key {
        // A missing object can appear later, so only answers are kept, and "not an ancestor" (exit 1, both commits exist).
        let keep = match &out {
            Ok(_) => true,
            Err(e) => e.code == Some(1) && args[0] == "merge-base" && args.iter().any(|a| a == "--is-ancestor"),
        };
        if keep {
            let mut m = memo().lock().unwrap_or_else(|e| e.into_inner());
            if m.map.len() >= MEMO_MAX {
                if let Some(old) = m.order.pop_front() {
                    m.map.remove(&old);
                }
            }
            if m.map.insert(k.clone(), out.clone()).is_none() {
                m.order.push_back(k);
            }
        }
    }
    out
}

/// Git subcommands that can run the repository's hooks (post-checkout, post-commit, post-merge, post-rewrite,
/// pre-push, reference-transaction aside: no mascc hook is one), and that can start git's automatic maintenance.
const HOOKING: &[&str] = &["checkout", "switch", "commit", "merge", "worktree", "rebase", "am", "cherry-pick", "revert", "pull", "push", "clone", "gc", "stash", "reset", "restore", "fetch"];

/// The subcommand of a git command line: after git's own options (`-c k=v`, `-C dir` and the like).
fn subcommand<S: AsRef<str>>(args: &[S]) -> Option<(usize, &str)> {
    let mut i = 0;
    while let Some(a) = args.get(i).map(|a| a.as_ref()) {
        match a {
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" => i += 2,
            _ if a.starts_with('-') => i += 1,
            _ => return Some((i, a)),
        }
    }
    None
}

/// mascc's own git work never runs the repository's hooks: a landing's candidate checkouts and commits fired
/// `post-checkout` (`mascc worktree adopt` on the candidate) and `post-commit`/`post-merge` (`mascc check --all`, one
/// per candidate commit). Nor does it start git's automatic maintenance (`gc --auto`, `maintenance run --auto`), which
/// packs refs in the background: it locks every loose ref of the repository, an agent's branch among them, while that
/// agent may be committing or merging in its workspace. The arguments that turn both off for `args`, put before the
/// subcommand. (The one hook a landing means to run, the moved target checkout's post-merge, it runs itself.)
pub fn hooks_off<S: AsRef<str>>(args: &[S]) -> &'static [&'static str] {
    match subcommand(args) {
        Some((_, c)) if HOOKING.contains(&c) => &["-c", "core.hooksPath=/dev/null", "-c", "gc.auto=0", "-c", "maintenance.auto=false"],
        _ => &[],
    }
}

/// Whether `args` is a porcelain `git diff` that compares with the working tree (no `--cached`, fewer than two
/// revisions). git refreshes the index after such a diff and writes it back, holding the workspace's `index.lock` while
/// it does, whatever `GIT_OPTIONAL_LOCKS` says (git 2.50): an agent's `git merge` or `git commit` there meanwhile fails
/// ("Unable to create '…/index.lock': File exists"). [`run_git`] runs it on a copy of the index instead.
pub fn refreshes_index<S: AsRef<str>>(args: &[S]) -> bool {
    let Some((at, "diff")) = subcommand(args) else { return false };
    let mut revs = 0;
    for a in args[at + 1..].iter().map(|a| a.as_ref()) {
        match a {
            "--" => break,
            "--cached" | "--staged" | "--no-index" => return false,
            _ if a.starts_with('-') => {}
            _ if a.contains("..") => revs += 2,
            _ => revs += 1,
        }
    }
    revs < 2
}

/// A scratch copy of the index of the workspace at `cwd`, for a command that would refresh the real one
/// ([`refreshes_index`]): in a temporary directory removed when it is dropped. None when the workspace has no index
/// (nothing to copy: then git has none to write back either) or it can't be copied.
fn scratch_index(cwd: &Path) -> Option<(tempfile::TempDir, std::path::PathBuf)> {
    let repo = crate::gitinfo::find_repo(cwd)?;
    let real = repo.git_dir.join("index");
    if !real.is_file() {
        return None;
    }
    let dir = tempfile::Builder::new().prefix("mascc-index-").tempdir().ok()?;
    let copy = dir.path().join("index");
    copy_index_keeping_time(&real, &copy).ok()?;
    Some((dir, copy))
}

/// In a directory whose git is a private git dir of mascc's (an attached workspace: `crate::gitinfo::overlay_of`), git
/// runs with that git dir and the directory as its work tree: never with the directory's own `.git`, which belongs to the
/// program that manages it.
pub fn in_overlay(cmd: &mut Command, cwd: &Path) {
    if let Some(o) = crate::gitinfo::overlay_of(cwd) {
        cmd.env("GIT_DIR", &o.git_dir).env("GIT_WORK_TREE", &o.workspace_root);
    }
}

/// The object database of a shared store (`$MASCC_STORE/objects.git/objects`), when `$MASCC_STORE` is set and it
/// exists (spec/distributed.md "A store shared by several repositories").
pub fn store_objects() -> Option<std::path::PathBuf> {
    let o = mascc_stig_core::home::shared_store()?.join("objects.git").join("objects");
    o.is_dir().then_some(o)
}

/// Where git writes the objects of the repository whose common dir is `common_dir` when mascc runs it: the shared
/// store's object database under `$MASCC_STORE` ([`store_objects`]), else the repository's own.
pub fn object_dir(common_dir: &Path) -> std::path::PathBuf {
    store_objects().unwrap_or_else(|| common_dir.join("objects"))
}

/// Under `$MASCC_STORE`, mascc writes nothing into a repository: git runs with the store's object database as its own
/// (every object mascc makes goes there) and the repository's as an alternate (read only).
fn in_store(cmd: &mut Command, cwd: &Path) {
    let Some(objects) = store_objects() else { return };
    let Some(r) = crate::gitinfo::find_repo(cwd) else { return };
    let own = r.common_dir.join("objects");
    if std::fs::canonicalize(&own).ok() == std::fs::canonicalize(&objects).ok() {
        return;
    }
    cmd.env("GIT_OBJECT_DIRECTORY", &objects).env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &own);
}

// ---------------------------------------------------------------- a view with the store's objects and haves

/// What git reads besides the repository's own, for the length of [`with_view`]: object directories read as
/// alternates (never written: git writes where it always does), and branch tips that stand for the repository's
/// (`refs/heads/<name>` as [`rev_parse`] answers it). A landing a host made on the remote is judged so: its commit and
/// the remote's branch are in the store's object database and its haves, never in the repository (spec/distributed.md
/// "A landing whose commit is not here").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    /// Object directories (`…/objects`) read as alternates.
    pub objects: Vec<std::path::PathBuf>,
    /// Branch name → the commit `refs/heads/<name>` stands for.
    pub heads: Vec<(String, String)>,
}

impl View {
    fn tag(&self) -> String {
        let mut t = String::new();
        for o in &self.objects {
            t.push_str(&format!("\0o:{}", o.display()));
        }
        for (b, c) in &self.heads {
            t.push_str(&format!("\0h:{b}={c}"));
        }
        t
    }
}

thread_local! {
    static VIEW: std::cell::RefCell<Option<View>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` with git reading through `view` on this thread (the view before is back afterwards).
pub fn with_view<T>(view: View, f: impl FnOnce() -> T) -> T {
    struct Back(Option<View>);
    impl Drop for Back {
        fn drop(&mut self) {
            let v = self.0.take();
            VIEW.with(|c| *c.borrow_mut() = v);
        }
    }
    let before = VIEW.with(|c| c.borrow_mut().replace(view));
    let _back = Back(before);
    f()
}

/// The view's key for answers kept per view (the memo, the batch processes): empty without one.
pub(crate) fn view_tag() -> String {
    VIEW.with(|c| c.borrow().as_ref().map(View::tag).unwrap_or_default())
}

/// The commit the view has `refs/heads/<branch>` stand for.
fn view_head(rev: &str) -> Option<String> {
    let b = rev.strip_prefix("refs/heads/")?;
    VIEW.with(|c| c.borrow().as_ref().and_then(|v| v.heads.iter().find(|(n, _)| n == b).map(|(_, c)| c.clone())))
}

/// The view's object directories, as alternates after any `cmd` (or this process) has already.
pub(crate) fn in_view(cmd: &mut Command) {
    let dirs: Vec<std::path::PathBuf> = VIEW.with(|c| c.borrow().as_ref().map(|v| v.objects.clone()).unwrap_or_default());
    let dirs: Vec<_> = dirs.into_iter().filter(|d| d.is_dir()).collect();
    if dirs.is_empty() {
        return;
    }
    let key = OsStr::new("GIT_ALTERNATE_OBJECT_DIRECTORIES");
    let before = cmd.get_envs().find(|(k, _)| *k == key).and_then(|(_, v)| v.map(|v| v.to_os_string())).or_else(|| std::env::var_os(key));
    let mut all: Vec<std::path::PathBuf> = before.map(|b| std::env::split_paths(&b).collect()).unwrap_or_default();
    all.extend(dirs);
    if let Ok(joined) = std::env::join_paths(all) {
        cmd.env(key, joined);
    }
}

/// The git command mascc runs for `args` in `cwd`, with `env`. mascc's git may run in a workspace while its agent runs
/// git there (a hook's background check reads every workspace), so it takes none of the locks that agent's git needs:
/// - no optional locks (`GIT_OPTIONAL_LOCKS=0`): `git status` does not write its refreshed index back;
/// - a diff with the working tree runs on a copy of the index ([`refreshes_index`]), unless `env` names an index;
/// - no hooks and no automatic maintenance ([`hooks_off`]).
///
/// The guard returned keeps the copy until the command is over.
fn run_git<S: AsRef<str>>(cwd: &Path, args: &[S], env: &[(&str, &OsStr)]) -> (Command, Option<tempfile::TempDir>) {
    let mut cmd = Command::new(crate::version::program());
    cmd.args(hooks_off(args)).args(args.iter().map(|a| a.as_ref())).current_dir(cwd).stdin(Stdio::null()).env("GIT_OPTIONAL_LOCKS", "0");
    in_overlay(&mut cmd, cwd);
    in_store(&mut cmd, cwd);
    in_view(&mut cmd);
    let mut guard = None;
    let named = env.iter().any(|(k, _)| *k == "GIT_INDEX_FILE") || std::env::var_os("GIT_INDEX_FILE").is_some();
    if !named && refreshes_index(args) {
        if let Some((dir, copy)) = scratch_index(cwd) {
            cmd.env("GIT_INDEX_FILE", copy);
            guard = Some(dir);
        }
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    (cmd, guard)
}

fn run_plain(cwd: &Path, args: &[String]) -> Result<String, GitError> {
    let (mut cmd, _index) = run_git(cwd, args, &[]);
    match cmd.output() {
        Ok(o) if o.status.success() => Ok(chomp(String::from_utf8_lossy(&o.stdout).into_owned())),
        Ok(o) => Err(GitError::new(args, &String::from_utf8_lossy(&o.stderr), o.status.code())),
        Err(e) => Err(GitError::new(args, &e.to_string(), None)),
    }
}

/// The files of a workspace that differ from HEAD (staged, unstaged, untracked; not ignored), relative to its root, as
/// `git status` lists them. None when git fails.
pub fn dirty_paths(root: impl AsRef<Path>) -> Option<Vec<String>> {
    let out = git_bytes(root, &["status", "--porcelain=v1", "-z", "--untracked-files=all", "--no-renames"], &[]).ok()?;
    Some(out.split(|b| *b == 0).filter(|e| e.len() > 3).map(|e| String::from_utf8_lossy(&e[3..]).into_owned()).collect())
}

/// The exact bytes of `path` at `commit`, or None if it isn't there.
pub fn blob_bytes(cwd: impl AsRef<Path>, commit: &str, path: &str) -> Option<Vec<u8>> {
    git_bytes(cwd, &["cat-file", "blob", &format!("{commit}:{path}")], &[]).ok()
}

/// Like [`git`] but `None` instead of an error.
pub fn git_maybe<S: AsRef<str>>(cwd: impl AsRef<Path>, args: &[S]) -> Option<String> {
    git(cwd, args).ok()
}

/// mascc's own identity, as `-c` options before a git command.
pub const MASCC_IDENTITY: [&str; 4] = ["-c", "user.name=mascc", "-c", "user.email=mascc@localhost"];

/// The `-c` options a commit mascc makes in `cwd` (a checkpoint, a landing's merge) needs: none when the user has an
/// identity git commits with (an email set, not guessed from the host, and a name), else [`MASCC_IDENTITY`]. Without
/// it, git refuses the commit ("Committer identity unknown", "empty ident name"): an email in the config with no name
/// and no full name in the account (a CI runner's user) is enough for that.
pub fn commit_identity(cwd: impl AsRef<Path>) -> &'static [&'static str] {
    if git_maybe(cwd, &["-c", "user.useConfigOnly=true", "var", "GIT_COMMITTER_IDENT"]).is_some() {
        &[]
    } else {
        &MASCC_IDENTITY
    }
}

/// Run git and return stdout's raw bytes (no trimming, no memo): file contents.
pub fn git_bytes<S: AsRef<str>>(cwd: impl AsRef<Path>, args: &[S], env: &[(&str, &OsStr)]) -> Result<Vec<u8>, GitError> {
    let args = to_strings(args);
    let (mut cmd, _index) = run_git(cwd.as_ref(), &args, env);
    match cmd.output() {
        Ok(o) if o.status.success() => Ok(o.stdout),
        Ok(o) => Err(GitError::new(&args, &String::from_utf8_lossy(&o.stderr), o.status.code())),
        Err(e) => Err(GitError::new(&args, &e.to_string(), None)),
    }
}

/// What [`run`] returns: the exit code (-1 if killed), stdout (one trailing newline trimmed) and stderr (trimmed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    pub code: i32,
    pub out: String,
    pub err: String,
}

/// Options for [`run`].
#[derive(Debug, Clone, Default)]
pub struct RunOpts<'a> {
    /// Extra environment (e.g. `GIT_INDEX_FILE` for a scratch index).
    pub env: Vec<(&'a str, &'a OsStr)>,
    /// Killed after this long: then [`RunError::Timeout`].
    pub timeout: Option<Duration>,
    /// Written to stdin (else stdin is empty).
    pub input: Option<&'a [u8]>,
}

/// Why [`run`] produced no exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// The command ran past its timeout and was killed.
    Timeout,
    /// git could not be started.
    Spawn(String),
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunError::Timeout => f.write_str("time budget"),
            RunError::Spawn(e) => write!(f, "cannot run git: {e}"),
        }
    }
}

impl std::error::Error for RunError {}

/// Run git with an exit code instead of an error (src/refresh.ts's `run`): for steps whose non-zero exit is an answer
/// (`merge-tree` exits 1 on conflicts). `GIT_TERMINAL_PROMPT=0` always.
pub fn run<S: AsRef<str>>(cwd: impl AsRef<Path>, args: &[S], o: &RunOpts<'_>) -> Result<RunOutput, RunError> {
    let (mut cmd, _index) = run_git(cwd.as_ref(), args, &o.env);
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .stdin(if o.input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| RunError::Spawn(e.to_string()))?;
    if let Some(input) = o.input {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let data = input.to_vec();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&data);
        });
    }
    let mut so = child.stdout.take().expect("piped stdout");
    let mut se = child.stderr.take().expect("piped stderr");
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b);
        b
    });
    let status = match o.timeout {
        None => child.wait().map_err(|e| RunError::Spawn(e.to_string()))?,
        Some(t) => {
            let deadline = Instant::now() + t.max(Duration::from_millis(1));
            loop {
                if let Some(s) = child.try_wait().map_err(|e| RunError::Spawn(e.to_string()))? {
                    break s;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = t_out.join();
                    let _ = t_err.join();
                    return Err(RunError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    };
    let out = t_out.join().unwrap_or_default();
    let err = t_err.join().unwrap_or_default();
    Ok(RunOutput {
        code: status.code().unwrap_or(-1),
        out: chomp(String::from_utf8_lossy(&out).into_owned()),
        err: String::from_utf8_lossy(&err).trim().to_string(),
    })
}

// ---------------------------------------------------------------- queries

/// The commit `rev` names, or None.
pub fn rev_parse(cwd: impl AsRef<Path>, rev: &str) -> Option<String> {
    if let Some(c) = view_head(rev) {
        return Some(c);
    }
    git_maybe(cwd, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")])
}

pub fn merge_base(cwd: impl AsRef<Path>, a: &str, b: &str) -> Option<String> {
    git_maybe(cwd, &["merge-base", a, b])
}

pub fn is_ancestor(cwd: impl AsRef<Path>, ancestor: &str, descendant: &str) -> bool {
    git(cwd, &["merge-base", "--is-ancestor", ancestor, descendant]).is_ok()
}

pub(crate) fn lines(out: Option<String>) -> Vec<String> {
    out.map(|o| o.split('\n').filter(|l| !l.is_empty()).map(str::to_string).collect()).unwrap_or_default()
}

/// Commits reachable from `to` but not from `from`, oldest first.
pub fn commits_between(cwd: impl AsRef<Path>, from: &str, to: &str) -> Vec<String> {
    lines(git_maybe(cwd, &["rev-list", "--reverse", &format!("{from}..{to}")]))
}

/// Blob oid of `path` at `commit`, or None if the path doesn't exist there.
pub fn blob_at(cwd: impl AsRef<Path>, commit: &str, path: &str) -> Option<String> {
    git_maybe(cwd, &["rev-parse", "--verify", "--quiet", &format!("{commit}:{path}")])
}

/// Files changed between two commits (renames reported as delete + add).
pub fn changed_files(cwd: impl AsRef<Path>, from: &str, to: &str) -> Vec<String> {
    lines(git_maybe(cwd, &["diff", "--no-renames", "--name-only", from, to]))
}

/// Sort as JavaScript's default `Array.prototype.sort` does: by UTF-16 code units.
pub fn sort_js(v: &mut [String]) {
    v.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
}

/// A hunk of `git diff -U0` (mascc-stig-core's, part of the workspace contract).
pub use mascc_stig_core::workspace::Hunk;

/// Parse `git diff -U0` output for a single file into hunks.
pub fn parse_hunks(diff: &str) -> Vec<Hunk> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?m)^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").unwrap());
    let num = |m: Option<regex::Match<'_>>, dflt: i64| m.map(|m| m.as_str().parse::<i64>().unwrap_or(0)).unwrap_or(dflt);
    re.captures_iter(diff)
        .map(|c| {
            let (os, ol) = (num(c.get(1), 0), num(c.get(2), 1));
            let (ns, nl) = (num(c.get(3), 0), num(c.get(4), 1));
            // With -U0, a zero-length side's start is the line *before* the change; normalise to "before line start+1".
            Hunk {
                old: if ol == 0 { (os + 1, os) } else { (os, os + ol - 1) },
                new: if nl == 0 { (ns + 1, ns) } else { (ns, ns + nl - 1) },
            }
        })
        .collect()
}

/// Hunks of `path` between two commits (old = from, new = to).
pub fn diff_hunks(cwd: impl AsRef<Path>, from: &str, to: &str, path: &str) -> Vec<Hunk> {
    parse_hunks(&git_maybe(cwd, &["diff", "--no-renames", "-U0", from, to, "--", path]).unwrap_or_default())
}

/// Every file's hunks in one diff (`git diff --no-renames -U0 <revs>` run in `cwd`). None when git fails or a path is
/// quoted (an unusual name): then each file is asked on its own.
pub fn whole_diff(cwd: impl AsRef<Path>, revs: &[&str]) -> Option<HashMap<String, Vec<Hunk>>> {
    let mut args = vec!["-c", "core.quotePath=false", "diff", "--no-renames", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "-U0"];
    args.extend_from_slice(revs);
    split_diff(&git_maybe(cwd, &args)?)
}

/// Split a whole `git diff -U0` into each file's hunks, by its `---`/`+++` lines. None when a path is quoted (an
/// unusual name): then each file is asked on its own.
pub fn split_diff(diff: &str) -> Option<HashMap<String, Vec<Hunk>>> {
    let mut out: HashMap<String, Vec<Hunk>> = HashMap::new();
    for block in diff.split("\ndiff --git ").map(|b| b.strip_prefix("diff --git ").unwrap_or(b)) {
        let mut old: Option<&str> = None;
        let mut new: Option<&str> = None;
        let mut body_at = None;
        let mut pos = 0;
        for line in block.split_inclusive('\n') {
            let l = line.trim_end_matches('\n');
            if l.starts_with("@@") {
                body_at = Some(pos);
                break;
            }
            // A name with a space ends in a tab, as GNU diff writes it.
            if let Some(p) = l.strip_prefix("--- ") {
                old = Some(p.strip_suffix('\t').unwrap_or(p));
            } else if let Some(p) = l.strip_prefix("+++ ") {
                new = Some(p.strip_suffix('\t').unwrap_or(p));
            }
            pos += line.len();
        }
        let Some(at) = body_at else { continue }; // no hunks: binary, a mode change, an empty file
        let path = match (old, new) {
            (_, Some(n)) if n != "/dev/null" => n,
            (Some(o), _) => o,
            _ => return None,
        };
        if path.starts_with('"') {
            return None;
        }
        let path = path.strip_prefix("a/").or_else(|| path.strip_prefix("b/")).unwrap_or(path);
        out.entry(path.to_string()).or_default().extend(parse_hunks(&block[at..]));
    }
    Some(out)
}

const ANALYSIS_COMMIT_ENV: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "mascc"),
    ("GIT_AUTHOR_EMAIL", "mascc@localhost"),
    ("GIT_COMMITTER_NAME", "mascc"),
    ("GIT_COMMITTER_EMAIL", "mascc@localhost"),
    ("GIT_AUTHOR_DATE", "1700000000 +0000"),
    ("GIT_COMMITTER_DATE", "1700000000 +0000"),
];

/// `git commit-tree` for an analysis: a commit no ref points to (src/workspace-files.ts analysisCommit). None when git
/// fails.
pub fn analysis_commit(cwd: &str, tree: &str, parents: &[&str], message: &str) -> Option<String> {
    let mut args: Vec<&str> = vec!["commit-tree", tree];
    for p in parents {
        args.push("-p");
        args.push(p);
    }
    args.push("-m");
    args.push(message);
    let env: Vec<(&str, &OsStr)> = ANALYSIS_COMMIT_ENV.iter().map(|(k, v)| (*k, OsStr::new(*v))).collect();
    let out = git_bytes(cwd, &args, &env).ok()?;
    let s = String::from_utf8_lossy(&out).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Hunks between two blobs by oid (both must exist in the object store).
pub fn blob_hunks(cwd: impl AsRef<Path>, from_blob: &str, to_blob: &str) -> Option<Vec<Hunk>> {
    git_maybe(cwd, &["diff", "-U0", from_blob, to_blob]).map(|o| parse_hunks(&o))
}

/// Whether an object exists in the repository's object store.
pub fn has_object(cwd: impl AsRef<Path>, oid: &str) -> bool {
    git_maybe(cwd, &["cat-file", "-e", oid]).is_some()
}

/// Does range `r` (inclusive) intersect hunk side `h`? Zero-length sides ((p, p-1), an insertion point before line p)
/// intersect a range that contains line p-1 or p, i.e. an insertion inside or at the edge of what was read counts as
/// touching it.
pub fn touches(r: Range, h: Range) -> bool {
    if h.1 < h.0 {
        return r.0 <= h.0 && h.1 <= r.1;
    }
    r.0 <= h.1 && h.0 <= r.1
}

/// Default target branch: an explicit value, else the repository's default branch: the remote's
/// (`refs/remotes/origin/HEAD`, when this repository has a branch of that name), else `main`, else `master`. Never the
/// branch a checkout has checked out.
pub fn default_target(cwd: impl AsRef<Path>, explicit: Option<&str>) -> Option<String> {
    if let Some(e) = explicit.filter(|e| !e.is_empty()) {
        return Some(e.to_string());
    }
    let cwd = cwd.as_ref();
    // Read from the files (the hook asks at every tool call), unless the refs are in a reftable.
    let repo = crate::gitinfo::find_repo(cwd).filter(|r| !r.common_dir.join("reftable").exists());
    let has = |b: &str| match &repo {
        Some(r) => crate::gitinfo::read_ref(r, &format!("refs/heads/{b}")).is_some(),
        None => rev_parse(cwd, &format!("refs/heads/{b}")).is_some(),
    };
    if let Some(b) = remote_default_branch(cwd, "origin").filter(|b| has(b)) {
        return Some(b);
    }
    ["main", "master"].iter().find(|b| has(b)).map(|b| b.to_string())
}

/// The remote's default branch as this repository last saw it: the branch `refs/remotes/<remote>/HEAD` points to
/// (`git clone` sets it; `git remote set-head <remote> --auto` refreshes it). Read from its file (no git process) unless
/// the repository keeps its refs in a reftable.
pub fn remote_default_branch(cwd: impl AsRef<Path>, remote: &str) -> Option<String> {
    let cwd = cwd.as_ref();
    let name = format!("refs/remotes/{remote}/HEAD");
    let full = match crate::gitinfo::find_repo(cwd) {
        Some(r) if !r.common_dir.join("reftable").exists() => {
            let text = std::fs::read_to_string(r.common_dir.join(&name)).ok()?;
            text.trim().strip_prefix("ref:")?.trim().to_string()
        }
        _ => git_maybe(cwd, &["symbolic-ref", "-q", &name])?,
    };
    let b = full.strip_prefix(&format!("refs/remotes/{remote}/"))?;
    (!b.is_empty() && b != "HEAD").then(|| b.to_string())
}

/// Copy a git index to `dest` keeping the index's own access and modification times (src/refresh.ts).
///
/// git trusts a cached index entry only if the file is older than the index ("racily clean" otherwise). A copy made
/// now would make a same-size edit from the same second look unchanged to commands run on the copy (`git add -A` with
/// `GIT_INDEX_FILE`), and a sync would then overwrite the edit. So a scratch index keeps the index's time.
pub fn copy_index_keeping_time(index: impl AsRef<Path>, dest: impl AsRef<Path>) -> std::io::Result<()> {
    let index = index.as_ref();
    std::fs::copy(index, dest.as_ref())?;
    let meta = std::fs::metadata(index)?;
    let times = std::fs::FileTimes::new().set_accessed(meta.accessed()?).set_modified(meta.modified()?);
    std::fs::OpenOptions::new().write(true).open(dest.as_ref())?.set_times(times)
}

#[cfg(test)]
mod tests {
    #[test]
    fn mascc_git_runs_no_hooks() {
        use super::hooks_off;
        let off: &[&str] = &["-c", "core.hooksPath=/dev/null", "-c", "gc.auto=0", "-c", "maintenance.auto=false"];
        for args in [&["worktree", "add", "-q", "--detach", "d", "c"][..], &["commit", "-q", "-m", "x"], &["-c", "user.name=mascc", "-c", "user.email=m@l", "merge", "-q", "x"], &["-C", "d", "checkout", "x"]] {
            assert_eq!(hooks_off(args), off, "{args:?}");
        }
        for args in [&["config", "--get", "core.hooksPath"][..], &["rev-parse", "--git-path", "hooks/post-merge"], &["cat-file", "-p", "x"], &[]] {
            assert!(hooks_off(args).is_empty(), "{args:?}");
        }
    }

    #[test]
    fn splits_per_file() {
        use super::*;
        let d = "diff --git a/x.py b/x.py\nindex 1..2 100644\n--- a/x.py\n+++ b/x.py\n@@ -1 +1,2 @@\n-a\n+b\n+c\n@@ -5,0 +7 @@\n+d\ndiff --git a/gone.py b/gone.py\ndeleted file mode 100644\n--- a/gone.py\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-x\n-y\ndiff --git a/bin b/bin\nBinary files a/bin and b/bin differ\n";
        let m = split_diff(d).unwrap();
        assert_eq!(m["x.py"], vec![Hunk { old: (1, 1), new: (1, 2) }, Hunk { old: (6, 5), new: (7, 7) }]);
        assert_eq!(m["gone.py"], vec![Hunk { old: (1, 2), new: (1, 0) }]);
        assert!(!m.contains_key("bin"));
        let m = split_diff("diff --git a/my file.txt b/my file.txt\n--- a/my file.txt\t\n+++ b/my file.txt\t\n@@ -1 +1 @@\n-a\n+b\n").unwrap();
        assert_eq!(m["my file.txt"], vec![Hunk { old: (1, 1), new: (1, 1) }]);
        assert!(split_diff("diff --git \"a/t\\tb\" \"b/t\\tb\"\n--- \"a/t\\tb\"\n+++ \"b/t\\tb\"\n@@ -1 +1 @@\n-a\n+b\n").is_none());
    }

    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn is_fixed_read_only_queries_about_object_ids_only() {
        let yes: Vec<Vec<String>> = vec![
            vec!["show".into(), format!("{A}:src/app.py")],
            vec!["diff".into(), "--no-renames".into(), "-U0".into(), A.into(), B.into(), "--".into(), "f.py".into()],
            vec!["merge-base".into(), "--is-ancestor".into(), A.into(), B.into()],
            vec!["rev-list".into(), "--reverse".into(), format!("{A}..{B}")],
            vec!["rev-list".into(), "--parents".into(), "-n".into(), "1".into(), A.into()],
            vec!["rev-parse".into(), "--verify".into(), "--quiet".into(), format!("{A}^{{commit}}")],
            vec!["rev-parse".into(), format!("{A}^")],
            vec!["cat-file".into(), "blob".into(), A.into()],
            vec!["log".into(), "-1".into(), "--format=%s".into(), A.into()],
            vec!["diff".into(), "-U0".into(), A.into(), B.into()],
        ];
        for a in yes {
            assert!(is_fixed(&a), "{}", a.join(" "));
        }
        let no: Vec<Vec<String>> = vec![
            vec!["diff".into(), "--name-only".into(), A.into()],
            vec!["rev-parse".into(), "HEAD".into()],
            vec!["rev-parse".into(), "--verify".into(), "refs/heads/main^{commit}".into()],
            vec!["show".into(), ":2:f.py".into()],
            vec!["rev-list".into(), format!("{A}..main")],
            vec!["status".into(), "--porcelain".into()],
            vec!["reflog".into(), "show".into(), "refs/heads/a".into()],
            vec!["log".into(), "-1".into(), "--format=%cr".into(), A.into()],
            vec!["rev-list".into(), "--all".into()],
            vec!["merge-base".into(), A.into(), "main".into()],
            vec!["ls-files".into()],
        ];
        for a in no {
            assert!(!is_fixed(&a), "{}", a.join(" "));
        }
    }

    #[test]
    fn a_diff_with_the_working_tree_is_one_that_refreshes_the_index() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        for a in [&["diff", "--no-renames", "--name-only", A][..], &["-c", "core.quotePath=false", "diff", "-U0", A, "--", "f.py"], &["diff", "--name-only", "--diff-filter=U"], &["diff"]] {
            assert!(refreshes_index(&v(a)), "{a:?}");
        }
        let range = format!("{A}...{B}");
        for a in [&["diff", A, B][..], &["diff", "--cached", "--quiet"], &["diff", "--staged", A], &["diff", "--name-only", &range], &["status", "--porcelain"], &["diff-index", A], &["show", A]] {
            assert!(!refreshes_index(&v(a)), "{a:?}");
        }
    }

    #[test]
    fn a_view_reads_other_objects_and_branch_tips_and_writes_nothing() {
        use super::{git_maybe, rev_parse, with_view, View};
        let dir = tempfile::tempdir().unwrap();
        let (repo, other) = (dir.path().join("repo"), dir.path().join("other.git"));
        let g = |cwd: &Path, args: &[&str]| {
            let o = Command::new("git").args(args).current_dir(cwd).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        g(dir.path(), &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        g(&repo, &["add", "."]);
        g(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "one"]);
        let one = g(&repo, &["rev-parse", "HEAD"]);
        g(dir.path(), &["clone", "-q", "--bare", repo.to_str().unwrap(), other.to_str().unwrap()]);
        // A commit only `other` has, on top of the repository's main.
        let tree = g(&other, &["rev-parse", "HEAD^{tree}"]);
        let two = g(&other, &["-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", &tree, "-p", &one, "-m", "two"]);
        assert!(git_maybe(&repo, &["cat-file", "-e", &two]).is_none());
        let view = View { objects: vec![other.join("objects")], heads: vec![("main".into(), two.clone())] };
        with_view(view, || {
            assert_eq!(rev_parse(&repo, &format!("{two}^1")).as_deref(), Some(one.as_str()), "its objects are read");
            assert_eq!(rev_parse(&repo, "refs/heads/main").as_deref(), Some(two.as_str()), "its tip stands for the branch");
            assert!(git_maybe(&repo, &["merge-base", "--is-ancestor", &one, &two]).is_some());
        });
        assert_eq!(rev_parse(&repo, "refs/heads/main").as_deref(), Some(one.as_str()), "the view ends with its call");
        assert!(git_maybe(&repo, &["cat-file", "-e", &two]).is_none(), "nothing was written into the repository, nor kept");
    }

    #[test]
    fn a_commit_of_masccs_takes_its_own_identity_when_the_user_has_none_git_commits_with() {
        use super::{commit_identity, MASCC_IDENTITY};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let g = |args: &[&str]| {
            let o = Command::new("git").args(args).current_dir(root).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        g(&["init", "-q"]);
        // An email and an empty name: git refuses to commit ("empty ident name"), as for a CI runner's user, whose
        // account has no full name. Asking only for the email said "the user has one".
        g(&["config", "user.email", "u@example.com"]);
        g(&["config", "user.name", ""]);
        assert_eq!(commit_identity(root), &MASCC_IDENTITY);
        let mut args = commit_identity(root).to_vec();
        args.extend(["commit", "-q", "--allow-empty", "-m", "x"]);
        assert!(git(root, &args).is_ok(), "the commit is made");
        g(&["config", "user.name", "U"]);
        assert!(commit_identity(root).is_empty(), "the user's own");
    }

    #[test]
    fn reading_a_workspace_never_writes_its_index() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let g = |args: &[&str]| {
            let o = Command::new("git").args(args).current_dir(root).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        g(&["init", "-q"]);
        for f in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(root.join(f), format!("{f}\n")).unwrap();
        }
        g(&["add", "."]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        let index = root.join(".git/index");
        let stat_only = |root: &Path| {
            // Newer times, same contents: git status and git diff refresh such entries and write the index back.
            let later = std::time::SystemTime::now() + Duration::from_secs(2);
            for f in ["b.txt", "c.txt"] {
                std::fs::OpenOptions::new().write(true).open(root.join(f)).unwrap().set_times(std::fs::FileTimes::new().set_modified(later)).unwrap();
            }
        };
        let head = git(root, &["rev-parse", "HEAD"]).unwrap();
        for read in 0..4 {
            stat_only(root);
            let before = std::fs::read(&index).unwrap();
            match read {
                0 => assert_eq!(dirty_paths(root), Some(vec!["a.txt".to_string()])),
                1 => assert_eq!(git(root, &["diff", "--no-renames", "--name-only", &head]).unwrap(), "a.txt"),
                2 => assert_eq!(whole_diff(root, &[&head]).unwrap().keys().collect::<Vec<_>>(), vec!["a.txt"]),
                _ => assert_eq!(git(root, &["status", "--porcelain"]).unwrap(), " M a.txt"),
            }
            assert!(std::fs::read(&index).unwrap() == before, "read {read} wrote the index");
            assert!(!root.join(".git/index.lock").exists());
        }
        // Held by the agent's own git meanwhile: the reads still answer.
        std::fs::write(root.join(".git/index.lock"), "").unwrap();
        stat_only(root);
        assert_eq!(git(root, &["diff", "--no-renames", "--name-only", &head]).unwrap(), "a.txt");
        assert_eq!(dirty_paths(root), Some(vec!["a.txt".to_string()]));
    }

    #[test]
    fn parse_hunks_normalises_zero_length_sides() {
        let d = "diff --git a/f b/f\n@@ -3 +3 @@\n-x\n+y\n@@ -5,0 +6,2 @@\n+a\n+b\n@@ -9,2 +10,0 @@\n-c\n-d\n";
        assert_eq!(
            parse_hunks(d),
            vec![Hunk { old: (3, 3), new: (3, 3) }, Hunk { old: (6, 5), new: (6, 7) }, Hunk { old: (9, 10), new: (11, 10) }]
        );
    }

    #[test]
    fn touches_counts_insertions_at_the_edges() {
        assert!(touches((3, 5), (5, 6)));
        assert!(!touches((3, 5), (6, 7)));
        assert!(touches((3, 5), (6, 5))); // insertion before line 6: touches line 5
        assert!(touches((3, 5), (3, 2))); // insertion before line 3
        assert!(!touches((3, 5), (7, 6)));
        assert!(!touches((3, 5), (2, 1)));
    }
}
