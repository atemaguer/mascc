//! The board's harness (spec/board.md): `mascc board serve` for one project in a temporary directory with no git
//! repository ([`BoardServer`]), a client of mascc.board.v1 generated from proto/mascc/board/v1 by this crate's build
//! script ([`Board`]), its callers (the person who runs the server, and agent profiles of that person, §9.1, §9.2),
//! and the explicit skip of every board test while the service is not built ([`board_or_skip!`]).
//!
//! Locally every caller is the server's OS user (§9.2): the person, without a profile; an agent is a profile of it,
//! named in the connection options (`mascc-board-options-bin`, §10.3). Tokens are step 5: the harness needs none.
//!
//! **Skips.** Until `mascc board serve` exists, every board test returns at its first line and counts as a skip; when
//! the test process exits it prints one line per reason to stderr: `board: 37 tests skipped, service not built (...)`.
//! That is the only skip: once `board serve` exists every part of §1.3 is built, so a server that lacks a part a
//! test needs (`Open`'s `parts`) fails that test. `MASCC_TEST_BOARD=require` turns the skip into a failure too (for
//! a build that must have the service).
//!
//! **The command line** (spec/board.md §10.2): the harness runs `mascc board serve --project <project> --test` with
//! `MASCC_HOME=<tmp>/home` and connects to `<home>/boards/<project>/board.sock`. `MASCC_TEST_BOARD_SERVE_ARGS` replaces
//! the arguments after `board serve` (`{project}` is replaced by the project's name).
//!
//! **On Postgres.** With `MASCC_TEST_POSTGRES_URL` set (and this crate's feature `postgres`), every server runs with
//! `MASCC_BOARD_DATABASE=<that URL>?schema=<one per MASCC_HOME>` (§10.2): the store is that schema, not
//! `board.db`; a restart keeps it, a second project on the same home shares it (one database, one tenant counter,
//! §8.1), and it is dropped when the test ends. The mascc under test must be built with its feature `postgres`.
//!
//! **The test clock** (§10.2 "Test controls"): with `--test` a call may carry `mascc-board-test-advance-ms` (move the
//! board's clock forward; what falls due is done first) and `mascc-board-test-compact` (compact the log up to a
//! cursor). [`Board::advance`] and [`Board::compact`] send them on an `Open`; so leases, `max_claim_ms`, brake windows,
//! the duplicate window and compaction are tested without waiting for them.

use prost::Message;
use std::collections::BTreeMap;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The mascc.board.v1 messages and the client stub, generated from proto/mascc/board/v1.
#[allow(clippy::all, clippy::pedantic)]
pub mod pb {
    tonic::include_proto!("mascc.board.v1");
}

pub use pb::TaskState as State;

/// The metadata entry that carries a connection's options (§10.3).
pub const OPTIONS_METADATA: &str = "mascc-board-options-bin";
/// The type URL of a failed call's detail (§11).
pub const ERROR_TYPE_URL: &str = "type.googleapis.com/mascc.board.v1.BoardError";
/// `require`: a skipped board test fails instead.
pub const REQUIRE: &str = "MASCC_TEST_BOARD";
/// The arguments after `mascc board serve` (default `--project {project}`).
pub const SERVE_ARGS: &str = "MASCC_TEST_BOARD_SERVE_ARGS";
/// The test database: when set, every server keeps its boards there (a schema per `MASCC_HOME`).
pub const DATABASE: &str = "MASCC_TEST_POSTGRES_URL";
/// The project a test's server serves.
pub const PROJECT: &str = "conf";
/// The parts of §1.3, by the names `Open` lists them with.
pub const PARTS: &[&str] = &["core", "tasks", "inbox", "direct", "grants", "keys"];

// The test controls (`TEST_ADVANCE_MS`, `TEST_COMPACT`) and the event types (`ev::CHANNEL_CREATED`, ...), read from
// spec/board.md §10.2 and §8.2 by the build script.
include!(concat!(env!("OUT_DIR"), "/board_spec.rs"));

// ---------------------------------------------------------------- skips

/// Skip the test (return from it) unless a board server with these parts runs; else the server, started.
/// `board_or_skip!()` needs the core; `board_or_skip!("tasks")`, `board_or_skip!("tasks", "inbox")` more.
#[macro_export]
macro_rules! board_or_skip {
    () => {
        $crate::board_or_skip!("core")
    };
    ($($part:literal),+) => {
        match $crate::board::BoardServer::for_test(&[$($part),+]) {
            Some(b) => b,
            None => return,
        }
    };
}

static SKIPS: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

extern "C" {
    fn atexit(f: extern "C" fn()) -> i32;
}

extern "C" fn report_skips() {
    if let Ok(skips) = SKIPS.lock() {
        for (why, n) in skips.iter() {
            eprintln!("board: {n} test{} skipped, {why}", if *n == 1 { "" } else { "s" });
        }
    }
}

/// Count a skip of the running test (and print why, once per reason, for `--nocapture` runs).
pub fn skip(why: &str) {
    let test = std::thread::current().name().unwrap_or("?").to_string();
    if std::env::var(REQUIRE).as_deref() == Ok("require") {
        panic!("{test}: {why} (and {REQUIRE}=require)");
    }
    let mut skips = SKIPS.lock().unwrap_or_else(|e| e.into_inner());
    if skips.is_empty() {
        // SAFETY: registers a plain function to run at exit.
        unsafe { atexit(report_skips) };
    }
    let n = skips.entry(why.to_string()).or_insert(0);
    *n += 1;
    if *n == 1 {
        eprintln!("board: skipping, {why}");
    }
    eprintln!("board: skipped {test}");
}

/// Does this mascc have `board serve`? Asked once per test process: `mascc board serve --help` in a temporary
/// directory exits 0 (or keeps running: it serves). Err: the line to skip with.
pub fn serve_built() -> Result<(), String> {
    static BUILT: OnceLock<Result<(), String>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let bin = crate::mascc_bin();
            let tmp = tempdir();
            let env = server_env(tmp.path(), &tmp.path().join("home"));
            let mut child = command(&bin, tmp.path(), &env)
                .args(["board", "serve", "--help"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap_or_else(|e| panic!("cannot run {} (build it: cargo build --release, or set MASCC_BIN): {e}", bin.join(" ")));
            let until = Instant::now() + Duration::from_secs(10);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => return Ok(()),
                    Ok(Some(status)) => {
                        let mut err = String::new();
                        if let Some(mut e) = child.stderr.take() {
                            let _ = std::io::Read::read_to_string(&mut e, &mut err);
                        }
                        let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
                        return Err(format!("service not built (`mascc board serve --help` exits {}: {first})", status.code().unwrap_or(-1)));
                    }
                    Ok(None) if Instant::now() > until => {
                        // It did not exit on --help: it is serving, so the command exists.
                        let _ = child.kill();
                        let _ = child.wait();
                        return Ok(());
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    Err(e) => return Err(format!("service not built (cannot wait for `mascc board serve --help`: {e})")),
                }
            }
        })
        .clone()
}

// ---------------------------------------------------------------- the server

fn tempdir() -> tempfile::TempDir {
    // Under /tmp, with a short random name: the socket's path must fit in a socket address (104 bytes on macOS).
    tempfile::Builder::new().prefix("mcb-").tempdir_in("/tmp").expect("a temporary directory")
}

/// The test database's URL when the board tests run on Postgres (`MASCC_TEST_POSTGRES_URL`), else None.
pub fn database() -> Option<String> {
    let url = std::env::var(DATABASE).ok().map(|u| u.trim().to_string()).filter(|u| !u.is_empty())?;
    if !cfg!(feature = "postgres") {
        panic!("{DATABASE} is set, but this harness is built without its feature `postgres` (it could not drop the schemas it makes): run with --features postgres");
    }
    Some(url)
}

/// The schema of a home's boards on the test database: `mcb_` and the home's temporary directory's name.
fn schema_for(home: &Path) -> String {
    let dir = home.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tail: String = dir.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect();
    format!("mcb_{}_{tail}", std::process::id())
}

/// `url` naming `schema` (mascc's own `schema` parameter, §10.2).
fn with_schema(url: &str, schema: &str) -> String {
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        format!("{url}{}schema={schema}", if url.contains('?') { '&' } else { '?' })
    } else {
        format!("{url} schema={schema}")
    }
}

/// A home's schema on the test database, dropped (with everything in it) when the test ends.
struct Schema {
    url: String,
    name: String,
}

impl Drop for Schema {
    fn drop(&mut self) {
        #[cfg(feature = "postgres")]
        if let Ok(mut c) = postgres::Client::connect(&self.url, postgres::NoTls) {
            let _ = c.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{}\" CASCADE", self.name));
        }
        let _ = (&self.url, &self.name);
    }
}

fn server_env(base: &Path, home: &Path) -> BTreeMap<String, String> {
    let mut env = crate::process::current_env();
    for k in crate::names::mascc_env_vars().into_iter().chain(crate::names::FOREIGN_ENV_VARS.iter().copied()).chain(["MASCC_BIN"]) {
        env.remove(k);
    }
    env.retain(|k, _| !k.starts_with("MASCC_"));
    let user_home = base.join("user");
    let _ = std::fs::create_dir_all(&user_home);
    env.insert("HOME".into(), user_home.to_string_lossy().into_owned());
    env.insert("MASCC_HOME".into(), home.to_string_lossy().into_owned());
    env.insert("NO_COLOR".into(), "1".into());
    env.insert("PATH".into(), crate::safe_path().into());
    env.insert("MASCC_DAEMON".into(), "off".into());
    // No repository above the server's directory is ever found.
    env.insert("GIT_CEILING_DIRECTORIES".into(), base.to_string_lossy().into_owned());
    if let Some(url) = database() {
        env.insert("MASCC_BOARD_DATABASE".into(), with_schema(&url, &schema_for(home)));
    }
    env
}

fn command(bin: &[String], cwd: &Path, env: &BTreeMap<String, String>) -> Command {
    let (cmd, pre) = bin.split_first().expect("a mascc command line");
    let mut c = Command::new(cmd);
    c.args(pre).current_dir(cwd).env_clear().envs(env).stdin(Stdio::null());
    c
}

/// `mascc board serve` for one project, in a temporary directory with no git repository; stopped when dropped.
pub struct BoardServer {
    child: Child,
    /// The temporary directory (its `home` is `MASCC_HOME`); held by the first server of a home.
    _dir: Option<tempfile::TempDir>,
    /// On Postgres: the home's schema, dropped after the server (held, like `_dir`, by the first server of a home).
    _schema: Option<Schema>,
    /// The server's working directory: empty, in no repository.
    pub cwd: PathBuf,
    /// `MASCC_HOME`.
    pub home: PathBuf,
    pub project: String,
    /// The socket it serves on.
    pub socket: PathBuf,
    /// Its stderr.
    pub log: PathBuf,
}

impl BoardServer {
    /// The server for a test that needs `parts` (§1.3): None (and the skip counted) when the service is not built.
    /// A served board that lacks one of `parts` fails the test.
    pub fn for_test(parts: &[&str]) -> Option<BoardServer> {
        if let Err(why) = serve_built() {
            skip(&why);
            return None;
        }
        let s = BoardServer::start(PROJECT);
        let open = s.person().open.clone();
        // Open lists the parts built, always at least core (§1.3).
        assert!(open.parts.iter().any(|p| p == "core"), "Open lists its parts, at least `core` (board.md §1.3): {:?}", open.parts);
        if let Some(p) = parts.iter().find(|p| !open.parts.iter().any(|q| q == *p)) {
            panic!("`mascc board serve` lacks part `{p}` (Open lists {:?}; board.md §1.3)", open.parts);
        }
        Some(s)
    }

    /// Start a server for `project` in a new temporary directory, with the test controls (`--test`, §10.2), and wait
    /// until it answers `Open`.
    pub fn start(project: &str) -> BoardServer {
        let dir = tempdir();
        let base = dir.path().to_path_buf();
        let home = base.join("home");
        let schema = database().map(|url| Schema { url, name: schema_for(&home) });
        let mut s = BoardServer::start_at(&base, &home, project, Some(dir), &[], true);
        s._schema = schema;
        s
    }

    /// Stop this server and start it again on the same store without `--test`: the test controls are refused.
    pub fn restart_without_test_controls(self) -> BoardServer {
        let (home, project, cwd) = (self.home.clone(), self.project.clone(), self.cwd.clone());
        let mut me = self;
        let dir = me._dir.take();
        let schema = me._schema.take();
        drop(me);
        let mut s = BoardServer::start_at(cwd.parent().expect("a base"), &home, &project, dir, &[], false);
        s._schema = schema;
        s
    }

    /// Another server on the same `MASCC_HOME`, for another project (§2.1: the project names the local store).
    pub fn start_project(&self, project: &str) -> BoardServer {
        let base = self.home.parent().expect("the temporary directory").join(format!("srv-{project}"));
        BoardServer::start_at(&base, &self.home, project, None, &[], true)
    }

    /// Stop this server and start it again on the same store (the same home and project). `env`: more environment.
    pub fn restart(self, env: &[(&str, &str)]) -> BoardServer {
        let (home, project, cwd) = (self.home.clone(), self.project.clone(), self.cwd.clone());
        let mut me = self;
        let dir = me._dir.take();
        let schema = me._schema.take();
        drop(me);
        let mut s = BoardServer::start_at(cwd.parent().expect("a base"), &home, &project, dir, env, true);
        s._schema = schema;
        s
    }

    /// Stop this server and start it again on the same store without `--test` and with `more` arguments (`--listen
    /// <host>:<port>`, §10.2), waiting until it answers on its socket.
    pub fn restart_with(self, more: &[&str]) -> BoardServer {
        let (home, project, cwd) = (self.home.clone(), self.project.clone(), self.cwd.clone());
        let mut me = self;
        let dir = me._dir.take();
        let schema = me._schema.take();
        drop(me);
        let mut s = BoardServer::start_args(cwd.parent().expect("a base"), &home, &project, dir, &[], false, more);
        s._schema = schema;
        s
    }

    fn start_at(base: &Path, home: &Path, project: &str, dir: Option<tempfile::TempDir>, extra: &[(&str, &str)], test: bool) -> BoardServer {
        BoardServer::start_args(base, home, project, dir, extra, test, &[])
    }

    fn start_args(base: &Path, home: &Path, project: &str, dir: Option<tempfile::TempDir>, extra: &[(&str, &str)], test: bool, more: &[&str]) -> BoardServer {
        let cwd = base.join("work");
        std::fs::create_dir_all(&cwd).expect("the server's directory");
        std::fs::create_dir_all(home).expect("MASCC_HOME");
        let log = base.join(format!("serve-{}.log", std::process::id()));
        let mut env = server_env(base, home);
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let args: Vec<String> = match std::env::var(SERVE_ARGS) {
            Ok(a) if !a.trim().is_empty() => {
                a.split_whitespace().map(|w| w.replace("{project}", project)).filter(|w| test || w != "--test").collect()
            }
            _ if test => vec!["--project".into(), project.into(), "--test".into()],
            _ => vec!["--project".into(), project.into()],
        };
        let child = command(&crate::mascc_bin(), &cwd, &env)
            .args(["board", "serve"])
            .args(&args)
            .args(more)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).expect("the server's log"))
            .spawn()
            .expect("start mascc board serve");
        let mut s = BoardServer { child, _dir: dir, _schema: None, cwd, home: home.to_path_buf(), project: project.into(), socket: PathBuf::new(), log };
        s.socket = s.wait_answering(Duration::from_secs(20));
        s
    }

    fn wait_answering(&mut self, limit: Duration) -> PathBuf {
        // §10.2: the socket is `<home>/boards/<project>/board.sock`.
        let sock = self.home.join("boards").join(&self.project).join("board.sock");
        let until = Instant::now() + limit;
        while Instant::now() < until {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("mascc board serve exited ({status}) before it answered:\n{}", self.log_text());
            }
            if std::fs::symlink_metadata(&sock).is_ok_and(|m| m.file_type().is_socket()) {
                if let Ok(c) = Board::try_connect(&sock, None) {
                    if c.call(|mut s| async move { s.open(pb::OpenRequest::default()).await }).is_ok() {
                        return sock;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("mascc board serve did not answer on {} within {limit:?} (board.md §10.2):\n{}", sock.display(), self.log_text());
    }


    /// Run `mascc <args>` as the server's own machine would (its `MASCC_HOME`, its environment, in its directory, which
    /// is in no repository): `board token`, `board serve --key-init`.
    pub fn cli(&self, args: &[&str]) -> std::process::Output {
        let base = self.cwd.parent().expect("a base");
        command(&crate::mascc_bin(), &self.cwd, &server_env(base, &self.home)).args(args).output().expect("run mascc")
    }

    /// Start `mascc <args>` as [`BoardServer::cli`] runs it, without waiting: its stdout and stderr piped, to be
    /// collected with `wait_with_output` (a command that should outlive a restart of this server).
    pub fn cli_spawn(&self, args: &[&str]) -> std::process::Child {
        let base = self.cwd.parent().expect("a base");
        command(&crate::mascc_bin(), &self.cwd, &server_env(base, &self.home))
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("start mascc")
    }

    /// The server's stderr so far.
    pub fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The store of §1.2: `<home>/boards/<project>/board.db` (not made when the server keeps its boards in a database:
    /// [`database`]).
    pub fn store(&self) -> PathBuf {
        self.home.join("boards").join(&self.project).join("board.db")
    }

    /// A client with these options, after `Open` (which must succeed).
    pub fn client(&self, options: pb::BoardOptions) -> Board {
        Board::connect(&self.socket, Some(options)).unwrap_or_else(|e| panic!("Open: {e:?}\n{}", self.log_text()))
    }

    /// The person who runs the server: the OS user, no profile (§9.2); its items are at the `person` tier.
    pub fn person(&self) -> Board {
        Board::connect(&self.socket, None).unwrap_or_else(|e| panic!("Open: {e:?}\n{}", self.log_text()))
    }

    /// An agent: a profile of the person (`<profile> via <user>`), at the `agent` tier.
    pub fn agent(&self, profile: &str) -> Board {
        self.client(pb::BoardOptions { profile: Some(profile.into()), client: "mascc-conformance".into(), ..Default::default() })
    }

    /// A client of another board of the served project.
    pub fn on_board(&self, board: &str, profile: Option<&str>) -> Result<Board, Fail> {
        let o = pb::BoardOptions { board: Some(board.into()), profile: profile.map(Into::into), ..Default::default() };
        Board::connect(&self.socket, Some(o))
    }

    /// Send SIGTERM and wait for the exit.
    pub fn stop(mut self) -> Option<i32> {
        // SAFETY: a signal to our own child.
        unsafe { kill(self.child.id() as i32, 15) };
        self.child.wait().ok().and_then(|s| s.code())
    }
}

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

impl Drop for BoardServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------- errors

/// A failed call: its gRPC code and its board error (§11). A status without the detail is the transport's: code
/// "transport".
#[derive(Debug, Clone)]
pub struct Fail {
    pub status: tonic::Code,
    pub error: Box<pb::BoardError>,
}

impl Fail {
    pub fn code(&self) -> &str {
        &self.error.code
    }
    pub fn reason(&self) -> &str {
        &self.error.reason
    }
}

pub fn fail_of(s: &tonic::Status) -> Fail {
    let detail = crate::rpc::Status::decode(s.details())
        .ok()
        .and_then(|st| st.details.into_iter().find(|a| a.type_url == ERROR_TYPE_URL))
        .and_then(|a| pb::BoardError::decode(a.value.as_slice()).ok());
    let error = detail.unwrap_or_else(|| pb::BoardError { code: "transport".into(), message: format!("{s:?}"), ..Default::default() });
    Fail { status: s.code(), error: Box::new(error) }
}

/// The gRPC status each code is sent with (§11).
pub fn status_of(code: &str) -> Option<tonic::Code> {
    use tonic::Code as C;
    Some(match code {
        "invalid" => C::InvalidArgument,
        "not-found" => C::NotFound,
        "conflict" => C::Aborted,
        "claim-lost" | "not-claimable" | "wrong-state" | "terminal" | "cycle" => C::FailedPrecondition,
        "compacted" => C::OutOfRange,
        "unauthenticated" => C::Unauthenticated,
        "forbidden" => C::PermissionDenied,
        "exhausted" => C::ResourceExhausted,
        "unsupported" => C::Unimplemented,
        "unavailable" => C::Unavailable,
        "internal" => C::Internal,
        _ => return None,
    })
}

/// The call failed with `code` and (when not empty) `reason`, with the gRPC status §11 gives the code, and with a
/// `next` step. Returns the failure.
#[track_caller]
pub fn assert_fails<T: std::fmt::Debug>(r: Result<T, Fail>, code: &str, reason: &str) -> Fail {
    let f = match r {
        Ok(v) => panic!("expected {code} ({reason}), got success: {v:?}"),
        Err(f) => f,
    };
    assert_eq!(f.code(), code, "the error code (expected reason {reason:?}): {f:?}");
    if !reason.is_empty() {
        assert_eq!(f.reason(), reason, "the reason of {code}: {f:?}");
    }
    assert_eq!(Some(f.status), status_of(code), "the gRPC status of {code} (board.md §11): {f:?}");
    assert!(!f.error.next.trim().is_empty(), "every error says what to do next (board.md §11): {f:?}");
    f
}

// ---------------------------------------------------------------- the client

#[derive(Clone)]
pub struct WithOptions(Option<Vec<u8>>);

impl tonic::service::Interceptor for WithOptions {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        if let Some(b) = &self.0 {
            req.metadata_mut().insert_bin(OPTIONS_METADATA, tonic::metadata::MetadataValue::from_bytes(b));
        }
        Ok(req)
    }
}

pub type Stub = pb::board_client::BoardClient<tonic::codegen::InterceptedService<tonic::transport::Channel, WithOptions>>;

/// A connection to a board, synchronous (each call runs on the connection's own runtime), carrying its options on
/// every call, opened (`Open` succeeded: `open` is its answer).
pub struct Board {
    pub rt: tokio::runtime::Runtime,
    pub stub: Stub,
    pub options: Option<pb::BoardOptions>,
    pub open: pb::OpenResponse,
}

impl Board {
    /// Connect with these options (None: no metadata), without calling Open.
    pub fn try_connect(socket: &Path, options: Option<pb::BoardOptions>) -> Result<Board, String> {
        Board::try_connect_with(socket, options, None)
    }

    /// Connect with an HTTP/2 flow-control window of `window` bytes (per stream and connection): a client that reads
    /// its streams slowly, as the server sees it, once that much is unread. Calls Open.
    pub fn connect_window(socket: &Path, window: u32) -> Board {
        let mut b = Board::try_connect_with(socket, None, Some(window)).unwrap_or_else(|e| panic!("connect: {e}"));
        b.open = b.ok("Open", |mut c| async move { c.open(pb::OpenRequest::default()).await });
        b
    }

    fn try_connect_with(socket: &Path, options: Option<pb::BoardOptions>, window: Option<u32>) -> Result<Board, String> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().map_err(|e| e.to_string())?;
        let path = socket.to_path_buf();
        let channel = rt
            .block_on(async move {
                tonic::transport::Endpoint::from_static("http://board.conformance.invalid")
                    .connect_timeout(Duration::from_secs(2))
                    .initial_stream_window_size(window)
                    .initial_connection_window_size(window)
                    .connect_with_connector(tower::service_fn(move |_: tonic::codegen::http::Uri| {
                        let path = path.clone();
                        async move {
                            let s = crate::connect_socket(&path)?;
                            s.set_nonblocking(true)?;
                            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tokio::net::UnixStream::from_std(s)?))
                        }
                    }))
                    .await
            })
            .map_err(|e| format!("{e:?}"))?;
        let stub = pb::board_client::BoardClient::with_interceptor(channel, WithOptions(options.as_ref().map(|o| o.encode_to_vec())));
        Ok(Board { rt, stub, options, open: Default::default() })
    }

    /// Connect and call `Open` with the same options (§10.3).
    pub fn connect(socket: &Path, options: Option<pb::BoardOptions>) -> Result<Board, Fail> {
        let mut b = Board::try_connect(socket, options.clone()).map_err(|e| Fail {
            status: tonic::Code::Unavailable,
            error: Box::new(pb::BoardError { code: "transport".into(), message: e, ..Default::default() }),
        })?;
        let req = pb::OpenRequest { options };
        b.open = b.call(|mut c| async move { c.open(req).await })?;
        Ok(b)
    }

    /// One call: its response, or the failure with its board error.
    pub fn call<T, F, Fut>(&self, f: F) -> Result<T, Fail>
    where
        F: FnOnce(Stub) -> Fut,
        Fut: std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    {
        self.rt.block_on(f(self.stub.clone())).map(tonic::Response::into_inner).map_err(|s| fail_of(&s))
    }

    /// One call that must succeed.
    #[track_caller]
    pub fn ok<T, F, Fut>(&self, what: &str, f: F) -> T
    where
        F: FnOnce(Stub) -> Fut,
        Fut: std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    {
        self.call(f).unwrap_or_else(|e| panic!("{what} as {}: {e:?}", self.name()))
    }

    /// Who the server takes this caller to be.
    pub fn actor(&self) -> pb::Actor {
        self.open.caller.clone().expect("Open names the caller")
    }

    /// The caller's name: `ada`, or `fx via ada` (§1.4).
    pub fn name(&self) -> String {
        self.open.caller.as_ref().map(actor_name).unwrap_or_default()
    }

    pub fn limits(&self) -> pb::Limits {
        self.open.limits.unwrap_or_default()
    }

    /// An `Open` carrying one test control (§10.2): the server applies it before the call.
    pub fn control(&self, key: &'static str, value: &str) -> Result<pb::OpenResponse, Fail> {
        let mut req = tonic::Request::new(pb::OpenRequest { options: self.options.clone() });
        req.metadata_mut().insert(key, value.parse().expect("an ASCII metadata value"));
        self.call(|mut c| async move { c.open(req).await })
    }

    /// Move the board's clock `ms` forward (§10.2): what falls due by then is done before this returns.
    #[track_caller]
    pub fn advance(&self, ms: i64) {
        if let Err(f) = self.control(TEST_ADVANCE_MS, &ms.to_string()) {
            panic!("advance the test clock by {ms} ms (board.md §10.2; the server runs with --test): {f:?}");
        }
    }

    /// Compact the log up to `cursor` (§10.2, §8.3).
    #[track_caller]
    pub fn compact(&self, cursor: &str) {
        if let Err(f) = self.control(TEST_COMPACT, cursor) {
            panic!("compact the log (board.md §10.2; the server runs with --test): {f:?}");
        }
    }

    /// The tenant's current cursor and revision, by a fresh `Open`.
    pub fn now(&self) -> pb::ResponseHeader {
        let req = pb::OpenRequest { options: self.options.clone() };
        self.ok("Open", |mut c| async move { c.open(req).await }).header.unwrap_or_default()
    }

    // ---- items

    pub fn post(&self, channel: &str, item: pb::ItemDraft) -> Result<pb::PostResponse, Fail> {
        self.post_req(pb::PostRequest { channel: channel.into(), item: Some(item), ..Default::default() })
    }

    pub fn post_req(&self, req: pb::PostRequest) -> Result<pb::PostResponse, Fail> {
        self.call(|mut c| async move { c.post(req).await })
    }

    /// Post a note and return the item.
    #[track_caller]
    pub fn say(&self, channel: &str, text: &str) -> pb::Item {
        self.post(channel, note(text)).unwrap_or_else(|e| panic!("Post as {}: {e:?}", self.name())).item.expect("the item")
    }

    pub fn reply(&self, to_item: &str, item: pb::ItemDraft) -> Result<pb::ReplyResponse, Fail> {
        self.reply_req(pb::ReplyRequest { to_item: to_item.into(), item: Some(item), ..Default::default() })
    }

    pub fn reply_req(&self, req: pb::ReplyRequest) -> Result<pb::ReplyResponse, Fail> {
        self.call(|mut c| async move { c.reply(req).await })
    }

    /// Reply with a note and return the item.
    #[track_caller]
    pub fn answer(&self, to_item: &str, text: &str) -> pb::Item {
        self.reply(to_item, note(text)).unwrap_or_else(|e| panic!("Reply as {}: {e:?}", self.name())).item.expect("the item")
    }

    pub fn read(&self, req: pb::ReadRequest) -> Result<pb::ReadResponse, Fail> {
        self.call(|mut c| async move { c.read(req).await })
    }

    /// The newest items of a channel (at most 500), in seq order.
    #[track_caller]
    pub fn channel_items(&self, channel: &str) -> Vec<pb::Item> {
        let req = pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel(channel.into())), limit: Some(500), ..Default::default() };
        self.read(req).unwrap_or_else(|e| panic!("Read {channel}: {e:?}")).items
    }

    /// The items of a thread (at most 500), in seq order.
    #[track_caller]
    pub fn thread_items(&self, thread: &str) -> Vec<pb::Item> {
        let req = pb::ReadRequest { scope: Some(pb::read_request::Scope::Thread(thread.into())), limit: Some(500), ..Default::default() };
        self.read(req).unwrap_or_else(|e| panic!("Read thread {thread}: {e:?}")).items
    }

    /// A root item as it is now (a task's root has its task), read through its thread.
    #[track_caller]
    pub fn root(&self, id: &str) -> pb::Item {
        self.thread_items(id).into_iter().find(|i| i.id == id).unwrap_or_else(|| panic!("no root {id} in its thread"))
    }

    /// A task as it is now.
    #[track_caller]
    pub fn task(&self, id: &str) -> pb::Task {
        self.root(id).task.unwrap_or_else(|| panic!("{id} is not a task"))
    }

    pub fn label(&self, req: pb::LabelRequest) -> Result<pb::LabelResponse, Fail> {
        self.call(|mut c| async move { c.label(req).await })
    }

    pub fn edit(&self, req: pb::EditRequest) -> Result<pb::EditResponse, Fail> {
        self.call(|mut c| async move { c.edit(req).await })
    }

    pub fn delete(&self, item: &str, if_revision: Option<i64>) -> Result<pb::DeleteResponse, Fail> {
        let req = pb::DeleteRequest { item: item.into(), if_revision };
        self.call(|mut c| async move { c.delete(req).await })
    }

    pub fn react(&self, item: &str, reaction: &str, remove: bool) -> Result<pb::ReactResponse, Fail> {
        let req = pb::ReactRequest { item: item.into(), reaction: reaction.into(), remove };
        self.call(|mut c| async move { c.react(req).await })
    }

    // ---- schemas

    pub fn register_schema(&self, name: &str, version: i32, document: serde_json::Value) -> Result<pb::RegisterSchemaResponse, Fail> {
        let req = pb::RegisterSchemaRequest { name: name.into(), version, document: Some(json_struct(&document)), idempotency_key: String::new() };
        self.call(|mut c| async move { c.register_schema(req).await })
    }

    // ---- tasks

    pub fn create_task(&self, channel: &str, task: pb::TaskDraft) -> Result<pb::CreateTaskResponse, Fail> {
        let req = pb::CreateTaskRequest { channel: channel.into(), task: Some(task), idempotency_key: String::new() };
        self.call(|mut c| async move { c.create_task(req).await })
    }

    /// Create a task with this title (and these prerequisites) and return its root item.
    #[track_caller]
    pub fn new_task(&self, channel: &str, title: &str, needs: &[&str]) -> pb::Item {
        let d = pb::TaskDraft { needs: needs.iter().map(|s| s.to_string()).collect(), ..task_draft(title) };
        self.create_task(channel, d).unwrap_or_else(|e| panic!("CreateTask {title} as {}: {e:?}", self.name())).task.expect("the task")
    }

    pub fn plan(&self, req: pb::PlanTasksRequest) -> Result<pb::PlanTasksResponse, Fail> {
        self.call(|mut c| async move { c.plan_tasks(req).await })
    }

    pub fn list_tasks(&self, req: pb::ListTasksRequest) -> Result<pb::ListTasksResponse, Fail> {
        self.call(|mut c| async move { c.list_tasks(req).await })
    }

    pub fn ready_tasks(&self, channel: &str) -> Vec<pb::Item> {
        let req = pb::ReadyTasksRequest { channel: channel.into(), ..Default::default() };
        self.ok("ReadyTasks", |mut c| async move { c.ready_tasks(req).await }).tasks
    }

    pub fn claim_req(&self, req: pb::ClaimTaskRequest) -> Result<pb::ClaimTaskResponse, Fail> {
        self.call(|mut c| async move { c.claim_task(req).await })
    }

    /// Claim this task (with this lease, else the board's default).
    pub fn claim(&self, task: &str, lease_ms: Option<i64>) -> Result<pb::ClaimTaskResponse, Fail> {
        self.claim_req(pb::ClaimTaskRequest { which: Some(pb::claim_task_request::Which::Task(task.into())), lease_ms, ..Default::default() })
    }

    /// Claim this task; return the claim.
    #[track_caller]
    pub fn hold(&self, task: &str) -> pb::Claim {
        self.claim(task, None).unwrap_or_else(|e| panic!("ClaimTask {task} as {}: {e:?}", self.name())).claim.expect("the claim")
    }

    pub fn renew(&self, req: pb::RenewClaimRequest) -> Result<pb::RenewClaimResponse, Fail> {
        self.call(|mut c| async move { c.renew_claim(req).await })
    }

    pub fn release(&self, task: &str, token: i64) -> Result<pb::ReleaseClaimResponse, Fail> {
        let req = pb::ReleaseClaimRequest { task: task.into(), claim_token: token, reason: None, ..Default::default() };
        self.call(|mut c| async move { c.release_claim(req).await })
    }

    pub fn block(&self, req: pb::BlockTaskRequest) -> Result<pb::BlockTaskResponse, Fail> {
        self.call(|mut c| async move { c.block_task(req).await })
    }

    pub fn unblock(&self, task: &str, token: i64) -> Result<pb::UnblockTaskResponse, Fail> {
        let req = pb::UnblockTaskRequest { task: task.into(), claim_token: token };
        self.call(|mut c| async move { c.unblock_task(req).await })
    }

    /// Complete a task: as its holder with `token`, or (None) as its owner or with `assign`.
    pub fn complete(&self, task: &str, token: Option<i64>) -> Result<pb::CompleteTaskResponse, Fail> {
        let req = pb::CompleteTaskRequest {
            task: task.into(),
            claim_token: token,
            result: Some(pb::TaskResult { text: "done".into(), ..Default::default() }),
            if_revision: None,
        };
        self.call(|mut c| async move { c.complete_task(req).await })
    }

    pub fn fail_task(&self, task: &str, token: Option<i64>) -> Result<pb::FailTaskResponse, Fail> {
        let req = pb::FailTaskRequest {
            task: task.into(),
            claim_token: token,
            result: Some(pb::TaskResult { text: "gave up".into(), ..Default::default() }),
            if_revision: None,
        };
        self.call(|mut c| async move { c.fail_task(req).await })
    }

    pub fn cancel(&self, task: &str) -> Result<pb::CancelTaskResponse, Fail> {
        let req = pb::CancelTaskRequest { task: task.into(), reason: None, if_revision: None };
        self.call(|mut c| async move { c.cancel_task(req).await })
    }

    pub fn assign(&self, req: pb::AssignTaskRequest) -> Result<pb::AssignTaskResponse, Fail> {
        self.call(|mut c| async move { c.assign_task(req).await })
    }

    pub fn link(&self, from_item: &str, to_item: &str, kind: &str) -> Result<pb::LinkResponse, Fail> {
        let req = pb::LinkRequest { from_item: from_item.into(), to_item: to_item.into(), r#type: kind.into(), data: None, idempotency_key: String::new() };
        self.call(|mut c| async move { c.link(req).await })
    }

    pub fn unlink(&self, from_item: &str, to_item: &str, kind: &str) -> Result<pb::UnlinkResponse, Fail> {
        let ends = pb::PlannedEdge { from_item: from_item.into(), to_item: to_item.into(), r#type: kind.into() };
        let req = pb::UnlinkRequest { which: Some(pb::unlink_request::Which::Ends(ends)) };
        self.call(|mut c| async move { c.unlink(req).await })
    }

    // ---- inbox

    /// The caller's inbox: every pending wake (also those still debounced or deferred) and a digest.
    pub fn inbox_all(&self) -> pb::InboxResponse {
        self.inbox(pb::InboxRequest { due_only: Some(false), ..Default::default() })
    }

    #[track_caller]
    pub fn inbox(&self, req: pb::InboxRequest) -> pb::InboxResponse {
        self.call(|mut c| async move { c.inbox(req).await }).unwrap_or_else(|e| panic!("Inbox as {}: {e:?}", self.name()))
    }

    pub fn ack(&self, req: pb::AckInboxRequest) -> Result<pb::AckInboxResponse, Fail> {
        self.call(|mut c| async move { c.ack_inbox(req).await })
    }

    /// Move the caller's read cursor in a thread (any item of it) to a cursor or item id; None: its last item.
    pub fn mark_read(&self, thread: &str, cursor: Option<&str>) -> Result<pb::MarkReadResponse, Fail> {
        let req = pb::MarkReadRequest { thread: thread.into(), cursor: cursor.map(Into::into) };
        self.call(|mut c| async move { c.mark_read(req).await })
    }

    pub fn follow(&self, thread: &str) -> Result<pb::FollowResponse, Fail> {
        let req = pb::FollowRequest { thread: thread.into() };
        self.call(|mut c| async move { c.follow(req).await })
    }

    pub fn unfollow(&self, thread: &str) -> Result<pb::UnfollowResponse, Fail> {
        let req = pb::UnfollowRequest { thread: thread.into() };
        self.call(|mut c| async move { c.unfollow(req).await })
    }

    /// A channel's threads (the first page), as the caller sees them.
    #[track_caller]
    pub fn threads(&self, channel: &str) -> Vec<pb::ThreadSummary> {
        let req = pb::ThreadsRequest { channel: channel.into(), before: None, limit: Some(100), ..Default::default() };
        self.ok("Threads", |mut c| async move { c.threads(req).await }).threads
    }

    // ---- grants

    pub fn put_grant(&self, grant: pb::Grant) -> Result<pb::Grant, Fail> {
        let req = pb::PutGrantRequest { grant: Some(grant), idempotency_key: String::new() };
        self.call(|mut c| async move { c.put_grant(req).await }).map(|r| r.grant.expect("the grant"))
    }

    pub fn explain(&self, principal: &str, profile: Option<&str>, channel: &str, verb: &str) -> pb::ExplainGrantResponse {
        let req = pb::ExplainGrantRequest { principal: principal.into(), profile: profile.map(Into::into), channel: channel.into(), verb: verb.into() };
        self.ok("ExplainGrant", |mut c| async move { c.explain_grant(req).await })
    }

    // ---- the log

    pub fn wait(&self, req: pb::WaitRequest) -> Result<pb::WaitResponse, Fail> {
        self.call(|mut c| async move { c.wait(req).await })
    }

    /// Wait for events after `cursor` that match `filter`, up to `timeout_ms`.
    #[track_caller]
    pub fn wait_for(&self, cursor: &str, filter: pb::EventFilter, timeout_ms: i64) -> pb::WaitResponse {
        let req = pb::WaitRequest { cursor: Some(cursor.into()), filter: Some(filter), timeout_ms: Some(timeout_ms), limit: None };
        self.wait(req).unwrap_or_else(|e| panic!("Wait as {}: {e:?}", self.name()))
    }

    /// Every event after `cursor` (any type, up to 1,000), without waiting for more.
    #[track_caller]
    pub fn events_after(&self, cursor: &str) -> Vec<pb::Event> {
        let req = pb::WaitRequest { cursor: Some(cursor.into()), filter: None, timeout_ms: Some(1), limit: Some(1000) };
        self.wait(req).unwrap_or_else(|e| panic!("Wait: {e:?}")).events
    }

    /// Subscribe: the first response (`started`, or the failure), and the stream.
    pub fn events(&self, req: pb::EventsRequest) -> Result<BoardEvents<'_>, Fail> {
        let mut stream = self.call(|mut c| async move { c.events(req).await })?;
        let first = self.rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), stream.message()).await });
        let started = match first {
            Ok(Ok(Some(m))) => match m.response {
                Some(pb::events_response::Response::Started(s)) => s,
                other => panic!("the first response of Events is `started` (board.md §8.4): {other:?}"),
            },
            Ok(Err(s)) => return Err(fail_of(&s)),
            other => panic!("no first response of Events: {other:?}"),
        };
        Ok(BoardEvents { board: self, stream, started, ended: false, error: None })
    }
}

/// An Events stream.
pub struct BoardEvents<'a> {
    board: &'a Board,
    stream: tonic::Streaming<pb::EventsResponse>,
    pub started: pb::EventsStarted,
    /// The stream ended (a gap, an error, or the server's end).
    pub ended: bool,
    /// The failure it ended with, if it ended with one.
    pub error: Option<Fail>,
}

impl BoardEvents<'_> {
    /// The responses until `done(responses so far)` holds, the stream ended, or `limit` passed.
    pub fn until(&mut self, limit: Duration, done: impl Fn(&[pb::EventsResponse]) -> bool) -> Vec<pb::EventsResponse> {
        let deadline = Instant::now() + limit;
        let mut out = vec![];
        while !done(&out) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match self.board.rt.block_on(async { tokio::time::timeout(left, self.stream.message()).await }) {
                Ok(Ok(Some(m))) => out.push(m),
                Ok(Ok(None)) => {
                    self.ended = true;
                    break;
                }
                Ok(Err(s)) => {
                    self.ended = true;
                    self.error = Some(fail_of(&s));
                    break;
                }
                Err(_) => break,
            }
        }
        out
    }

    /// The events of the responses until `n` events came (or the stream ended, or `limit` passed).
    pub fn take(&mut self, n: usize, limit: Duration) -> Vec<pb::Event> {
        stream_events(&self.until(limit, |r| stream_events(r).len() >= n))
    }
}

/// The events of an Events stream's responses.
pub fn stream_events(ms: &[pb::EventsResponse]) -> Vec<pb::Event> {
    ms.iter()
        .filter_map(|m| match &m.response {
            Some(pb::events_response::Response::Event(e)) => Some(e.clone()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------- building requests

/// An actor's name: `ada`, or `fx via ada` (§1.4).
pub fn actor_name(a: &pb::Actor) -> String {
    if a.profile.is_empty() {
        a.principal.clone()
    } else {
        format!("{} via {}", a.profile, a.principal)
    }
}

/// The direct channel of these actors (§2.2): `direct/` and their names, sorted, joined by `+`, a profile's name
/// being `profile.principal`.
pub fn direct_channel(actors: &[&pb::Actor]) -> String {
    let mut names: Vec<String> =
        actors.iter().map(|a| if a.profile.is_empty() { a.principal.clone() } else { format!("{}.{}", a.profile, a.principal) }).collect();
    names.sort();
    format!("direct/{}", names.join("+"))
}

/// Same actor (principal and profile).
pub fn same_actor(a: &pb::Actor, b: &pb::Actor) -> bool {
    a.principal == b.principal && a.profile == b.profile
}

/// A draft of this kind (board.md §7.1: an open string; empty: `note`).
pub fn draft(kind: &str, text: &str) -> pb::ItemDraft {
    pb::ItemDraft { message_kind_name: kind.into(), text: text.into(), ..Default::default() }
}

/// A draft of a kind given by its name (board.md §7.1: an open string).
pub fn draft_named(kind: &str, text: &str, to: &[pb::Actor]) -> pb::ItemDraft {
    pb::ItemDraft { message_kind_name: kind.into(), to: to.to_vec(), text: text.into(), ..Default::default() }
}

/// A draft addressed to these actors.
pub fn draft_to(kind: &str, text: &str, to: &[pb::Actor]) -> pb::ItemDraft {
    pb::ItemDraft { to: to.to_vec(), ..draft(kind, text) }
}

pub fn note(text: &str) -> pb::ItemDraft {
    draft("note", text)
}

pub fn task_draft(title: &str) -> pb::TaskDraft {
    pb::TaskDraft { title: title.into(), ..Default::default() }
}

/// A filter on these event types.
pub fn types_filter(types: &[&str]) -> pb::EventFilter {
    pb::EventFilter { types: types.iter().map(|s| s.to_string()).collect(), ..Default::default() }
}

/// The types of these events.
pub fn types_of(events: &[pb::Event]) -> Vec<String> {
    events.iter().map(|e| e.r#type.clone()).collect()
}

/// The item a write's response or an event carries.
pub fn event_item(e: &pb::Event) -> Option<&pb::Item> {
    match &e.body {
        Some(pb::event::Body::Item(i)) => Some(i),
        Some(pb::event::Body::TaskState(t)) => t.task.as_ref(),
        _ => None,
    }
}

pub fn header(h: &Option<pb::ResponseHeader>) -> pb::ResponseHeader {
    h.clone().expect("every response has a header (board.md §8.1)")
}

/// A task's state as the `mascc.task` label spells it (§3.5).
pub fn state_word(s: State) -> &'static str {
    match s {
        State::Unspecified => "",
        State::Open => "open",
        State::Claimed => "claimed",
        State::Active => "active",
        State::InputRequired => "input_required",
        State::InReview => "in_review",
        State::Done => "done",
        State::Failed => "failed",
        State::Canceled => "canceled",
    }
}

pub fn state_of(t: &pb::Task) -> State {
    State::try_from(t.state).unwrap_or(State::Unspecified)
}

// ---------------------------------------------------------------- JSON

pub fn json_value(v: &serde_json::Value) -> prost_types::Value {
    use prost_types::value::Kind as K;
    let kind = match v {
        serde_json::Value::Null => K::NullValue(0),
        serde_json::Value::Bool(b) => K::BoolValue(*b),
        serde_json::Value::Number(n) => K::NumberValue(n.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(s) => K::StringValue(s.clone()),
        serde_json::Value::Array(a) => K::ListValue(prost_types::ListValue { values: a.iter().map(json_value).collect() }),
        serde_json::Value::Object(_) => K::StructValue(json_struct(v)),
    };
    prost_types::Value { kind: Some(kind) }
}

/// A JSON object as a Struct (anything else: an empty one).
pub fn json_struct(v: &serde_json::Value) -> prost_types::Struct {
    let fields = v.as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), json_value(v))).collect()).unwrap_or_default();
    prost_types::Struct { fields }
}

pub fn value_json(v: &prost_types::Value) -> serde_json::Value {
    use prost_types::value::Kind as K;
    match &v.kind {
        None | Some(K::NullValue(_)) => serde_json::Value::Null,
        Some(K::BoolValue(b)) => (*b).into(),
        Some(K::NumberValue(n)) => serde_json::json!(n),
        Some(K::StringValue(s)) => s.clone().into(),
        Some(K::ListValue(l)) => l.values.iter().map(value_json).collect(),
        Some(K::StructValue(s)) => struct_json(s),
    }
}

pub fn struct_json(s: &prost_types::Struct) -> serde_json::Value {
    serde_json::Value::Object(s.fields.iter().map(|(k, v)| (k.clone(), value_json(v))).collect())
}

/// A typed data block.
pub fn block(schema: &str, version: i32, data: serde_json::Value) -> pb::DataBlock {
    pb::DataBlock { schema: schema.into(), version, data: Some(json_value(&data)) }
}

/// Run `f` on `n` threads at once (each with its own index), and collect what they return in index order.
pub fn at_once<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let barrier = std::sync::Barrier::new(n);
    std::thread::scope(|s| {
        let hs: Vec<_> = (0..n)
            .map(|i| {
                let (f, barrier) = (&f, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    f(i)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().expect("a thread")).collect()
    })
}
