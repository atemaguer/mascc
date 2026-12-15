//! The server: the socket and its one listener (the mascc.v1 gRPC service, [`grpc`]), the ticker, and the operations
//! the service runs (leases, compare-and-swap, the hook's events).

use crate::events::EventLog;
use crate::leases::{self, Leases, DEFAULT_TTL_S, MAX_TTL_S};
use crate::{ServeOptions, SERVER};
use mascc_stig_hooks::serve::env_digest;
use mascc_stig_git::context::RepoContext;
use mascc_stig_sdk::local::Local;
use mascc_stig_sdk::{AbortOptions, Backend, BeginOptions, WorkspaceRef, Error as SdkError, LandOptions, OpenOptions, PrepareOptions, ReadOptions, TxnHandle, ValidateOptions};
use mascc_stig_store::{SqliteStore, Store, StoreOptions};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

mod answered;
pub(crate) mod inbound;
mod forward;
mod grpc;

/// The stack of the thread a hook event runs on (the hook process runs it on its main thread).
const HOOK_STACK: usize = 64 << 20;

/// A failed operation: `code` (a `MasccError` code) and a message, with the fields some codes have. The service sends
/// it as the `MasccError` detail of the call's status.
#[derive(Debug)]
struct WireError {
    code: String,
    message: String,
    fields: Option<Box<ErrorFields>>,
}

/// `conflict`: the current target, its tip and the store's revision; `compacted`: the compact revision.
#[derive(Debug, Default)]
struct ErrorFields {
    target: Option<String>,
    target_tip: Option<String>,
    revision: Option<i64>,
    compact_revision: Option<i64>,
}

fn err(code: &str, message: impl Into<String>) -> WireError {
    WireError { code: code.into(), message: message.into(), fields: None }
}

fn invalid(message: impl Into<String>) -> WireError {
    err("invalid", message)
}

fn internal(e: impl std::fmt::Display) -> WireError {
    err("internal", e.to_string())
}

impl From<SdkError> for WireError {
    fn from(e: SdkError) -> Self {
        match e {
            SdkError::Mascc(m) => err(m.code.as_str(), m.message),
            SdkError::Policy(p) => err("policy", p.to_string()),
            SdkError::Internal(m) => err("internal", m),
        }
    }
}

impl From<mascc_stig_store::StoreError> for WireError {
    fn from(e: mascc_stig_store::StoreError) -> Self {
        internal(e)
    }
}

/// Who makes a call (spec/grpc.md "Identity"): the user of its token over TCP, the server's own user on the Unix
/// socket; through a gateway, the sandbox's identity the gateway tagged the call with. Put in each request's
/// extensions by the interceptor ([`grpc::Gate`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Caller {
    pub user: String,
    /// Over TCP (another machine): its user comes from its token, and it may write only to its own workspaces.
    pub remote: bool,
    /// Through a gateway (a call with a gateway's token): the sandbox it comes from. Its claims in the request (an
    /// agent, a machine, a workspace's owner) are replaced by the gateway's tag, and it may write only to the
    /// workspaces of its sandbox.
    pub sandbox: Option<Sandboxed>,
}

/// The identity a gateway gives a sandbox's calls (spec/grpc.md "Gateways").
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sandboxed {
    pub agent: String,
    pub sandbox: String,
}

struct Shared {
    ctx: RepoContext,
    /// The store's revision when this server started: every event after it was written while it served (`Open`'s
    /// `serving_since`).
    serving_since: i64,
    /// The server's own user (`MASCC_USER`, else the login name): the user of local clients, and the owner of the
    /// workspaces that have no recorded user.
    user: String,
    /// The tokens of the TCP listener (None: no TCP listener).
    tokens: Option<Mutex<crate::tokens::Tokens>>,
    /// Where the TCP listener listens (its real port, also for `--listen <host>:0`).
    tcp: Option<std::net::SocketAddr>,
    /// The socket and its inode.
    sock: PathBuf,
    sock_id: mascc_stig_core::fsid::FileId,
    /// The service's in-process backends, idle, by connection options (the `mascc-options-bin` bytes).
    locals: Mutex<HashMap<Vec<u8>, Vec<Arc<Local>>>>,
    /// Calls served.
    calls: AtomicU64,
    /// Open connections.
    connections: AtomicU64,
    /// The server's own connection: revisions, events, leases.
    store: Mutex<SqliteStore>,
    log: Mutex<EventLog>,
    log_grew: Notify,
    leases: Mutex<Leases>,
    /// Hook events run one at a time and exclusively of the SDK's observe-path calls. (They once shared a process-wide
    /// "are the parsers loaded" switch; mascc-stig-live's symbols keeps it per thread now, and each hook event has its own.)
    engine: RwLock<()>,
    /// Landings with `expect` run one at a time here.
    commits: Mutex<()>,
    env_digest: String,
    hooks_served: AtomicU64,
    next_watch: AtomicU64,
    watches: AtomicU64,
    stop: Notify,
    /// The policy files' stamps at the last tick (mascc-stig-check `policy_watch::stamp`): a change is read and told.
    policy_stamp: Mutex<Option<mascc_stig_check::policy_watch::Stamp>>,
    tick: Duration,
    exit_with: Option<i32>,
    /// `MASCC_TEST_SERVE_PANIC` (tests only): the call whose handler panics ([`answered`]).
    test_panic: Option<String>,
}

impl Shared {
    fn revision(&self) -> i64 {
        self.store.lock().unwrap_or_else(|p| p.into_inner()).current_revision().unwrap_or(0)
    }
}

/// The server's hold on its store: an flock on `serve.lock`, released when dropped.
///
/// Released with `LOCK_UN`, not by closing the file: an flock belongs to the open file description, and a child
/// being started on another thread (a git command the server runs) shares that description from its fork until its
/// exec closes it. Closing our descriptor left the lock held until then, on a loaded machine up to 2 s after the
/// socket was gone: a client that started a new server at once saw it exit with "another server already serves this
/// store". `LOCK_UN` releases the lock for every descriptor of the description at once.
struct ServeLock(std::fs::File);

impl Drop for ServeLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a descriptor we own.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// flock the server's lock file: only one server per store.
fn lock(data_dir: &Path) -> std::io::Result<Option<ServeLock>> {
    use std::os::fd::AsRawFd;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(data_dir.join("serve.lock"))?;
    // SAFETY: flock on a descriptor we own.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r != 0 {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::WouldBlock { Ok(None) } else { Err(e) };
    }
    let held = ServeLock(f);
    held.0.set_len(0)?;
    use std::io::Write;
    (&held.0).write_all(format!("{}\n", std::process::id()).as_bytes())?;
    Ok(Some(held))
}

/// Does a server answer on `sock` (a call answered within 500 ms)?
fn answers(rt: &tokio::runtime::Runtime, sock: &Path) -> bool {
    if std::fs::symlink_metadata(sock).is_err() {
        return false;
    }
    let path = sock.to_path_buf();
    rt.block_on(async move {
        let probe = async move {
            let channel = mascc_proto::connect_unix(mascc_proto::unix_endpoint(), move || mascc_stig_hooks::serve::connect(&path)).await.ok()?;
            mascc_proto::v1::mascc_client::MasccClient::new(channel).revision(mascc_proto::v1::RevisionRequest {}).await.ok()
        };
        matches!(tokio::time::timeout(Duration::from_millis(500), probe).await, Ok(Some(_)))
    })
}

pub fn start(ctx: RepoContext, o: &ServeOptions) -> std::io::Result<i32> {
    let data_dir = ctx.data_dir.clone();
    std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700))?;
    let sock = match &o.address {
        Some(mascc_proto::Address::Unix(p)) => p.clone(),
        Some(a) => return Err(std::io::Error::other(format!("--grpc takes unix:<path>, not {a} (TCP is --listen)"))),
        None => mascc_stig_hooks::serve::socket_path(&data_dir),
    };
    let Some(lock) = lock(&data_dir)? else {
        eprintln!("mascc serve: another server already serves this store ({})", sock.display());
        return Ok(crate::EXIT_ANOTHER_SERVER);
    };
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    if answers(&rt, &sock) {
        eprintln!("mascc serve: another server already serves this store ({})", sock.display());
        return Ok(crate::EXIT_ANOTHER_SERVER);
    }
    // Everything that can take time or fail is done before the socket exists: a client never connects to a server
    // that is not ready to answer (it finds no socket, or a stale one that refuses the connection).
    let db = SqliteStore::open(&ctx.db_path, StoreOptions::default()).map_err(std::io::Error::other)?;
    let log = EventLog::load(&db, o.history).map_err(std::io::Error::other)?;
    let rev = log.polled;
    // TCP: the certificate, the key and the tokens are read, and the port bound, before the Unix socket exists.
    let tcp = match &o.listen {
        None => None,
        Some(a) => {
            let mascc_proto::Address::Tcp { host, port } = a else { return Err(std::io::Error::other(format!("--listen takes <host>:<port>, not {a}"))) };
            let (dcert, dkey) = crate::tls::default_paths(&data_dir);
            let cert = o.tls_cert.clone().unwrap_or(dcert);
            let key = o.tls_key.clone().unwrap_or(dkey);
            if !cert.exists() || !key.exists() {
                return Err(std::io::Error::other(format!(
                    "no certificate and key for TLS ({} and {}): give --tls-cert and --tls-key, or make a self-signed pair with `mascc serve --tls-init`",
                    cert.display(),
                    key.display()
                )));
            }
            let acceptor = crate::tls::acceptor(&cert, &key).map_err(std::io::Error::other)?;
            let tokens_path = o.tokens.clone().unwrap_or_else(|| crate::tokens::default_path(&data_dir));
            if !tokens_path.exists() {
                return Err(std::io::Error::other(format!("no tokens file {} (add a token with `mascc serve --token-add <user>`)", tokens_path.display())));
            }
            let tokens = crate::tokens::Tokens::load(&tokens_path).map_err(std::io::Error::other)?;
            let l = rt.block_on(async { tokio::net::TcpListener::bind((host.as_str(), *port)).await }).map_err(|e| std::io::Error::other(format!("listening on {a}: {e}")))?;
            let at = l.local_addr()?;
            Some((l.into_std()?, at, acceptor, tokens))
        }
    };
    let (listener, sock_id) = bind(&sock)?;
    let (tcp_listener, tcp_at, acceptor, tokens) = match tcp {
        None => (None, None, None, None),
        Some((l, at, acceptor, tokens)) => (Some(l), Some(at), Some(acceptor), Some(Mutex::new(tokens))),
    };
    let shared = Arc::new(Shared {
        serving_since: rev,
        user: mascc_stig_core::workspace::this_user(),
        tokens,
        tcp: tcp_at,
        ctx,
        sock: sock.clone(),
        sock_id,
        locals: Mutex::new(HashMap::new()),
        calls: AtomicU64::new(0),
        connections: AtomicU64::new(0),
        store: Mutex::new(db),
        log: Mutex::new(log),
        log_grew: Notify::new(),
        leases: Mutex::new(Leases::default()),
        engine: RwLock::new(()),
        commits: Mutex::new(()),
        env_digest: env_digest(),
        hooks_served: AtomicU64::new(0),
        next_watch: AtomicU64::new(0),
        watches: AtomicU64::new(0),
        stop: Notify::new(),
        policy_stamp: Mutex::new(None),
        tick: o.tick,
        exit_with: o.exit_with,
        test_panic: mascc_stig_core::env::env_var(answered::TEST_PANIC).filter(|c| !c.is_empty()),
    });
    match shared.tcp {
        Some(at) => eprintln!("mascc serve: listening on {} and on https://{at} (TLS) (revision {rev}, pid {})", sock.display(), std::process::id()),
        None => eprintln!("mascc serve: listening on {} (revision {rev}, pid {})", sock.display(), std::process::id()),
    }
    // serve() returns with the listener closed: new connections are refused from here on.
    let code = rt.block_on(serve(shared.clone(), listener, tcp_listener, acceptor));
    // From here a call or a connection that ends unanswered is the exit's doing, not a failure to log.
    EXITING.store(true, Ordering::SeqCst);
    // Let a new server start at once: the lock released, then the socket removed (if it is still ours), before the
    // connections still open get their grace period. A client that sees the socket gone can start a server.
    drop(lock);
    remove_if_ours(&sock, &sock_id);
    rt.shutdown_timeout(Duration::from_millis(500));
    Ok(code)
}

/// Bind the socket at `path` (0600 in the 0700 state directory; a stale socket file there replaced): the listener and
/// the socket file's identity.
fn bind(path: &Path) -> std::io::Result<(std::os::unix::net::UnixListener, mascc_stig_core::fsid::FileId)> {
    use std::os::unix::fs::FileTypeExt;
    // This server holds the store's lock and nobody answers there: a socket file at its path is a dead server's.
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
        let _ = std::fs::remove_file(path);
    }
    let l = mascc_stig_hooks::serve::bind(path)?;
    let id = mascc_stig_core::fsid::of(path, &std::fs::symlink_metadata(path)?);
    let ready = (|| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        l.set_nonblocking(true)
    })();
    if let Err(e) = ready {
        remove_if_ours(path, &id);
        return Err(e);
    }
    Ok((l, id))
}

fn remove_if_ours(sock: &Path, id: &mascc_stig_core::fsid::FileId) {
    if mascc_stig_core::fsid::path_nofollow(sock).is_some_and(|now| now.same(id)) {
        let _ = std::fs::remove_file(sock);
    }
}

async fn serve(sh: Arc<Shared>, listener: std::os::unix::net::UnixListener, tcp: Option<std::net::TcpListener>, acceptor: Option<tokio_rustls::TlsAcceptor>) -> i32 {
    let listener = match tokio::net::UnixListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("mascc serve: {e}");
            return 1;
        }
    };
    let service = grpc::service(sh.clone(), false);
    tokio::spawn(ticker(sh.clone()));
    tokio::spawn(state_watcher(sh.clone()));
    if let (Some(tcp), Some(acceptor)) = (tcp, acceptor) {
        let _ = tcp.set_nonblocking(true);
        match tokio::net::TcpListener::from_std(tcp) {
            Ok(l) => {
                tokio::spawn(serve_tcp(sh.clone(), l, acceptor));
            }
            Err(e) => {
                eprintln!("mascc serve: {e}");
                return 1;
            }
        }
    }
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    loop {
        tokio::select! {
            r = listener.accept() => {
                if let Ok((s, _)) = r {
                    tokio::spawn(grpc::connection(sh.clone(), service.clone(), s));
                }
            }
            _ = sh.stop.notified() => return 0,
            _ = tokio::signal::ctrl_c() => return 0,
            _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending::<()>().await } } => return 0,
        }
    }
}

/// Accept TCP connections: each one's TLS handshake (within 10 s), then gRPC over it, every call through the token
/// check ([`grpc::Gate`]). A client that does not trust the server's certificate ends the handshake itself; one that
/// does not speak TLS is dropped.
async fn serve_tcp(sh: Arc<Shared>, listener: tokio::net::TcpListener, acceptor: tokio_rustls::TlsAcceptor) {
    let service = grpc::service(sh.clone(), true);
    loop {
        let Ok((stream, _)) = listener.accept().await else { continue };
        let _ = stream.set_nodelay(true);
        let (sh, service, acceptor) = (sh.clone(), service.clone(), acceptor.clone());
        tokio::spawn(async move {
            if let Ok(Ok(tls)) = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await {
                grpc::connection(sh, service, tls).await;
            }
        });
    }
}

/// Every tick: read the store's new events (waking the watches), expire the leases that ran out, and stop when the
/// socket file is gone or replaced, or `exit_with` is gone.
async fn ticker(sh: Arc<Shared>) {
    let mut every = tokio::time::interval(sh.tick);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let ours = mascc_stig_core::fsid::path_nofollow(&sh.sock).is_some_and(|now| now.same(&sh.sock_id));
        // SAFETY: kill with signal 0 only checks that the process exists.
        let parent_gone = sh.exit_with.is_some_and(|pid| unsafe { libc::kill(pid, 0) } != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH));
        if !ours || parent_gone {
            sh.stop.notify_one();
            return;
        }
        let s = sh.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let expired = s.leases.lock().unwrap_or_else(|p| p.into_inner()).take_expired();
            let db = s.store.lock().unwrap_or_else(|p| p.into_inner());
            for l in &expired {
                if let Err(e) = leases::release(&db, l, "lease_expired") {
                    mascc_stig_core::home::log_error(Some(&s.ctx.data_dir), &format!("mascc serve: lease {}: {e}", l.id));
                }
            }
            if let Some(t) = &s.tokens {
                if let Some(problem) = t.lock().unwrap_or_else(|p| p.into_inner()).refresh() {
                    mascc_stig_core::home::log_error(Some(&s.ctx.data_dir), &format!("mascc serve: {problem}"));
                }
            }
            drop(db);
            watch_policy(&s);
            let db = s.store.lock().unwrap_or_else(|p| p.into_inner());
            let grew = s.log.lock().unwrap_or_else(|p| p.into_inner()).poll(&db).unwrap_or(false);
            if grew {
                s.log_grew.notify_waiters();
            }
        })
        .await;
    }
}

/// How often the work-state watcher looks at the open works (at least the server's tick).
const STATE_TICK: Duration = Duration::from_millis(500);

/// Work state: what no landing records (a commit or a sync in a workspace, observed writes, the target
/// moved outside mascc) becomes a `state` event within a look or two (mascc-stig-check `state::Watcher`). On its own
/// store connection, off the tick: a look runs git for the works whose fingerprint moved, and must not hold the
/// server's store or delay the watches. A look still running when the next is due: that one is skipped (coalesced).
async fn state_watcher(sh: Arc<Shared>) {
    let mut every = tokio::time::interval(STATE_TICK.max(sh.tick));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let state: Arc<Mutex<(mascc_stig_check::state::Watcher, Option<SqliteStore>)>> = Arc::new(Mutex::new(Default::default()));
    loop {
        every.tick().await;
        let (s, st) = (sh.clone(), state.clone());
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(mut st) = st.try_lock() else { return };
            let (watcher, db) = &mut *st;
            if db.is_none() {
                *db = SqliteStore::open(&s.ctx.db_path, mascc_stig_store::StoreOptions::default()).ok();
            }
            let Some(db) = db.as_ref() else { return };
            if let Err(e) = watcher.tick(db, &s.ctx) {
                mascc_stig_core::home::log_error(Some(&s.ctx.data_dir), &format!("mascc serve: work state: {e}"));
            }
        })
        .await;
    }
}

/// At each tick: the policy files' stamps (two `stat`s); when one moved (and at the first tick), the policy is read
/// and compared with the last one recorded, and a change recorded (the `policy` event). Calls don't need this: each
/// reads the files when it runs. A stamp, not a file watcher: no thread or descriptor per file, it sees a file that
/// an editor replaces (a new inode) or that appears later (`.mascc/` made after serve started), and the tick is
/// what the event stream waits on anyway.
fn watch_policy(sh: &Shared) {
    let now = mascc_stig_check::policy_watch::stamp(&sh.ctx);
    let mut last = sh.policy_stamp.lock().unwrap_or_else(|p| p.into_inner());
    if last.as_ref() == Some(&now) {
        return;
    }
    *last = Some(now);
    drop(last);
    if let Err(e) = reload_policy(sh, "watch") {
        mascc_stig_core::home::log_error(Some(&sh.ctx.data_dir), &format!("mascc serve: reading the policy: {}", e.message));
    }
}

/// Read the policy files now and record a change (`by`: watch, reload).
fn reload_policy(sh: &Shared, by: &str) -> Result<mascc_stig_check::policy_watch::Reload, WireError> {
    let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
    Ok(mascc_stig_check::policy_watch::check(&db, &sh.ctx, by)?)
}

/// The server is exiting: its runtime shuts down, and the calls it did not run get no answer (their connections close).
static EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn exiting() -> bool {
    EXITING.load(Ordering::SeqCst)
}

/// A line for the server's logs: serve.log (its stderr), and, when `errors`, errors.log in the state directory.
fn log_line(sh: &Shared, line: &str, errors: bool) {
    eprintln!("{line}");
    if errors {
        mascc_stig_core::home::log_error(Some(&sh.ctx.data_dir), line);
    }
}

/// Run a blocking closure off the async threads.
///
/// A closure that panics: the panic goes on in the caller, where the call's [`answered::Answered`] answers it with
/// `internal` naming the call, and logs it. A closure the runtime cancels never ran: when the server is exiting (its
/// blocking pool shut down before the call's turn came), the call gets no answer, and its connection is closed with
/// the runtime (spec/grpc.md, "Starting and exiting": the client sees the connection closed, never an error the
/// server made up for a call it did not run); at any other time, the call is answered with `internal`, which says so.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, WireError> + Send + 'static) -> Result<T, WireError> {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(_) if exiting() => std::future::pending().await,
        Err(e) => Err(err("internal", format!("mascc serve did not run the call: the runtime cancelled it ({e}) while the server was not exiting. This is a bug in mascc; nothing was done, and the call can be sent again."))),
    }
}

/// The open transaction of a handle's workspace, if it has one.
fn open_txn_id(sh: &Shared, h: &TxnHandle) -> Option<i64> {
    let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
    db.list_txns(Some("open"), Some(&h.workspace_id)).ok()?.last().map(|t| t.id)
}

/// Grant a lease to `session` (`ttl`: seconds; None: the default).
fn lease_grant(sh: &Shared, session: &str, ttl: Option<f64>) -> Result<(leases::Lease, f64), WireError> {
    if session.is_empty() {
        return Err(invalid("lease_grant needs `session`"));
    }
    let ttl = match ttl {
        None => DEFAULT_TTL_S,
        Some(t) if t > 0.0 && t <= MAX_TTL_S => t,
        Some(_) => return Err(invalid(format!("`ttl` is a number of seconds, more than 0 and at most {MAX_TTL_S}"))),
    };
    let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
    let l = sh.leases.lock().unwrap_or_else(|p| p.into_inner()).grant(&db, &sh.ctx, session, Duration::from_secs_f64(ttl))?;
    Ok((l, ttl))
}

fn lease_gone(id: i64) -> WireError {
    err("lease-expired", format!("lease {id} expired or was never granted"))
}

fn lease_keepalive(sh: &Shared, id: i64) -> Result<leases::Lease, WireError> {
    let l = sh.leases.lock().unwrap_or_else(|p| p.into_inner()).keepalive(id).ok_or_else(|| lease_gone(id))?;
    let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
    leases::renew_attached(&db, &sh.ctx, &l.session)?;
    drop(db);
    // Renewed at its start and at its end, as the session's work is: the client's next keepalive is a TTL from the answer.
    sh.leases.lock().unwrap_or_else(|p| p.into_inner()).answered(id).ok_or_else(|| lease_gone(id))
}

/// Revoke a lease: the transactions it expired.
fn lease_revoke(sh: &Shared, id: i64) -> Result<Vec<i64>, WireError> {
    let l = sh.leases.lock().unwrap_or_else(|p| p.into_inner()).revoke(id).ok_or_else(|| lease_gone(id))?;
    let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
    Ok(leases::release(&db, &l, "lease_revoke")?)
}

/// Run one hook event as the hook process would, if its environment digest is the server's, with the caller's identity
/// variables. An empty digest: a caller that is no hook process (an SDK's `hook`), whose event runs in the server's
/// environment with its identity.
fn run_hook(sh: &Shared, env: &str, args: Vec<String>, input: String, cwd: String, elapsed: f64, identity: Vec<(String, String)>) -> Result<mascc_stig_hooks::hook::HookOutput, WireError> {
    if !env.is_empty() && env != sh.env_digest {
        return Err(err("unsupported", "the hook's environment is not the server's: handle the event in the hook"));
    }
    if !Path::new(&cwd).is_absolute() {
        return Err(invalid("`cwd` is an absolute path"));
    }
    let _g = sh.engine.write().unwrap_or_else(|p| p.into_inner());
    let out = std::thread::Builder::new()
        .name("mascc-serve-hook".into())
        .stack_size(HOOK_STACK)
        .spawn(move || mascc_stig_core::env::with_identity(&identity, || mascc_stig_hooks::hook::run_served(&args, &input, Path::new(&cwd), elapsed)))
        .map_err(internal)?
        .join()
        .map_err(|_| internal("the hook event panicked"))?;
    let Some(out) = out else {
        return Err(err("unsupported", "the server does not run this event: handle it in the hook"));
    };
    sh.hooks_served.fetch_add(1, Ordering::Relaxed);
    Ok(out)
}

/// `commit` as a compare-and-swap (spec/grpc.md "Compare-and-swap"): it lands only if the target's tip is still
/// `want_tip` and the store's revision still `want_rev` (when given), else `conflict` with the current values.
fn commit_expect(sh: &Shared, local: &Local, h: &TxnHandle, mut o: LandOptions, want_tip: Option<&str>, want_rev: Option<i64>) -> Result<mascc_stig_sdk::LandResult, WireError> {
    // One conditional landing at a time; a landing by another process (`mascc land`) is caught by the landing's own
    // compare-and-swap from the expected tip.
    let _g = sh.commits.lock().unwrap_or_else(|p| p.into_inner());
    let target = {
        let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
        let ws = db.find_workspace(&h.workspace_id).map_err(internal)?.map(|r| r.workspace).ok_or_else(|| err("not-a-workspace", format!("no workspace {} in this repository's store", h.workspace_id)))?;
        let branch = mascc_stig_git::kinds::branch_of(&ws);
        mascc_stig_check::check::land_target(&db, &sh.ctx, o.target.as_deref(), &ws.locator, Some(&ws.id), branch.as_deref())
            .map_err(internal)?
            .ok_or_else(|| err("no-target", "no target branch found (pass --target <branch>)"))?
    };
    // Work that landed already (mascc's own automatic landing, another caller, or this call sent again after a lost
    // connection): that landing is the answer, not a conflict over the target's move it made.
    if let Some(r) = local.landed(h, &target)? {
        return Ok(r);
    }
    let rev = sh.revision();
    let tip = target_tip(sh, &target);
    if want_tip.is_some_and(|w| Some(w) != tip.as_deref()) {
        return Err(conflict(&target, tip, rev, None));
    }
    if want_rev.is_some_and(|w| w != rev) {
        return Err(conflict(&target, tip, rev, Some(format!("the store's revision is {rev} now"))));
    }
    o.target = Some(target.clone());
    // The landing swaps from the tip the condition was checked against (the expected one), or not at all: a target
    // that moves before the ref update is a conflict, not another attempt.
    match local.commit_from(h, &o, tip.as_deref())? {
        Ok(r) => Ok(r),
        Err(m) => Err(conflict(&m.target, m.tip, sh.revision(), None)),
    }
}

/// The target's tip as the landing reads it: the expected tip is checked against this.
fn target_tip(sh: &Shared, target: &str) -> Option<String> {
    mascc_stig_check::workspaces::target(&sh.ctx, None, target).tip()
}

/// `conflict`, with the current values: the target, its tip and the store's revision.
fn conflict(target: &str, tip: Option<String>, rev: i64, message: Option<String>) -> WireError {
    let message = message.unwrap_or_else(|| format!("{target} moved: its tip is {} now", tip.as_deref().unwrap_or("(none)")));
    WireError { fields: Some(Box::new(ErrorFields { target: Some(target.into()), target_tip: tip, revision: Some(rev), compact_revision: None })), ..err("conflict", message) }
}
