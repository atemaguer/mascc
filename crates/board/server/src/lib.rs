//! `mascc board serve`: the mascc.board.v1 `Board` service (spec/board.md §10, proto/mascc/board/v1) over
//! mascc-board's library, for one project.
//!
//! - **Where** (§10.2): the project's state directory `<home>/boards/<project>/` (mode 0700) holds the store
//!   `board.db` and the socket `board.sock` (mode 0600); `<home>` is `MASCC_HOME`, else `~/.mascc`. No repository is
//!   needed and nothing is written in the directory the server runs in. One server per state directory: a second
//!   exits 3. With `--database <url>` (feature `postgres`) the store is a Postgres database instead of `board.db`;
//!   several servers (each with its own state directory, on any machine) may serve one database, and a commit on one
//!   wakes the waits on the others (LISTEN/NOTIFY, with polling behind it).
//! - **Who** (§9.2): on the Unix socket the caller is the server's OS user, a person; the connection's options
//!   (`mascc-board-options-bin`, §10.3) name the profile an agent writes under. With `--listen <host:port>` the server
//!   also serves TCP with TLS, where every call carries `authorization: Bearer <token>`: a token minted by the
//!   project's signing key (mascc-identity), whose principal, profile and capabilities are the caller's ([`keys`]).
//!   The implicit grant (§9.3) follows the listener: on the socket, every verb on `*` to everyone (a local board's);
//!   over TCP none (a hosted board's), so a TCP caller has what the stored grants give it, which the operator puts
//!   over the socket; `--tcp-implicit-grant` gives TCP callers the local one too.
//! - **What** (§1.3): every part: `core`, `grants`, `tasks`, `inbox`, `direct`; each part's calls are in a file of
//!   their own ([`core`], [`tasks`], [`inbox`]), and a part a server leaves out answers `unsupported` `not-built`.
//! - **Test controls** (§10.2): with `--test`, the metadata entries `mascc-board-test-advance-ms` and
//!   `mascc-board-test-compact` move the board's clock and compact its log.
//!
//! [`client`] connects to a server (the socket of a project, or TCP with a token) for the command line.
//!
//! The crate depends on no stig crate (mascc-stig-*: store, check, live, hooks, git, lang, sdk, server).

pub mod client;
pub mod convert;
pub mod core;
pub mod inbox;
pub mod keys;
pub mod service;
pub mod tasks;
pub mod tls;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The exit code when another server already serves the store (§10.2).
pub const EXIT_ANOTHER_SERVER: i32 = 3;
/// The exit code of wrong usage (§10.2).
pub const EXIT_USAGE: i32 = 2;

/// `<home>`: `MASCC_HOME` if set and not empty, else `$HOME/.mascc` (spec/store.md §1).
pub fn home() -> PathBuf {
    if let Some(h) = std::env::var_os("MASCC_HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(h);
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
    home.join(".mascc")
}

/// A project's state directory: `<home>/boards/<project>`.
pub fn project_dir(home: &Path, project: &str) -> PathBuf {
    home.join("boards").join(project)
}

/// The store of a project's state directory.
pub fn store_path(dir: &Path) -> PathBuf {
    dir.join("board.db")
}

/// The socket of a project's state directory.
pub fn socket_path(dir: &Path) -> PathBuf {
    dir.join("board.sock")
}

/// The OS user, as the local principal's name (§9.2): `MASCC_USER`, `USER` or `LOGNAME`, with any character a
/// principal's name may not have replaced by `-`; `local` if none is set.
pub fn os_user() -> String {
    let raw = ["MASCC_USER", "USER", "LOGNAME"].iter().find_map(|k| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())).unwrap_or_else(|| "local".into());
    let s: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@') { c } else { '-' }).take(128).collect();
    if s == "." || s == ".." {
        return "local".into();
    }
    s
}

/// How `mascc board serve` serves.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// `<home>` (the state directory is `<home>/boards/<project>`).
    pub home: PathBuf,
    /// `--project`.
    pub project: String,
    /// `--test`: take the test controls (§10.2).
    pub test: bool,
    /// `--listen <host:port>`: also serve TCP with TLS and bearer tokens.
    pub listen: Option<mascc_proto::Address>,
    /// `--tls-cert`, `--tls-key`. None: `<state dir>/tls/cert.pem`, `key.pem`.
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// `--keys`: the public keys tokens are checked against. None: `<state dir>/keys.json`.
    pub keys: Option<PathBuf>,
    /// `--observer <name>` (repeatable): the service principals whose items are at the `observed` tier (spec/board.md
    /// §3.2), and which may write as such on the local socket (`BoardOptions.service`). Default: none.
    pub observers: Vec<String>,
    /// `--database <url>` (or `MASCC_BOARD_DATABASE`): the store is this Postgres database (`postgres://...`, with
    /// `?schema=<name>` for a schema of its own) instead of `<state dir>/board.db`. Needs the feature `postgres`.
    /// Several servers, on several machines, may serve one database: they share its revisions and wake each other's
    /// waits. The state directory still holds the socket, the lock, the TLS files and the keys.
    pub database: Option<String>,
    /// `--max-claim-wait-ms`: the longest one claim waits for a ready task (spec/board.md §6.1). None: 5 minutes.
    pub max_claim_wait: Option<std::time::Duration>,
    /// `--max-wait-ms`: the longest one `Wait` waits (spec/board.md §8.5). None: 5 minutes.
    pub max_wait: Option<std::time::Duration>,
    /// `--tcp-implicit-grant`: callers over TCP have the local implicit grant of every verb on `*` too, as on the Unix
    /// socket. Without it a TCP caller has no implicit grant (a hosted board's, spec/board.md §9.3): only the stored
    /// grants, which the operator puts over the socket, allow it anything.
    pub tcp_implicit_grant: bool,
}

/// The environment variable that names the database when `--database` is not given.
pub const DATABASE_ENV: &str = "MASCC_BOARD_DATABASE";

impl ServeOptions {
    pub fn new(home: impl Into<PathBuf>, project: impl Into<String>) -> ServeOptions {
        ServeOptions { home: home.into(), project: project.into(), test: false, listen: None, tls_cert: None, tls_key: None, keys: None, observers: vec![], database: None, max_claim_wait: None, max_wait: None, tcp_implicit_grant: false }
    }

    pub fn dir(&self) -> PathBuf {
        project_dir(&self.home, &self.project)
    }
}

/// Whether a project name is one (§2.1: a channel segment of at most 64 bytes).
pub fn project_ok(p: &str) -> bool {
    service::segment_ok(p)
}

/// The server's hold on its project: an flock on `serve.lock`, released when dropped.
///
/// Released with `LOCK_UN`, not by closing the file (as mascc-stig-server's `ServeLock`): an flock belongs to the open file
/// description, and a child started on another thread of the process (an embedding's, a test's) shares that
/// description from its fork until its exec closes it. Closing our descriptor alone left the lock held until then: a
/// server started at once after this one stopped exited with "another server already serves this project".
struct ServeLock(std::fs::File);

impl Drop for ServeLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a descriptor we own.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// flock the server's lock file: only one server per store. None: another holds it.
fn lock(dir: &Path) -> std::io::Result<Option<ServeLock>> {
    use std::os::fd::AsRawFd;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(dir.join("serve.lock"))?;
    // SAFETY: flock on a descriptor we own.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::WouldBlock { Ok(None) } else { Err(e) };
    }
    let held = ServeLock(f);
    held.0.set_len(0)?;
    std::io::Write::write_all(&mut &held.0, format!("{}\n", std::process::id()).as_bytes())?;
    Ok(Some(held))
}

/// Serve until SIGINT or SIGTERM: the exit code (0; [`EXIT_ANOTHER_SERVER`]; [`EXIT_USAGE`] for a bad project
/// name). Errors are what kept it from starting.
pub fn serve(o: &ServeOptions) -> std::io::Result<i32> {
    serve_until(o, None)
}

/// [`serve`], also stopping (exit 0) when `stop` fires or its sender is dropped: for embedding and tests.
pub fn serve_until(o: &ServeOptions, stop: Option<tokio::sync::oneshot::Receiver<()>>) -> std::io::Result<i32> {
    use std::os::unix::fs::PermissionsExt;
    if !project_ok(&o.project) {
        eprintln!("mascc board serve: project {:?}: a name of [a-z0-9][a-z0-9._-]*, at most 64 bytes", o.project);
        return Ok(EXIT_USAGE);
    }
    let dir = o.dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let sock = socket_path(&dir);
    let Some(lock) = lock(&dir)? else {
        eprintln!("mascc board serve: another server already serves this project ({})", sock.display());
        return Ok(EXIT_ANOTHER_SERVER);
    };
    // Everything that can fail is done before the socket exists: a client never connects to a server not ready.
    let clock = Arc::new(service::TestClock::default());
    let address = mascc_board::BoardAddress::new(mascc_identity::tenant::LOCAL, &o.project, mascc_board::MAIN).map_err(|e| std::io::Error::other(e.to_string()))?;
    let user = mascc_identity::Principal::person(os_user()).map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut observers = vec![];
    for n in &o.observers {
        observers.push(mascc_identity::Principal::service(n.as_str()).map_err(|e| std::io::Error::other(format!("--observer {n:?}: {e}")))?);
    }
    let mut config = mascc_board::BoardConfig { address, observers, ..mascc_board::BoardConfig::local() };
    // The board's managers, told of a brake when no task owner is (§7.7): locally, the server's user.
    config.inbox.notify = vec![mascc_board::Actor::of(user.clone())];
    if let Some(w) = o.max_claim_wait {
        config.tasks.max_claim_wait = w.min(config.tasks.max_claim_wait);
    }
    let store_config = mascc_kernel::StoreConfig { clock: clock.clone(), ..Default::default() };
    let (main, store_name) = match &o.database {
        None => {
            let main = mascc_board::Board::open_sqlite_with(&store_path(&dir), config.clone(), store_config).map_err(|e| std::io::Error::other(format!("{}: {e}", store_path(&dir).display())))?;
            (main, None)
        }
        Some(url) => open_database(url, config.clone(), store_config, o.test)?,
    };
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).max_blocking_threads(1024).enable_all().build()?;
    let tcp = match &o.listen {
        None => None,
        Some(a) => {
            let mascc_proto::Address::Tcp { host, port } = a else { return Err(std::io::Error::other(format!("--listen takes <host>:<port>, not {a}"))) };
            let (dcert, dkey) = tls::default_paths(&dir);
            let (cert, key) = (o.tls_cert.clone().unwrap_or(dcert), o.tls_key.clone().unwrap_or(dkey));
            if !cert.exists() || !key.exists() {
                return Err(std::io::Error::other(format!(
                    "no certificate and key for TLS ({} and {}): give --tls-cert and --tls-key, or make a self-signed pair with `mascc board serve --project {} --tls-init`",
                    cert.display(),
                    key.display(),
                    o.project
                )));
            }
            let identity = tonic::transport::Identity::from_pem(std::fs::read(&cert)?, std::fs::read(&key)?);
            let keys_path = o.keys.clone().unwrap_or_else(|| keys::keys_path(&dir));
            if !keys_path.exists() {
                return Err(std::io::Error::other(format!("no keys file {} (make the project's key with `mascc board serve --project {} --key-init`)", keys_path.display(), o.project)));
            }
            let k = keys::Keys::load(&keys_path).map_err(std::io::Error::other)?;
            let l = rt.block_on(tokio::net::TcpListener::bind((host.as_str(), *port))).map_err(|e| std::io::Error::other(format!("listening on {a}: {e}")))?;
            Some((l, identity, k))
        }
    };
    let (tcp, keys) = match tcp {
        None => (None, None),
        Some((l, id, k)) => (Some((l, id)), Some(k)),
    };
    // This server holds the lock and nobody answers there: a socket file at the path is a dead server's.
    if std::fs::symlink_metadata(&sock).is_ok() {
        let _ = std::fs::remove_file(&sock);
    }
    let listener = {
        let _guard = rt.enter();
        tokio::net::UnixListener::bind(&sock)?
    };
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    // The socket file's identity, to remove it at the end only if it is still ours: its inode and birth time (Linux
    // may give a file made after ours was removed the same inode).
    let ours = sock_id(&std::fs::symlink_metadata(&sock)?);
    let rev = main.store().head(main.tenant()).unwrap_or(0);
    let on = match &store_name {
        Some(n) => format!(", {n}"),
        None => String::new(),
    };
    let mut sh = service::Shared::new(mascc_identity::tenant::LOCAL, &o.project, main, config, dir.join("boards"), user, o.test, clock, keys);
    if o.tcp_implicit_grant {
        sh.tcp_implicit_grant = mascc_identity::Verbs::ALL;
    }
    if let Some(w) = o.max_wait {
        sh.max_wait_ms = sh.max_wait_ms.min(w.as_millis().max(1) as i64);
    }
    let sh = Arc::new(sh);
    match &tcp {
        Some((l, _)) => eprintln!(
            "mascc board serve: project {} on {} and on https://{} (TLS, {}) (revision {rev}{on}, pid {}{})",
            o.project,
            sock.display(),
            l.local_addr().map(|a| a.to_string()).unwrap_or_default(),
            if o.tcp_implicit_grant { "the implicit grant of every verb" } else { "no implicit grant: the stored grants decide" },
            std::process::id(),
            if o.test { ", test controls on" } else { "" }
        ),
        None => eprintln!("mascc board serve: project {} on {} (revision {rev}{on}, pid {}{})", o.project, sock.display(), std::process::id(), if o.test { ", test controls on" } else { "" }),
    }
    let code = rt.block_on(run(sh, listener, tcp, stop));
    drop(lock);
    if std::fs::symlink_metadata(&sock).map(|m| sock_id(&m)).ok() == Some(ours) {
        let _ = std::fs::remove_file(&sock);
    }
    rt.shutdown_timeout(Duration::from_millis(300));
    Ok(code)
}

/// A socket file's inode and birth time (None where the filesystem keeps none).
fn sock_id(m: &std::fs::Metadata) -> (u64, Option<std::time::SystemTime>) {
    use std::os::unix::fs::MetadataExt;
    (m.ino(), m.created().ok())
}

/// The main board on the Postgres database `url`, and how the start line names it (the password hidden). Time is the
/// database's (one clock for every server on it), except with `--test`, whose controls move this server's clock.
#[cfg(feature = "postgres")]
fn open_database(url: &str, config: mascc_board::BoardConfig, store: mascc_kernel::StoreConfig, test: bool) -> std::io::Result<(mascc_board::Board, Option<String>)> {
    use mascc_kernel::postgres::{redact, PgClock, PostgresOptions};
    let clock = if test { PgClock::Config } else { PgClock::Database };
    let shown = redact(url);
    if let Some(schema) = mascc_kernel::postgres::split_schema(url).1 {
        mascc_kernel::postgres::check_schema(&schema).map_err(|e| std::io::Error::other(format!("the database {shown}: {}", e.to_string().trim_start_matches("invalid argument: "))))?;
    }
    let s = mascc_board::Board::postgres_store(url, store, PostgresOptions { clock, ..Default::default() }).map_err(|e| std::io::Error::other(format!("the database {shown}: {e}")))?;
    let schema = mascc_kernel::postgres::split_schema(url).1.map(|s| format!(", schema {s}")).unwrap_or_default();
    let tls = mascc_kernel::postgres::ssl_mode(url).map(|m| format!(", sslmode {}", m.as_str())).unwrap_or_default();
    let main = mascc_board::Board::open(s, config).map_err(|e| std::io::Error::other(format!("the database {shown}: {e}")))?;
    Ok((main, Some(format!("database {shown}{schema}{tls}"))))
}

#[cfg(not(feature = "postgres"))]
fn open_database(_url: &str, _config: mascc_board::BoardConfig, _store: mascc_kernel::StoreConfig, _test: bool) -> std::io::Result<(mascc_board::Board, Option<String>)> {
    Err(std::io::Error::other("this mascc is built without Postgres: --database (MASCC_BOARD_DATABASE) needs a build with the feature `postgres` (cargo build --release -p mascc-cli --features postgres)"))
}

async fn run(sh: Arc<service::Shared>, listener: tokio::net::UnixListener, tcp: Option<(tokio::net::TcpListener, tonic::transport::Identity)>, stop: Option<tokio::sync::oneshot::Receiver<()>>) -> i32 {
    let unix = tonic::transport::Server::builder().add_service(service::service(sh.clone(), false)).serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener));
    let tcp = async move {
        let Some((l, identity)) = tcp else { return std::future::pending::<Result<(), String>>().await };
        let mut b = tonic::transport::Server::builder().tls_config(tonic::transport::ServerTlsConfig::new().identity(identity)).map_err(|e| e.to_string())?;
        b.add_service(service::service(sh, true)).serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(l)).await.map_err(|e| e.to_string())
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
    let sig = async {
        tokio::select! {
            _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending::<()>().await } } => {}
            _ = async { match int.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending::<()>().await } } => {}
        }
    };
    tokio::select! {
        r = unix => match r {
            Ok(()) => 0,
            Err(e) => { eprintln!("mascc board serve: {e}"); 1 }
        },
        r = tcp => {
            eprintln!("mascc board serve: the TCP listener stopped: {}", r.err().unwrap_or_default());
            1
        }
        _ = sig => 0,
        _ = async { match stop { Some(s) => { let _ = s.await; } None => std::future::pending::<()>().await } } => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forked_child_does_not_keep_a_stopped_servers_lock() {
        let d = tempfile::tempdir().unwrap();
        let held = lock(d.path()).unwrap().expect("no other server");
        assert!(lock(d.path()).unwrap().is_none(), "one server at a time");
        // A child forked while the server runs: it has a copy of the lock's descriptor (as a child between its fork
        // and its exec has), and keeps it until it is told to end.
        let mut pipe = [0; 2];
        // SAFETY: pipe into a two-element array.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        // SAFETY: the child only calls async-signal-safe functions (close, read, _exit).
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let mut b = [0u8; 1];
            unsafe {
                libc::close(pipe[1]);
                libc::read(pipe[0], b.as_mut_ptr().cast(), 1);
                libc::_exit(0);
            }
        }
        // SAFETY: closing our copy of the read end.
        unsafe { libc::close(pipe[0]) };
        drop(held);
        let next = lock(d.path()).unwrap();
        // SAFETY: closing the write end ends the child's read; wait for it.
        unsafe {
            libc::close(pipe[1]);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
        assert!(next.is_some(), "the child's copy of the descriptor kept the stopped server's lock held");
    }
}
