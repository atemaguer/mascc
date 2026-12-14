//! Shared helpers of the `serve` group's tests. Everything here is re-exported at the crate root
//! (`pub use ext_serve::*` in lib.rs).
//!
//! `mascc serve` for a sandbox ([`Server`]; its gRPC client is ext_grpc.rs's `GrpcConn`), a socket that accepts and
//! never answers ([`silent_socket`]), a stale one that refuses ([`stale_socket`]), and the harness switch
//! `MASCC_TEST_SERVE=1` ([`serve_for_sandbox`]): a server per sandbox, for running the whole suite with one.
//!
//! Socket paths in a temporary HOME are longer than a socket address holds (104 bytes on macOS): connections go
//! through a short symbolic link to the state directory, and a listener is bound at a short path and renamed into
//! place.

use crate::{grpc_socket, wait_grpc_answering, Sandbox};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// The switch: `MASCC_TEST_SERVE=1` starts a server for every sandbox after its setup.
pub const TEST_SERVE: &str = "MASCC_TEST_SERVE";

/// Connect through a short link to the socket's directory.
pub fn connect_socket(path: &Path) -> std::io::Result<UnixStream> {
    let tmp = tempfile::Builder::new().prefix("mconf-").tempdir_in("/tmp")?;
    let link = tmp.path().join("d");
    std::os::unix::fs::symlink(path.parent().expect("a directory"), &link)?;
    UnixStream::connect(link.join(path.file_name().expect("a name")))
}

/// A listener at `path` that never accepts (connections wait in its backlog): a server that doesn't answer.
pub fn silent_socket(path: &Path) -> UnixListener {
    let tmp = tempfile::Builder::new().prefix("mconf-").tempdir_in("/tmp").expect("a temp dir");
    let short = tmp.path().join("s");
    let l = UnixListener::bind(&short).expect("bind");
    std::fs::rename(&short, path).expect("move the socket into place");
    l
}

/// A stale socket file at `path`: a dead server's, which refuses connections.
///
/// Not `drop(silent_socket(path))`: on macOS a new socket is not close-on-exec until just after it is made, so a
/// process that another test thread spawns in that moment inherits the listener and keeps it open for its life
/// (measured: about 1 in 10 sockets, with six threads spawning). The "stale" socket then accepts connections into
/// its backlog and never answers, until that process exits and resets them: the client's `hello` waits, or fails
/// with "broken pipe" or end-of-file. So the socket is bound, closed and checked to refuse before it is moved into
/// place, again until it does.
pub fn stale_socket(path: &Path) {
    let tmp = tempfile::Builder::new().prefix("mconf-").tempdir_in("/tmp").expect("a temp dir");
    let short = tmp.path().join("s");
    for _ in 0..100 {
        drop(UnixListener::bind(&short).expect("bind"));
        match UnixStream::connect(&short) {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                std::fs::rename(&short, path).expect("move the socket into place");
                return;
            }
            _ => std::fs::remove_file(&short).expect("remove the socket"),
        }
    }
    panic!("no socket that refuses connections at {}", short.display());
}

/// `mascc serve` for a sandbox, stopped when dropped.
pub struct Server {
    pub child: Child,
    /// Its socket, `<state dir>/grpc.sock`.
    pub socket: PathBuf,
}

impl Server {
    /// Start one in the sandbox's main checkout, with the sandbox's environment (so that its hooks are served), and
    /// wait until it answers. `args`: more options (`--history 3`).
    #[track_caller]
    pub fn start(sb: &Sandbox, args: &[&str]) -> Server {
        Server::start_env(sb, args, &[])
    }

    /// Start one without waiting for it to answer (for watching it start).
    pub fn spawn(sb: &Sandbox, args: &[&str]) -> Server {
        Server { child: spawn_server(sb, args, &[], Stdio::null()), socket: grpc_socket(sb) }
    }

    #[track_caller]
    pub fn start_env(sb: &Sandbox, args: &[&str], env: &[(&str, &str)]) -> Server {
        let socket = grpc_socket(sb);
        let child = spawn_server(sb, args, env, Stdio::piped());
        let mut s = Server { child, socket };
        let t = std::time::Instant::now();
        if !wait_grpc_answering(&s.socket, Duration::from_secs(10)) {
            // Whether it exited (and why) or is still starting: its stderr says, once it is stopped.
            let exited = s.child.try_wait().ok().flatten();
            let _ = s.child.kill();
            let status = s.child.wait();
            let mut err = String::new();
            if let Some(mut e) = s.child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut e, &mut err);
            }
            panic!("mascc serve did not answer on {} in {:?} (exited before: {exited:?}, then {status:?}); its stderr:\n{err}", s.socket.display(), t.elapsed());
        }
        s
    }

    /// Its socket.
    pub fn grpc_socket(&self) -> PathBuf {
        self.socket.clone()
    }

    /// A gRPC connection (no options metadata).
    pub fn grpc(&self) -> crate::GrpcConn {
        crate::GrpcConn::open(&self.socket)
    }

    /// Send it SIGTERM, without waiting.
    pub fn terminate(&self) {
        // SAFETY: a signal to our own child.
        unsafe { libc_kill(self.child.id() as i32, 15) };
    }

    /// Stop it (SIGTERM) and return its exit code.
    pub fn stop(mut self) -> Option<i32> {
        self.terminate();
        let code = self.child.wait().ok().and_then(|s| s.code());
        std::mem::forget(self);
        code
    }
}

extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_server(sb: &Sandbox, args: &[&str], env: &[(&str, &str)], err: Stdio) -> Child {
    let (cmd, pre) = sb.bin.split_first().expect("a mascc command line");
    Command::new(cmd)
        .args(pre)
        .arg("serve")
        .args(args)
        .current_dir(&sb.main)
        .env_clear()
        .envs(sb.process_env(env))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(err)
        .spawn()
        .expect("start mascc serve")
}

/// A sandbox that never gets the switch's server: the serve tests start and stop their own.
pub fn own_server_sandbox(o: crate::RepoOptions) -> Sandbox {
    Sandbox::with(o.env(TEST_SERVE, "0"))
}

/// MASCC_TEST_SERVE=1: a server for this sandbox (it exits with the test process, or when the sandbox is removed).
/// Called after the sandbox's setup; nothing without the switch, or without a store.
pub fn serve_for_sandbox(sb: &Sandbox) {
    // A sandbox whose own environment says MASCC_TEST_SERVE=0 starts its servers itself (tests/serve_grpc.rs).
    let own = sb.extra_env().get(TEST_SERVE).cloned();
    if std::env::var(TEST_SERVE).as_deref() != Ok("1") || own.as_deref() == Some("0") || sb.try_store_path().is_err() {
        return;
    }
    let pid = std::process::id().to_string();
    let child = spawn_server(sb, &["--exit-with", &pid], &[], Stdio::null());
    std::mem::forget(child); // it stops itself
    assert!(wait_grpc_answering(&grpc_socket(sb), Duration::from_secs(10)), "MASCC_TEST_SERVE: mascc serve did not answer");
}
