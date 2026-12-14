//! `mascc serve` (spec/grpc.md): one long-running server per store, serving the mascc.v1 gRPC service on the Unix
//! socket `<state dir>/grpc.sock`. One global revision, the store's; leases with keep-alive; `Watch` from a revision
//! (`compacted` when the server no longer keeps it); compare-and-swap on `Commit` (`expect`); the SDK's operations
//! (mascc-stig-sdk's in-process backend); and the hook's events (`Hook`: the event as `mascc hook` would handle it, in the
//! server's process).
//!
//! The server is never required: everything works on the store without it, and the hook and the SDK's client fall
//! back to the store when the socket doesn't answer within 50 ms. tokio is used here, in mascc-stig-sdk's client and in the
//! hook's call (mascc-stig-hooks `serve`) only.

pub mod events;
pub mod gateway;
pub mod leases;
mod server;
pub mod tls;
pub mod tokens;

use std::path::PathBuf;
use std::time::Duration;

pub use mascc_stig_hooks::serve::{socket_path, SOCKET};

/// The server's version (mascc's), in `Open` and `Status` as `version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The server's name in `Open` and `Status`: `mascc/<version>`.
pub const SERVER: &str = concat!("mascc/", env!("CARGO_PKG_VERSION"));
/// How many events a server keeps for `Watch` by default.
pub const DEFAULT_HISTORY: usize = 10_000;
/// How often the server reads the store's new events and expires leases, by default.
pub const DEFAULT_TICK: Duration = Duration::from_millis(50);

/// `mascc serve`'s exit code when another server already serves the store.
pub const EXIT_ANOTHER_SERVER: i32 = 3;
/// `mascc serve`'s exit code when mascc is not enabled for the repository.
pub const EXIT_NOT_ENABLED: i32 = 4;

/// Options of [`run`].
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// A directory in the repository whose store is served.
    pub dir: PathBuf,
    /// Events kept for `watch` (`--history`).
    pub history: usize,
    /// `--tick`.
    pub tick: Duration,
    /// `--exit-with <pid>`: exit when that process is gone (tests start a server per sandbox).
    pub exit_with: Option<i32>,
    /// `--grpc <address>`: where the server listens. None: `<state dir>/grpc.sock`.
    pub address: Option<mascc_proto::Address>,
    /// `--listen <host:port>`: also serve TCP with TLS and bearer tokens (clients on other machines).
    pub listen: Option<mascc_proto::Address>,
    /// `--tls-cert`, `--tls-key`: the server's certificate and key (PEM). None: `<state dir>/tls/cert.pem`, `key.pem`.
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// `--tokens <file>`: the tokens file (token → user). None: `<state dir>/tokens.json`.
    pub tokens: Option<PathBuf>,
}

impl ServeOptions {
    pub fn new(dir: impl Into<PathBuf>) -> ServeOptions {
        ServeOptions { dir: dir.into(), history: DEFAULT_HISTORY, tick: DEFAULT_TICK, exit_with: None, address: None, listen: None, tls_cert: None, tls_key: None, tokens: None }
    }
}

/// Serve until SIGINT or SIGTERM, until its socket file is removed or replaced, or until `exit_with` is gone. Exit
/// codes: 0; 1 (not a repository, an error); [`EXIT_ANOTHER_SERVER`]; [`EXIT_NOT_ENABLED`].
pub fn run(o: ServeOptions) -> i32 {
    let Some(ctx) = mascc_stig_git::context::RepoContext::resolve(&o.dir) else {
        eprintln!("mascc: not inside a git repository");
        return 1;
    };
    if !ctx.is_enabled() {
        eprintln!("mascc: not enabled for this repo (run `mascc setup`)");
        return EXIT_NOT_ENABLED;
    }
    match server::start(ctx, &o) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("mascc serve: {e}");
            1
        }
    }
}
