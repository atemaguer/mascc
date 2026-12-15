//! Black-box conformance harness of mascc. It drives mascc only through its
//! public surfaces, so the same tests run against any build of it:
//!   - the binary named by `MASCC_BIN` (default: this workspace's `target/release/mascc`), its exit codes and `--json`;
//!   - hook events on stdin, shaped as Claude Code and Codex send them, with the hook's cwd and environment;
//!   - the store file, read-only, through SQL (and seeded, under the store's test contract: spec/store.md §5.3).
//!
//! Nothing here links mascc's crates. Every command name, env var and finding id comes from [`names`].
//! The tests are in `tests/<file>.rs`, one file per area.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};

pub mod anomaly_kit;
pub mod board;
pub mod gateway_kit;
pub mod kinds;
pub mod names;
pub mod process;
pub mod record;
pub mod replay;
pub mod sandbox_env;
pub mod scenario;
pub mod trace;

pub use names::*;
pub use process::Run;

// The groups' shared helpers: each group's worker fills only its own file (test/conformance/README.md).
// ext: live
mod ext_live;
#[allow(unused_imports)]
pub use ext_live::*;
// ext: land
mod ext_land;
#[allow(unused_imports)]
pub use ext_land::*;
// ext: find
mod ext_find;
#[allow(unused_imports)]
pub use ext_find::*;
// ext: capture
mod ext_capture;
#[allow(unused_imports)]
pub use ext_capture::*;
// ext: serve
mod ext_serve;
#[allow(unused_imports)]
pub use ext_serve::*;
mod ext_grpc;
#[allow(unused_imports)]
pub use ext_grpc::*;

// ---------------------------------------------------------------- paths and the binary

/// The checkout this crate is in (crates/conformance → two levels up).
pub fn checkout() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("the checkout")
}

/// This crate's directory (fixtures/ and traces/ are in it).
pub fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// A file of fixtures/ (old stores, recorded hook payloads).
pub fn fixture(name: &str) -> PathBuf {
    crate_dir().join("fixtures").join(name)
}

/// The golden traces' directory.
pub fn traces_dir() -> PathBuf {
    crate_dir().join("traces")
}

/// The mascc command line: `MASCC_BIN` split on whitespace (e.g. `target/debug/mascc`, or a wrapper and its arguments
/// before the executable), else this workspace's `target/release/mascc` (build it first: `cargo build --release`).
pub fn mascc_bin() -> Vec<String> {
    mascc_bin_from(std::env::var("MASCC_BIN").ok().as_deref())
}

/// [`mascc_bin`] for a given spec. Relative paths are taken from the checkout; a bare program name (a wrapper on PATH) is
/// resolved on this process's PATH, since a sandbox's PATH leaves out the directories that hold `claude` or `codex`.
pub fn mascc_bin_from(spec: Option<&str>) -> Vec<String> {
    let checkout = checkout();
    let spec = spec.map(str::trim).filter(|s| !s.is_empty());
    let Some(spec) = spec else {
        return vec![checkout.join("target/release/mascc").to_string_lossy().into_owned()];
    };
    spec.split_whitespace()
        .enumerate()
        .map(|(i, p)| {
            let local = checkout.join(p);
            if (i > 0 || p.contains('/')) && !p.starts_with('-') && !Path::new(p).is_absolute() && local.exists() {
                local.to_string_lossy().into_owned()
            } else if i == 0 && !p.contains('/') {
                which(p).map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string())
            } else {
                p.to_string()
            }
        })
        .collect()
}

fn which(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(program)).find(|f| f.is_file())
}

/// A path as text (the harness's paths are UTF-8).
pub trait PathText {
    fn s(&self) -> &str;
}
impl<P: AsRef<Path> + ?Sized> PathText for P {
    fn s(&self) -> &str {
        self.as_ref().to_str().expect("a UTF-8 path")
    }
}

// ---------------------------------------------------------------- argv

/// Something that adds arguments to a command line: a `&str`, a `String`, a path, or a slice of them (`cmd::CHECK`).
pub trait IntoArgs {
    fn push_args(self, out: &mut Vec<String>);
}
impl IntoArgs for &str {
    fn push_args(self, out: &mut Vec<String>) {
        out.push(self.to_string());
    }
}
impl IntoArgs for String {
    fn push_args(self, out: &mut Vec<String>) {
        out.push(self);
    }
}
impl IntoArgs for &String {
    fn push_args(self, out: &mut Vec<String>) {
        out.push(self.clone());
    }
}
impl IntoArgs for &Path {
    fn push_args(self, out: &mut Vec<String>) {
        out.push(self.to_string_lossy().into_owned());
    }
}
impl IntoArgs for &PathBuf {
    fn push_args(self, out: &mut Vec<String>) {
        out.push(self.to_string_lossy().into_owned());
    }
}
impl<T: AsRef<str>> IntoArgs for &[T] {
    fn push_args(self, out: &mut Vec<String>) {
        out.extend(self.iter().map(|s| s.as_ref().to_string()));
    }
}
impl<T: AsRef<str>, const N: usize> IntoArgs for &[T; N] {
    fn push_args(self, out: &mut Vec<String>) {
        out.extend(self.iter().map(|s| s.as_ref().to_string()));
    }
}
impl<T: AsRef<str>> IntoArgs for Vec<T> {
    fn push_args(self, out: &mut Vec<String>) {
        out.extend(self.iter().map(|s| s.as_ref().to_string()));
    }
}
impl<T: AsRef<str>> IntoArgs for &Vec<T> {
    fn push_args(self, out: &mut Vec<String>) {
        out.extend(self.iter().map(|s| s.as_ref().to_string()));
    }
}

/// A command line from pieces: `argv![cmd::CHECK, "--json", &extra]` → `Vec<String>`.
#[macro_export]
macro_rules! argv {
    ($($x:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut v: Vec<String> = Vec::new();
        $( $crate::IntoArgs::push_args($x, &mut v); )*
        v
    }};
}

// ---------------------------------------------------------------- JSON helpers

/// A value with its objects' keys sorted, as canonical text: JSON compared by structure, not key order. Numbers are
/// compared as JavaScript does (`1` and `1.0` are the same number).
pub fn stable(v: &Value) -> String {
    let mut out = String::new();
    write_stable(v, &mut out);
    out
}

fn write_stable(v: &Value, out: &mut String) {
    match v {
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_stable(x, out);
            }
            out.push(']');
        }
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                write_stable(&o[k], out);
            }
            out.push('}');
        }
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e21 => out.push_str(&format!("{}", f as i128)),
            _ => out.push_str(&n.to_string()),
        },
        other => out.push_str(&other.to_string()),
    }
}

/// JSON text of a value, as `JSON.stringify` writes it (key order kept).
pub fn to_json(v: &Value) -> String {
    serde_json::to_string(v).expect("JSON")
}

// ---------------------------------------------------------------- git

/// Git identity: commits made by the harness (and by mascc, which inherits it) get stable authors.
pub const GIT_ENV: &[(&str, &str)] = &[
    ("GIT_AUTHOR_NAME", "conformance"),
    ("GIT_AUTHOR_EMAIL", "conformance@example.com"),
    ("GIT_COMMITTER_NAME", "conformance"),
    ("GIT_COMMITTER_EMAIL", "conformance@example.com"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
];

/// PATH without the directories that hold a `claude` or `codex` program: `mascc setup` must not find this machine's.
pub fn safe_path() -> &'static str {
    static P: OnceLock<String> = OnceLock::new();
    P.get_or_init(|| {
        let path = std::env::var("PATH").unwrap_or_default();
        path.split(':')
            .filter(|d| !d.is_empty() && !["claude", "codex"].iter().any(|p| Path::new(d).join(p).exists()))
            .collect::<Vec<_>>()
            .join(":")
    })
}

/// A mascc process's PATH: [`safe_path`] after the directory of the mascc under test, so that an agent's hook finds
/// mascc as an agent's shell would (warnings then name the read commands, `warn.commands auto`: spec/hooks.md).
pub fn sandbox_path() -> &'static str {
    static P: OnceLock<String> = OnceLock::new();
    P.get_or_init(|| {
        let bin = mascc_bin().into_iter().next().map(PathBuf::from);
        match bin.as_deref().filter(|b| b.file_name().is_some_and(|n| n == "mascc")).and_then(Path::parent) {
            Some(d) => format!("{}:{}", d.display(), safe_path()),
            None => safe_path().to_string(),
        }
    })
}

/// This process's environment with the tests' fixed git identity ([`GIT_ENV`]), and `HOME` = `home` when given: git a
/// test runs never depends on the identity of the machine's user (a CI runner has none).
pub fn git_env(home: Option<&Path>) -> BTreeMap<String, String> {
    let mut env = process::current_env();
    for (k, v) in GIT_ENV {
        env.insert(k.to_string(), v.to_string());
    }
    if let Some(h) = home {
        env.insert("HOME".into(), h.to_string_lossy().into_owned());
    }
    env
}

/// `git <args>` in `cwd` (HOME = the temp dir: no user config); its stdout, trimmed. Panics when git fails.
pub fn git<A: AsRef<str>>(cwd: impl AsRef<Path>, args: &[A]) -> String {
    let cwd = cwd.as_ref();
    let argv = argv!["git", args];
    let env = git_env(Some(&std::env::temp_dir()));
    kinds::before_git(cwd, &argv[1..]);
    let r = process::spawn(&argv, cwd, None, Some(&env));
    if r.code == 0 {
        kinds::after_git(cwd, &argv[1..]);
    }
    assert!(r.code == 0, "git {} (in {}) exited {}: {}", argv[1..].join(" "), cwd.display(), r.code, r.stderr);
    r.stdout.trim().to_string()
}

/// Whether `git <args>` exits 0 in `cwd`.
pub fn git_ok<A: AsRef<str>>(cwd: impl AsRef<Path>, args: &[A]) -> bool {
    let argv = argv!["git", args];
    kinds::before_git(cwd.as_ref(), &argv[1..]);
    let ok = process::spawn(&argv, cwd.as_ref(), None, Some(&git_env(None))).code == 0;
    if ok {
        kinds::after_git(cwd.as_ref(), &argv[1..]);
    }
    ok
}

// ---------------------------------------------------------------- the sandbox

/// Which harness a hook event comes from: `hook --agent <kind>`; `Guess`: no `--agent`, as an older hook command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKind {
    ClaudeCode,
    Codex,
    Guess,
}

impl AgentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentKind::ClaudeCode => "claude-code",
            AgentKind::Codex => "codex",
            AgentKind::Guess => "guess",
        }
    }
}

/// A hook's answer: the process, its `hookSpecificOutput` parsed, and its additionalContext ('' when none).
#[derive(Debug, Clone, Default)]
pub struct HookResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    /// hookSpecificOutput (None when the hook printed nothing).
    pub output: Option<Value>,
    /// additionalContext, or ''.
    pub context: String,
    /// How long the hook process ran (spawn to exit), in ms.
    pub ms: u128,
}

impl HookResult {
    /// The permission decision (`deny`, `ask`, …), if any.
    pub fn decision(&self) -> Option<&str> {
        self.output.as_ref()?.get("permissionDecision")?.as_str()
    }
    /// The permission decision's reason, if any.
    pub fn reason(&self) -> Option<&str> {
        self.output.as_ref()?.get("permissionDecisionReason")?.as_str()
    }
}

/// How `Sandbox::new` runs `mascc setup`.
#[derive(Debug, Clone, Default)]
pub enum Setup {
    /// `setup --no-hooks` (enables the repository only).
    #[default]
    Default,
    /// `setup <args>`.
    Args(Vec<String>),
    /// No setup.
    None,
}

/// What a sandbox starts with. Build with the methods: `RepoOptions::new().files(FILES).workspaces(&["a"])`.
#[derive(Debug, Clone, Default)]
pub struct RepoOptions {
    /// Files of the initial commit (default: [`DEFAULT_FILES`]).
    pub files: Option<Vec<(String, String)>>,
    /// Linked workspaces, by name (branch = name), from main's initial commit (default: a, b).
    pub workspaces: Option<Vec<String>>,
    /// A policy, committed as .mascc/policy.json in the initial commit (all workspaces share it).
    pub policy: Option<Value>,
    pub setup: Setup,
    /// An existing empty directory to build the sandbox in (default: a new temporary one).
    pub base: Option<PathBuf>,
    /// The mascc command line (default: [`mascc_bin`]).
    pub bin: Option<Vec<String>>,
    /// Extra environment for every mascc process.
    pub env: Vec<(String, String)>,
}

impl RepoOptions {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn files<K: AsRef<str>, V: AsRef<str>>(mut self, files: &[(K, V)]) -> Self {
        self.files = Some(files.iter().map(|(k, v)| (k.as_ref().to_string(), v.as_ref().to_string())).collect());
        self
    }
    pub fn workspaces(mut self, names: &[&str]) -> Self {
        self.workspaces = Some(names.iter().map(|s| s.to_string()).collect());
        self
    }
    pub fn policy(mut self, policy: Value) -> Self {
        self.policy = Some(policy);
        self
    }
    /// `setup <args>` instead of `setup --no-hooks`.
    pub fn setup(mut self, args: &[&str]) -> Self {
        self.setup = Setup::Args(args.iter().map(|s| s.to_string()).collect());
        self
    }
    /// No `setup` at all.
    pub fn no_setup(mut self) -> Self {
        self.setup = Setup::None;
        self
    }
    pub fn base(mut self, dir: impl Into<PathBuf>) -> Self {
        self.base = Some(dir.into());
        self
    }
    pub fn bin(mut self, bin: Vec<String>) -> Self {
        self.bin = Some(bin);
        self
    }
    pub fn env(mut self, k: &str, v: &str) -> Self {
        self.env.push((k.to_string(), v.to_string()));
        self
    }
}

/// The sync's time limits in every sandbox (spec/hooks.md §4): generous, so that a test of what a sync does is not
/// failed by a busy machine (mascc's own defaults, 3000 ms and 4000 ms, give up early there, as they should for an
/// agent). The merge is still bounded by the hook's timeout (10 s less 2 s less the time already spent). A test of the
/// limits themselves sets its own values (`RepoOptions::env`, `set_env`), or `unset_env` for mascc's defaults. And
/// warnings delivered as before the tiers (`MASCC_TEST_TIERS=off`, spec/hooks.md §7): a test of what a warning says
/// doesn't depend on when it comes; the tests of the tiers (tests/tiers.rs) `unset_env` it. And no arrival notes
/// (`MASCC_TEST_ARRIVAL=off`): a test of what a warning says is not about who else works in a directory; the tests of
/// arrival notes (tests/arrival.rs) `unset_env` it.
pub const SANDBOX_ENV: &[(&str, &str)] = &[(env::SYNC_BUDGET_MS, "60000"), (env::HOOK_SPENT_MS, "60000"), (env::TEST_TIERS, "off"), (env::TEST_ARRIVAL, "off")];

pub const DEFAULT_FILES: &[(&str, &str)] =
    &[("src/app.py", "def foo(a):\n    return a\n\n\ndef bar():\n    return foo(1)\n"), ("README.md", "# demo\n")];

/// A sandbox: a temporary repository with linked workspaces, its own HOME and MASCC_HOME (nothing touches the real
/// ~/.claude or ~/.mascc), and runners for mascc in it. Removed when dropped (also when a test panics), or by
/// [`Sandbox::cleanup`]; `MASCC_CONF_KEEP=1` keeps it (its path is printed).
pub struct Sandbox {
    pub base: PathBuf,
    pub home: PathBuf,
    pub mascc_home: PathBuf,
    pub main: PathBuf,
    /// The mascc command line.
    pub bin: Vec<String>,
    wt: RefCell<BTreeMap<String, PathBuf>>,
    env: RefCell<BTreeMap<String, String>>,
    store_cache: RefCell<Option<PathBuf>>,
    cleaned: Cell<bool>,
    /// How many workspaces it made (the kinds alternate by it: [`kinds::nth_is_clone`]).
    made: Cell<usize>,
    /// Whether mascc is set up in it (a clone can be made only then).
    set_up: Cell<bool>,
    /// Whether mascc runs as a user with no git identity ([`Sandbox::without_git_identity`]).
    no_git_identity: Cell<bool>,
}

impl Sandbox {
    /// The default sandbox: [`DEFAULT_FILES`], workspaces a and b, `setup --no-hooks`.
    pub fn new() -> Sandbox {
        Sandbox::with(RepoOptions::default())
    }

    pub fn with(opts: RepoOptions) -> Sandbox {
        let base = match opts.base {
            Some(b) => b,
            None => tempfile::Builder::new().prefix("mascc-conf-").tempdir().expect("a temp dir").keep(),
        };
        let base = base.canonicalize().expect("the sandbox's directory");
        let home = base.join("home");
        let sb = Sandbox {
            mascc_home: home.join(".mascc"),
            main: base.join("main"),
            home,
            base,
            bin: opts.bin.unwrap_or_else(mascc_bin),
            wt: RefCell::new(BTreeMap::new()),
            env: RefCell::new(SANDBOX_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string())).chain(opts.env).collect()),
            store_cache: RefCell::new(None),
            cleaned: Cell::new(false),
            made: Cell::new(0),
            set_up: Cell::new(false),
            no_git_identity: Cell::new(false),
        };
        if kinds::with_clones() {
            // Publish at every write, unless the test sets its own interval (tests/detached.rs needs a long one).
            sb.env.borrow_mut().entry(env::TEST_PUBLISH_INTERVAL_MS.into()).or_insert_with(|| "0".into());
        }
        kinds::register_sandbox(&sb.base, sb.bin.clone(), sb.process_env(&[]));
        fs::create_dir(&sb.home).expect("home");
        fs::create_dir(&sb.main).expect("main");
        git(&sb.main, &["init", "-q", "-b", "main"]);
        let mut files: Vec<(String, String)> = opts
            .files
            .unwrap_or_else(|| DEFAULT_FILES.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
        if let Some(p) = &opts.policy {
            files.push((".mascc/policy.json".into(), format!("{}\n", serde_json::to_string_pretty(p).expect("JSON"))));
        }
        for (rel, content) in &files {
            sb.write_file(&sb.main, rel, content);
        }
        git(&sb.main, &["add", "-A"]);
        git(&sb.main, &["commit", "-q", "-m", "init"]);
        let names = opts.workspaces.unwrap_or_else(|| vec!["a".into(), "b".into()]);
        let setup = match opts.setup {
            Setup::Default => Some(vec!["--no-hooks".to_string()]),
            Setup::Args(a) => Some(a),
            Setup::None => None,
        };
        // Clones are made by mascc, so after `setup`; worktrees before it, as always (setup installs into them).
        let clones: Vec<bool> = (0..names.len()).map(|i| setup.is_some() && kinds::nth_is_clone(i)).collect();
        for (name, _) in names.iter().zip(&clones).filter(|(_, c)| !**c) {
            sb.add_worktree_from(name, "main");
        }
        if let Some(args) = setup {
            let r = sb.mascc(&argv![cmd::SETUP, args], &sb.main);
            assert!(r.code == 0, "mascc setup failed ({}): {}{}", r.code, r.stderr, bin_hint(&sb.bin));
            sb.set_up.set(true);
        }
        for (name, _) in names.iter().zip(&clones).filter(|(_, c)| **c) {
            sb.add_clone_from(name, "main");
        }
        sb.made.set(names.len());
        serve_for_sandbox(&sb); // MASCC_TEST_SERVE=1 (ext_serve.rs)
        sb
    }

    /// A linked workspace `wt-<name>` on a new branch `name`, from main.
    pub fn add_workspace(&self, name: &str) -> PathBuf {
        self.add_workspace_from(name, "main")
    }

    /// A workspace `wt-<name>` on a new branch `name`, from `from`: a git worktree, or a clone when this run makes
    /// clones (`MASCC_TEST_WORKSPACE_KIND`) and mascc is set up here.
    pub fn add_workspace_from(&self, name: &str, from: &str) -> PathBuf {
        let n = self.made.get();
        self.made.set(n + 1);
        if self.set_up.get() && kinds::nth_is_clone(n) {
            return self.add_clone_from(name, from);
        }
        self.add_worktree_from(name, from)
    }

    /// A git worktree `wt-<name>` on a new branch `name`, from `from`, whatever kind this run makes.
    pub fn add_worktree_from(&self, name: &str, from: &str) -> PathBuf {
        let dir = self.base.join(format!("wt-{name}"));
        git(&self.main, &["worktree", "add", "-q", "-b", name, dir.s(), from]);
        let real = dir.canonicalize().expect("the workspace");
        self.wt.borrow_mut().insert(name.to_string(), real.clone());
        real
    }

    /// A clone `wt-<name>` of the repository's shared remote on a new branch `name`, from `from`
    /// (`mascc workspace new --kind clone`; mascc must be set up).
    pub fn add_clone_from(&self, name: &str, from: &str) -> PathBuf {
        let dir = self.base.join(format!("wt-{name}"));
        let r = self.mascc(&["workspace", "new", "--kind", "clone", name, "--branch", name, "--dir", dir.s(), "--from", from], &self.main);
        assert!(r.code == 0, "mascc workspace new --kind clone {name} failed ({}): {}{}", r.code, r.stderr, bin_hint(&self.bin));
        let real = dir.canonicalize().expect("the clone");
        self.wt.borrow_mut().insert(name.to_string(), real.clone());
        real
    }

    /// Remove the workspace made for `name`, as its kind is removed: `git worktree remove --force` for a git worktree,
    /// `mascc workspace remove` for a clone.
    pub fn remove_workspace(&self, name: &str) {
        let dir = self.wt(name);
        if self.is_clone(name) {
            let r = self.mascc(&["workspace", "remove", dir.s()], &self.main);
            assert_eq!(r.code, 0, "mascc workspace remove {name}: {}", r.stderr);
        } else {
            git(&self.main, &["worktree", "remove", "--force", dir.s()]);
        }
    }

    /// After a test changed the files of the workspace made for `name` directly (not in a tool call, whose hooks
    /// publish): a clone publishes its state (`mascc workspace publish`); a git worktree has nothing to do.
    pub fn publish(&self, name: &str) {
        if self.is_clone(name) {
            let r = self.mascc(&["workspace", "publish"], self.wt(name));
            assert_eq!(r.code, 0, "mascc workspace publish in {name}: {}", r.stderr);
        }
    }

    /// Whether the workspace made for `name` is a clone.
    pub fn is_clone(&self, name: &str) -> bool {
        kinds::clone_at(&self.wt(name)).is_some()
    }

    /// The workspace made for `name` (panics if there is none).
    pub fn wt(&self, name: &str) -> PathBuf {
        self.wt.borrow().get(name).cloned().unwrap_or_else(|| panic!("no workspace {name}"))
    }

    /// Every workspace made, by name.
    pub fn workspaces(&self) -> BTreeMap<String, PathBuf> {
        self.wt.borrow().clone()
    }

    pub fn write_file(&self, root: impl AsRef<Path>, rel: &str, content: &str) {
        let f = root.as_ref().join(rel);
        fs::create_dir_all(f.parent().expect("a parent")).expect("mkdir");
        fs::write(&f, content).unwrap_or_else(|e| panic!("write {}: {e}", f.display()));
    }

    pub fn read_file(&self, root: impl AsRef<Path>, rel: &str) -> String {
        let f = root.as_ref().join(rel);
        fs::read_to_string(&f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()))
    }

    /// Set a variable of every later mascc process (TS: `sb.env[k] = v`).
    pub fn set_env(&self, k: &str, v: impl Into<String>) {
        self.env.borrow_mut().insert(k.to_string(), v.into());
    }

    /// Unset one (TS: `delete sb.env[k]`).
    pub fn unset_env(&self, k: &str) {
        self.env.borrow_mut().remove(k);
    }

    /// From now on, mascc runs as a user git knows no identity of (a CI runner's, a host's worker with a bare account):
    /// no `GIT_AUTHOR_*`/`GIT_COMMITTER_*`/`EMAIL`, and a global git config that forbids guessing an email from the
    /// host (`user.useConfigOnly`), so that git refuses to commit with the user's identity on every system (macOS
    /// would make one from the account's full name and the host name). The test's own git (the harness's, the
    /// agents' commits) keeps the fixed identity.
    pub fn without_git_identity(&self) {
        self.with_git_user_config("\tuseConfigOnly = true\n");
    }

    /// As [`Sandbox::without_git_identity`], but with an email and no name (an empty `user.name`): what a CI runner's
    /// user has whose account has no full name. git refuses that too ("empty ident name").
    pub fn with_git_email_only(&self, email: &str) {
        self.with_git_user_config(&format!("\tuseConfigOnly = true\n\temail = {email}\n\tname =\n"));
    }

    fn with_git_user_config(&self, user: &str) {
        let cfg = self.base.join("no-identity.gitconfig");
        fs::write(&cfg, format!("[user]\n{user}")).expect("the git config");
        self.set_env("GIT_CONFIG_GLOBAL", cfg.to_string_lossy());
        self.no_git_identity.set(true);
    }

    /// The extra environment of every mascc process.
    pub fn extra_env(&self) -> BTreeMap<String, String> {
        self.env.borrow().clone()
    }

    /// The environment of a mascc process: the sandbox's HOME, no inherited mascc settings, the daemon off.
    pub fn process_env(&self, extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut env = process::current_env();
        for k in mascc_env_vars().into_iter().chain(FOREIGN_ENV_VARS.iter().copied()).chain(["MASCC_BIN"]) {
            env.remove(k);
        }
        for (k, v) in GIT_ENV {
            env.insert(k.to_string(), v.to_string());
        }
        env.insert("HOME".into(), self.home.s().into());
        env.insert(env::HOME.into(), self.mascc_home.s().into());
        env.insert("NO_COLOR".into(), "1".into());
        env.insert("PATH".into(), sandbox_path().into());
        env.insert(env::DAEMON.into(), "off".into());
        if self.no_git_identity.get() {
            for k in ["GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL", "GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL", "EMAIL"] {
                env.remove(k);
            }
        }
        env.extend(self.env.borrow().iter().map(|(k, v)| (k.clone(), v.clone())));
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        env
    }

    /// Run mascc in `cwd`.
    pub fn mascc<A: AsRef<str>>(&self, args: &[A], cwd: impl AsRef<Path>) -> Run {
        self.mascc_with(args, cwd, None, &[])
    }

    /// Run mascc in `cwd` with stdin and extra environment.
    pub fn mascc_with<A: AsRef<str>>(&self, args: &[A], cwd: impl AsRef<Path>, input: Option<&str>, env: &[(&str, &str)]) -> Run {
        let args: Vec<String> = args.iter().map(|a| a.as_ref().to_string()).collect();
        let cwd = cwd.as_ref();
        if let Ok(other) = std::env::var("MASCC_PARITY_BIN") {
            match args.first().map(String::as_str) {
                Some("check") => self.check_parity(&other, &args, cwd, input, env),
                Some("land") => self.land_parity(&other, &args, cwd, input, env),
                _ => {}
            }
        }
        process::spawn(&argv![&self.bin, &args], cwd, input, Some(&self.process_env(env)))
    }

    /// The parity check of two builds' `mascc check` (MASCC_PARITY_BIN: the other build, as MASCC_BIN is given):
    /// before a check runs, both builds run it with `--json` on the same state (the other first), and what they found
    /// is compared: the exit code, `blocking`, and per transaction its findings (without `asOf`), write set, coverage
    /// and snapshot. Every comparison is appended to MASCC_PARITY_LOG (JSON lines, `{ok: true}` or the difference).
    /// `--warn` runs are left out (the queue is not idempotent).
    fn check_parity(&self, other: &str, args: &[String], cwd: &Path, input: Option<&str>, env: &[(&str, &str)]) {
        if args.iter().any(|a| a == "--warn" || a == "-h" || a == "--help") {
            return;
        }
        let plain: Vec<&String> = args
            .iter()
            .enumerate()
            .filter(|(i, a)| {
                !["--json", "--quiet", "--verbose", "--format"].contains(&a.as_str()) && (*i == 0 || args[i - 1] != "--format")
            })
            .map(|(_, a)| a)
            .collect();
        let run = |bin: &[String]| -> Value {
            let r = process::spawn(&argv![bin, plain.clone(), "--json"], cwd, input, Some(&self.process_env(env)));
            let out = (|| -> Option<Value> {
                let j: Value = serde_json::from_str(&r.stdout).ok()?;
                let txns = j["transactions"].as_array()?;
                let transactions: Vec<Value> = txns
                    .iter()
                    .map(|t| {
                        let findings: Vec<Value> = t["findings"]
                            .as_array()
                            .map(|fs| fs.iter().map(|f| without(f, &["asOf"])).collect())
                            .unwrap_or_default();
                        json!({"txn": t["txn"]["id"], "writeSet": t["writeSet"], "coverage": t["coverage"],
                               "snapshot": t["snapshot"], "findings": findings})
                    })
                    .collect();
                Some(json!({"target": j["target"], "blocking": j["blocking"], "transactions": transactions}))
            })()
            .unwrap_or_else(|| json!({"stdout": r.stdout, "stderr": r.stderr}));
            json!({"code": r.code, "out": out})
        };
        let reference = run(&mascc_bin_from(Some(other)));
        let mine = run(&self.bin);
        parity_log(args, cwd, &reference, &mine);
    }

    /// The parity check of two builds' `mascc land` (MASCC_PARITY_BIN, as for check): each build runs it as `land
    /// --dry-run --json` (without `--wait`) on its own copy of the state directory, and the real landing then runs on
    /// the untouched store. Compared: the exit code, the target, the policy source, the accumulated checks and each
    /// result, except the candidate commit (only whether there is one), check timings and output.
    fn land_parity(&self, other: &str, args: &[String], cwd: &Path, input: Option<&str>, env: &[(&str, &str)]) {
        if args.iter().any(|a| a == "-h" || a == "--help") {
            return;
        }
        let plain: Vec<&String> = args.iter().filter(|a| !["--json", "--dry-run", "--wait"].contains(&a.as_str())).collect();
        let syntax = regex::Regex::new(r"(invalid JSON:).*").expect("regex");
        let run = |bin: &[String]| -> Value {
            let home = tempfile::Builder::new().prefix("parity-home-").tempdir_in(&self.base).expect("a temp dir");
            let home_s = home.path().s().to_string();
            if self.mascc_home.exists() {
                copy_dir(&self.mascc_home, home.path());
            }
            let mut e: Vec<(&str, &str)> = env.to_vec();
            e.push((env::HOME, &home_s));
            let r = process::spawn(&argv![bin, plain.clone(), "--dry-run", "--json"], cwd, input, Some(&self.process_env(&e)));
            let norm = |t: &str| syntax.replace_all(&t.replace(&home_s, self.mascc_home.s()), "$1").into_owned();
            let out = (|| -> Option<Value> {
                let j: Value = serde_json::from_str(&r.stdout).ok()?;
                let results: Vec<Value> = j["results"]
                    .as_array()?
                    .iter()
                    .map(|res| {
                        let mut rest = without(res, &["candidate", "checks"]);
                        rest["candidate"] = Value::Bool(!res["candidate"].is_null());
                        rest["checks"] = Value::Array(
                            res["checks"].as_array().map(|cs| cs.iter().map(|c| without(c, &["ms", "output"])).collect()).unwrap_or_default(),
                        );
                        rest["blocking"] = Value::Array(
                            res["blocking"].as_array().map(|fs| fs.iter().map(|f| without(f, &["asOf"])).collect()).unwrap_or_default(),
                        );
                        rest
                    })
                    .collect();
                let source = j["policySource"].as_str().map(|s| Value::String(norm(s))).unwrap_or(Value::Null);
                Some(json!({"target": j["target"], "policySource": source, "accumulated": j["accumulated"], "results": results}))
            })()
            .unwrap_or_else(|| json!({"stdout": r.stdout, "stderr": norm(&r.stderr)}));
            json!({"code": r.code, "out": out})
        };
        let reference = run(&mascc_bin_from(Some(other)));
        let mine = run(&self.bin);
        parity_log(args, cwd, &reference, &mine);
    }

    /// Run a command with `--json`; panics unless it exits 0.
    pub fn json<A: AsRef<str>>(&self, args: &[A], cwd: impl AsRef<Path>) -> Value {
        self.json_codes(args, cwd, &[0])
    }

    /// Run a command with `--json`; panics unless the exit code is in `codes`.
    pub fn json_codes<A: AsRef<str>>(&self, args: &[A], cwd: impl AsRef<Path>, codes: &[i32]) -> Value {
        let full = argv![args, "--json"];
        let r = self.mascc(&full, cwd);
        let shown = full[..full.len() - 1].join(" ");
        assert!(codes.contains(&r.code), "mascc {shown} --json exited {}: {}{}", r.code, r.stderr, r.stdout);
        serde_json::from_str(&r.stdout).unwrap_or_else(|_| panic!("mascc {shown} --json printed no JSON: {}", r.stdout))
    }

    /// Send one hook event as Claude Code does (`MASCC_HOOK=1 mascc hook --agent claude-code`), in its cwd.
    pub fn hook(&self, payload: &Value) -> HookResult {
        self.hook_as(payload, AgentKind::ClaudeCode, &[])
    }

    /// Send one hook event the way the harness does: `MASCC_HOOK=1 mascc hook --agent <kind>` (as `setup` installs
    /// it), the payload on stdin, in its cwd. `AgentKind::Guess`: no `--agent`, as a hook command of an older version.
    pub fn hook_as(&self, payload: &Value, agent: AgentKind, env: &[(&str, &str)]) -> HookResult {
        let args = match agent {
            AgentKind::Guess => argv![cmd::HOOK],
            kind => argv![cmd::HOOK, "--agent", kind.as_str()],
        };
        let cwd = match &payload["cwd"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let mut e = vec![(env::HOOK_MARKER, "1")];
        e.extend_from_slice(env);
        let t0 = std::time::Instant::now();
        let r = self.mascc_with(&args, &cwd, Some(&to_json(payload)), &e);
        let ms = t0.elapsed().as_millis();
        let output = if r.stdout.trim().is_empty() {
            None
        } else {
            let v: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("the hook printed no JSON ({e}): {}", r.stdout));
            v.get("hookSpecificOutput").cloned()
        };
        let context = output.as_ref().and_then(|o| o.get("additionalContext")).and_then(Value::as_str).unwrap_or("").to_string();
        HookResult { code: r.code, stdout: r.stdout, stderr: r.stderr, output, context, ms }
    }

    /// The store (state.db) of this repository, as `mascc store path` prints it; panics if it doesn't exist (the
    /// repository isn't enabled). Cached while the file exists: the path depends only on the repository.
    pub fn store_path(&self) -> PathBuf {
        self.try_store_path().unwrap_or_else(|e| panic!("{e}"))
    }

    /// [`Sandbox::store_path`], as a Result.
    pub fn try_store_path(&self) -> Result<PathBuf, String> {
        if let Some(c) = self.store_cache.borrow().as_ref() {
            if c.exists() {
                return Ok(c.clone());
            }
        }
        let r = self.mascc(cmd::STORE_PATH, &self.main);
        if r.code != 0 {
            return Err(format!("mascc store path: exit {}: {}", r.code, r.stderr));
        }
        let db = PathBuf::from(r.stdout.trim());
        if !db.exists() {
            return Err(format!("no mascc store for {} (mascc store path: {})", self.main.display(), db.display()));
        }
        *self.store_cache.borrow_mut() = Some(db.clone());
        Ok(db)
    }

    /// A read-only SQL query on the store: each row as a JSON object (integers and reals as numbers, text as strings,
    /// blobs as arrays of bytes). Waits up to 5 s for a writer (mascc processes may still be finishing).
    pub fn sql(&self, query: &str, params: &[Value]) -> Vec<Value> {
        let db = Connection::open_with_flags(self.store_path(), OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .expect("open the store");
        db.busy_timeout(Duration::from_secs(5)).expect("busy timeout");
        let mut st = db.prepare(query).unwrap_or_else(|e| panic!("SQL {query}: {e}"));
        let names: Vec<String> = st.column_names().map(|s| s.to_string()).collect();
        let mut rows = st.query(rusqlite::params_from_iter(params.iter().map(sql_value))).unwrap_or_else(|e| panic!("SQL {query}: {e}"));
        let mut out = Vec::new();
        while let Some(row) = rows.next().unwrap_or_else(|e| panic!("SQL {query}: {e}")) {
            let mut o = Map::new();
            for (i, n) in names.iter().enumerate() {
                o.insert(n.clone(), json_value(row.get_ref(i).expect("a column")));
            }
            out.push(Value::Object(o));
        }
        out
    }

    /// Seed the store with one statement: [`Sandbox::seed`].
    pub fn seed1(&self, statement: &str, params: Vec<Value>) {
        self.seed(&[(statement, params)]);
    }

    /// Seed the store: write rows that only a race (or an older build) makes, as one store write transaction under the
    /// revision protocol (spec/store.md §5.1): `BEGIN IMMEDIATE`, `UPDATE revision SET rev = rev + 1, pinned = 1`, the
    /// statements in order, `UPDATE revision SET pinned = 0`, `COMMIT`, so the triggers fill the revision columns with
    /// one new revision. Rows follow schema v12 with values in their stored text form (epoch-ms times, JSON text). Ids
    /// come back through sql(). Only between mascc processes, with no daemon running.
    pub fn seed(&self, statements: &[(&str, Vec<Value>)]) {
        let db = Connection::open(self.store_path()).expect("open the store");
        db.busy_timeout(Duration::from_secs(5)).expect("busy timeout");
        db.execute_batch("BEGIN IMMEDIATE").expect("BEGIN IMMEDIATE");
        let res = (|| -> rusqlite::Result<()> {
            db.execute_batch("UPDATE revision SET rev = rev + 1, pinned = 1")?;
            for (sql, ps) in statements {
                db.execute(sql, rusqlite::params_from_iter(ps.iter().map(sql_value)))?;
            }
            db.execute_batch("UPDATE revision SET pinned = 0")?;
            db.execute_batch("COMMIT")
        })();
        if let Err(e) = res {
            let _ = db.execute_batch("ROLLBACK");
            panic!("seed: {e}");
        }
    }

    /// Replace the store with one built from `sql` (a fixture: an older build's store as `sqlite3 state.db .dump`
    /// prints it, with its `PRAGMA user_version`), as if that build had written it. The next mascc process migrates it.
    pub fn load_store(&self, sql: &str) {
        let file = self.store_path();
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{suffix}", file.display()));
        }
        let db = Connection::open(&file).expect("create the store");
        db.execute_batch(sql).expect("load the store");
    }

    /// Errors mascc logged instead of failing a hook (a hook never fails loudly).
    pub fn errors_log(&self) -> Option<String> {
        let f = self.store_path().parent().expect("the state directory").join("errors.log");
        fs::read_to_string(f).ok()
    }

    /// Remove the sandbox (also done when it is dropped).
    pub fn cleanup(&self) {
        if self.cleaned.replace(true) {
            return;
        }
        kinds::forget_sandbox(&self.base);
        // What its tests started in the background goes with it (kept or not).
        process::stop_detached(&self.base);
        if std::env::var_os("MASCC_CONF_KEEP").is_some() {
            eprintln!("kept sandbox: {}", self.base.display());
            return;
        }
        let _ = fs::remove_dir_all(&self.base);
    }
}

impl Default for Sandbox {
    fn default() -> Self {
        Sandbox::new()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn bin_hint(bin: &[String]) -> String {
    match bin.first() {
        Some(b) if b.contains('/') && !Path::new(b).exists() => {
            format!("\n(no mascc at {b}: run `cargo build --release`, or set MASCC_BIN)")
        }
        _ => String::new(),
    }
}

/// An object without some keys.
fn without(v: &Value, keys: &[&str]) -> Value {
    match v {
        Value::Object(o) => Value::Object(o.iter().filter(|(k, _)| !keys.contains(&k.as_str())).map(|(k, x)| (k.clone(), x.clone())).collect()),
        other => other.clone(),
    }
}

fn parity_log(args: &[String], cwd: &Path, reference: &Value, mine: &Value) {
    let Ok(log) = std::env::var("MASCC_PARITY_LOG") else { return };
    let same = stable(reference) == stable(mine);
    let line = if same {
        json!({"ok": true, "args": args})
    } else {
        json!({"ok": false, "args": args, "cwd": cwd.s(), "ref": reference, "mine": mine})
    };
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(log) {
        let _ = writeln!(f, "{}", to_json(&line));
    }
}

/// Copy a directory tree (files and directories; symlinks as files).
pub fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir");
    for e in fs::read_dir(from).expect("read_dir").flatten() {
        let target = to.join(e.file_name());
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            copy_dir(&e.path(), &target);
        } else {
            let _ = fs::copy(e.path(), &target);
        }
    }
}

fn sql_value(v: &Value) -> SqlValue {
    match v {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(*b as i64),
        Value::Number(n) => n.as_i64().map(SqlValue::Integer).unwrap_or_else(|| SqlValue::Real(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => SqlValue::Text(s.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

fn json_value(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => Value::from(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Array(b.iter().map(|x| Value::from(*x)).collect()),
    }
}

// ---------------------------------------------------------------- agents

static SEQ: AtomicU64 = AtomicU64::new(0);

fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

/// What a tool call returned to the agent: the context of its Pre and Post hooks, and a denial.
#[derive(Debug, Clone)]
pub struct CallResult {
    pub pre: HookResult,
    pub post: Option<HookResult>,
    /// additionalContext delivered with this call (Pre, then Post).
    pub context: String,
    pub denied: bool,
    pub tool_use_id: String,
}

/// A call whose PreToolUse was sent, and no Post yet ([`ClaudeAgent::pre`]).
#[derive(Debug, Clone)]
pub struct PendingCall {
    pub id: String,
    pub tool: String,
    pub input: Value,
}

fn joined_context(pre: &HookResult, post: &HookResult) -> String {
    [pre.context.as_str(), post.context.as_str()].iter().filter(|c| !c.is_empty()).copied().collect::<Vec<_>>().join("\n")
}

/// Warnings delivered in a context: the `- [severity] …` items after the [mascc] header (an attached work's agent:
/// `- <path>: …`, without the severity; not the lines about warnings left over or held).
pub fn warning_items(context: &str) -> Vec<String> {
    if !context.contains(WARNING_HEADER) {
        return Vec::new();
    }
    let rest = regex::Regex::new(r"^- (…and \d+ more|\d+ more warnings? held)").unwrap();
    context.split('\n').filter(|l| l.starts_with("- ") && !rest.is_match(l)).map(str::to_string).collect()
}

/// Lines of a text, as an editor counts them (a final newline ends the last line).
pub fn line_count(text: &str) -> usize {
    let n = text.split('\n').count();
    if text.ends_with('\n') {
        n - 1
    } else {
        n
    }
}

/// A Claude Code agent (a session) in one workspace. Tool calls send PreToolUse, run the tool, then PostToolUse.
pub struct ClaudeAgent<'a> {
    pub sb: &'a Sandbox,
    pub session: String,
    pub cwd: PathBuf,
    pub prompt: String,
    /// Claude Code always sends a transcript path (a null one is how Codex payloads look).
    pub transcript: PathBuf,
    /// A subagent's id (with `agent_type: general-purpose`).
    pub agent_id: Option<String>,
    /// Extra environment of this agent's hook processes.
    pub env: Vec<(String, String)>,
}

impl<'a> ClaudeAgent<'a> {
    pub fn new(sb: &'a Sandbox, session: &str, cwd: impl Into<PathBuf>) -> Self {
        ClaudeAgent {
            sb,
            session: session.to_string(),
            cwd: cwd.into(),
            prompt: format!("prompt-{session}"),
            transcript: sb.home.join(".claude").join("projects").join("conformance").join(format!("{session}.jsonl")),
            agent_id: None,
            env: Vec::new(),
        }
    }

    /// As a subagent with this id.
    pub fn agent_id(mut self, id: &str) -> Self {
        self.agent_id = Some(id.to_string());
        self
    }

    /// With a variable in its hook processes' environment.
    pub fn env(mut self, k: &str, v: &str) -> Self {
        self.env.push((k.to_string(), v.to_string()));
        self
    }

    fn hook(&self, payload: &Value) -> HookResult {
        let env: Vec<(&str, &str)> = self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.sb.hook_as(payload, AgentKind::ClaudeCode, &env)
    }

    fn base(&self, tool: &str, input: &Value, id: &str) -> Map<String, Value> {
        let mut p = Map::new();
        p.insert("session_id".into(), json!(self.session));
        p.insert("transcript_path".into(), json!(self.transcript.s()));
        p.insert("cwd".into(), json!(self.cwd.s()));
        p.insert("permission_mode".into(), json!("default"));
        p.insert("prompt_id".into(), json!(self.prompt));
        p.insert("tool_name".into(), json!(tool));
        p.insert("tool_input".into(), input.clone());
        p.insert("tool_use_id".into(), json!(id));
        if let Some(a) = &self.agent_id {
            p.insert("agent_id".into(), json!(a));
            p.insert("agent_type".into(), json!("general-purpose"));
        }
        p
    }

    /// A hook event other than a tool call; `extra`: more payload fields (an object, or null).
    pub fn event(&self, name: &str, extra: Value) -> HookResult {
        let mut p = Map::new();
        p.insert("session_id".into(), json!(self.session));
        p.insert("transcript_path".into(), json!(self.transcript.s()));
        p.insert("cwd".into(), json!(self.cwd.s()));
        p.insert("hook_event_name".into(), json!(name));
        if let Value::Object(x) = extra {
            p.extend(x);
        }
        if let Some(a) = &self.agent_id {
            p.insert("agent_id".into(), json!(a));
        }
        self.hook(&Value::Object(p))
    }

    pub fn start(&self) -> HookResult {
        self.event("SessionStart", json!({"source": "startup"}))
    }

    pub fn end(&self) -> HookResult {
        self.event("SessionEnd", json!({"reason": "exit"}))
    }

    pub fn stop(&self) -> HookResult {
        self.event("Stop", json!({"stop_hook_active": false}))
    }

    /// A tool call: PreToolUse; unless denied, `run` (what the tool does; returns its tool_response); PostToolUse.
    pub fn call(&self, tool: &str, input: Value, run: impl FnOnce() -> Value) -> CallResult {
        let id = format!("toolu_conf_{}_{}", std::process::id(), next_seq());
        let base = self.base(tool, &input, &id);
        let mut pre_p = base.clone();
        pre_p.insert("hook_event_name".into(), json!("PreToolUse"));
        let pre = self.hook(&Value::Object(pre_p));
        if pre.decision() == Some("deny") {
            let context = pre.context.clone();
            return CallResult { pre, post: None, context, denied: true, tool_use_id: id };
        }
        let response = run();
        let mut post_p = base;
        post_p.insert("hook_event_name".into(), json!("PostToolUse"));
        post_p.insert("tool_response".into(), response);
        post_p.insert("duration_ms".into(), json!(3));
        let post = self.hook(&Value::Object(post_p));
        let context = joined_context(&pre, &post);
        CallResult { pre, post: Some(post), context, denied: false, tool_use_id: id }
    }

    /// A call's PreToolUse alone: the call is still running (end it with [`ClaudeAgent::post`]), or Claude Code refused
    /// it after its hooks (its permission settings: no PostToolUse, PostToolUseFailure or PermissionDenied follows;
    /// the call is only listed in the batch's PostToolBatch, [`ClaudeAgent::batch`]).
    pub fn pre(&self, tool: &str, input: Value) -> (HookResult, PendingCall) {
        let id = format!("toolu_conf_{}_{}", std::process::id(), next_seq());
        let mut p = self.base(tool, &input, &id);
        p.insert("hook_event_name".into(), json!("PreToolUse"));
        (self.hook(&Value::Object(p)), PendingCall { id, tool: tool.to_string(), input })
    }

    /// The PostToolUse of a call started with [`ClaudeAgent::pre`].
    pub fn post(&self, c: &PendingCall, response: Value) -> HookResult {
        let mut p = self.base(&c.tool, &c.input, &c.id);
        p.insert("hook_event_name".into(), json!("PostToolUse"));
        p.insert("tool_response".into(), response);
        p.insert("duration_ms".into(), json!(3));
        self.hook(&Value::Object(p))
    }

    /// The end of a batch (Claude Code's PostToolBatch, before its next model request), listing its calls.
    pub fn batch(&self, calls: &[&PendingCall]) -> HookResult {
        let list: Vec<Value> = calls.iter().map(|c| json!({"tool_name": c.tool, "tool_input": c.input, "tool_use_id": c.id})).collect();
        self.event("PostToolBatch", json!({ "tool_calls": list }))
    }

    pub fn read(&self, rel: &str) -> CallResult {
        let file = self.cwd.join(rel);
        self.call("Read", json!({"file_path": file.s()}), || {
            let content = fs::read_to_string(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
            let n = line_count(&content);
            json!({"type": "text", "file": {"filePath": file.s(), "content": content, "numLines": n, "startLine": 1, "totalLines": n}})
        })
    }

    pub fn edit(&self, rel: &str, old_string: &str, new_string: &str) -> CallResult {
        let file = self.cwd.join(rel);
        let input = json!({"file_path": file.s(), "old_string": old_string, "new_string": new_string, "replace_all": false});
        self.call("Edit", input, || {
            let before = fs::read_to_string(&file).unwrap_or_else(|e| panic!("edit {}: {e}", file.display()));
            assert!(before.contains(old_string), "edit: {rel} has no {}", to_json(&json!(old_string)));
            fs::write(&file, before.replacen(old_string, new_string, 1)).expect("write");
            json!({"filePath": file.s(), "oldString": old_string, "newString": new_string, "originalFile": before,
                   "structuredPatch": [], "userModified": false, "replaceAll": false})
        })
    }

    pub fn write(&self, rel: &str, content: &str) -> CallResult {
        let file = self.cwd.join(rel);
        self.call("Write", json!({"file_path": file.s(), "content": content}), || {
            let existed = file.exists();
            fs::create_dir_all(file.parent().expect("a parent")).expect("mkdir");
            fs::write(&file, content).expect("write");
            json!({"type": if existed { "update" } else { "create" }, "filePath": file.s(), "content": content, "structuredPatch": []})
        })
    }

    pub fn grep(&self, pattern: &str) -> CallResult {
        self.call("Grep", json!({"pattern": pattern, "output_mode": "files_with_matches"}), || {
            let r = process::spawn(&argv!["git", "grep", "-l", "-e", pattern], &self.cwd, None, None);
            let filenames: Vec<String> = r.stdout.split('\n').filter(|f| !f.is_empty()).map(|f| self.cwd.join(f).s().to_string()).collect();
            let n = filenames.len();
            json!({"mode": "files_with_matches", "filenames": filenames, "numFiles": n})
        })
    }

    /// A Bash call: `run` does what the command does (e.g. a git commit), and returns its stdout.
    pub fn bash(&self, command: &str, run: impl FnOnce() -> String) -> CallResult {
        self.call("Bash", json!({"command": command, "description": command}), || {
            json!({"stdout": run(), "stderr": "", "interrupted": false, "isImage": false})
        })
    }

    /// Commit everything in the workspace, as a Bash `git commit` tool call.
    pub fn commit(&self, message: &str) -> CallResult {
        let command = format!("git add -A && git commit -m {}", to_json(&json!(message)));
        self.bash(&command, || {
            git(&self.cwd, &["add", "-A"]);
            git(&self.cwd, &["commit", "-q", "-m", message])
        })
    }
}

/// A Codex agent: exec-* tool ids, turn_id, no transcript_path, writes as apply_patch, `hook --agent codex`.
pub struct CodexAgent<'a> {
    pub sb: &'a Sandbox,
    pub session: String,
    pub cwd: PathBuf,
    pub turn: String,
}

impl<'a> CodexAgent<'a> {
    pub fn new(sb: &'a Sandbox, session: &str, cwd: impl Into<PathBuf>) -> Self {
        CodexAgent { sb, session: session.to_string(), cwd: cwd.into(), turn: format!("turn-{session}") }
    }

    pub fn event(&self, name: &str, extra: Value) -> HookResult {
        let mut p = Map::new();
        p.insert("session_id".into(), json!(self.session));
        p.insert("cwd".into(), json!(self.cwd.s()));
        p.insert("hook_event_name".into(), json!(name));
        p.insert("transcript_path".into(), Value::Null);
        p.insert("model".into(), json!("gpt-codex"));
        if let Value::Object(x) = extra {
            p.extend(x);
        }
        self.sb.hook_as(&Value::Object(p), AgentKind::Codex, &[])
    }

    pub fn start(&self) -> HookResult {
        self.event("SessionStart", json!({"source": "startup"}))
    }

    /// A tool call: PreToolUse; unless denied, `run` (its tool_response); PostToolUse.
    pub fn call(&self, tool: &str, input: Value, run: impl FnOnce() -> Value) -> CallResult {
        let id = format!("exec-{}-{}", std::process::id(), next_seq());
        let base = json!({
            "session_id": self.session, "cwd": self.cwd.s(), "tool_name": tool, "tool_input": input, "tool_use_id": id,
            "turn_id": self.turn, "model": "gpt-codex", "permission_mode": "default", "transcript_path": null,
        });
        let mut pre_p = base.clone();
        pre_p["hook_event_name"] = json!("PreToolUse");
        let pre = self.sb.hook_as(&pre_p, AgentKind::Codex, &[]);
        if pre.decision() == Some("deny") {
            let context = pre.context.clone();
            return CallResult { pre, post: None, context, denied: true, tool_use_id: id };
        }
        let response = run();
        let mut post_p = base;
        post_p["hook_event_name"] = json!("PostToolUse");
        post_p["tool_response"] = response;
        let post = self.sb.hook_as(&post_p, AgentKind::Codex, &[]);
        let context = joined_context(&pre, &post);
        CallResult { pre, post: Some(post), context, denied: false, tool_use_id: id }
    }

    /// A shell command (Codex reads files with `cat`, `sed -n`, …): the response is the formatted output.
    pub fn shell(&self, command: &str, run: impl FnOnce() -> String) -> CallResult {
        self.call("Bash", json!({"command": command}), || json!(format!("Exit code: 0\nWall time: 0 seconds\nOutput:\n{}", run())))
    }

    pub fn cat(&self, rel: &str) -> CallResult {
        let file = self.cwd.join(rel);
        self.shell(&format!("cat {rel}"), || fs::read_to_string(&file).unwrap_or_else(|e| panic!("cat {}: {e}", file.display())))
    }

    /// Replace `old_text` with `new_text` in a file, as an apply_patch call with an Update File hunk.
    pub fn patch(&self, rel: &str, old_text: &str, new_text: &str) -> CallResult {
        let file = self.cwd.join(rel);
        let lines = |t: &str, sign: char| -> Vec<String> {
            t.strip_suffix('\n').unwrap_or(t).split('\n').map(|l| format!("{sign}{l}")).collect()
        };
        let mut text = vec!["*** Begin Patch".to_string(), format!("*** Update File: {}", file.s()), "@@".to_string()];
        text.extend(lines(old_text, '-'));
        text.extend(lines(new_text, '+'));
        text.push("*** End Patch".to_string());
        self.call("apply_patch", json!({"command": text.join("\n")}), || {
            let before = fs::read_to_string(&file).unwrap_or_else(|e| panic!("patch {}: {e}", file.display()));
            assert!(before.contains(old_text), "patch: {rel} has no {}", to_json(&json!(old_text)));
            fs::write(&file, before.replacen(old_text, new_text, 1)).expect("write");
            json!(format!("Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\nM {}\n", file.s()))
        })
    }
}

/// Findings of a `check --json` report (one or more pieces of work), flattened.
pub fn findings_of(report: &Value) -> Vec<Value> {
    let list: Vec<&Value> = match report {
        Value::Array(a) => a.iter().collect(),
        r => match r.get("transactions").and_then(Value::as_array) {
            Some(t) => t.iter().collect(),
            None => vec![r],
        },
    };
    list.into_iter().flat_map(|t| t.get("findings").and_then(Value::as_array).cloned().unwrap_or_default()).collect()
}
