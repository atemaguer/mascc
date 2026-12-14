//! The client side of `mascc serve` (spec/grpc.md) that the hook, the SDK's client backend and the server itself share:
//! where the socket is, connecting to it (also when its path is longer than a socket address holds), the environment
//! digest that decides whether the server may run a hook event for this process, and the hook's `Hook` call.
//!
//! The hook's use is fenced: [`hook_via_server`] gives up within [`CONNECT_BUDGET`] when the socket is missing or
//! does not answer, and the hook then works on the store as it does without a server.

use mascc_proto::v1 as pb;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The server's socket's file name in the state directory (the one that holds `state.db`): the mascc.v1 gRPC service.
pub const SOCKET: &str = "grpc.sock";
/// How long a client waits for the socket to accept and answer its first call before it works on the store directly.
pub const CONNECT_BUDGET: Duration = Duration::from_millis(50);
/// `MASCC_SERVE=off`: the hook doesn't try the socket.
pub const ENV_SERVE: &str = "MASCC_SERVE";

/// `<state dir>/grpc.sock`: where `mascc serve` serves the mascc.v1 gRPC service by default.
pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SOCKET)
}

/// The longest socket path `connect`/`bind` take directly (`sockaddr_un.sun_path`, less its NUL).
#[cfg(target_os = "macos")]
const SUN_PATH_MAX: usize = 103;
#[cfg(not(target_os = "macos"))]
const SUN_PATH_MAX: usize = 107;

/// Connect to the socket at `path`. A path too long for a socket address is reached through its directory (macOS:
/// `connectat`; Linux: `/proc/self/fd/<dir>/<name>`).
pub fn connect(path: &Path) -> std::io::Result<UnixStream> {
    if path.as_os_str().len() <= SUN_PATH_MAX {
        return UnixStream::connect(path);
    }
    long::connect(path)
}

/// Bind a listening socket at `path` (the server). Long paths as in [`connect`].
pub fn bind(path: &Path) -> std::io::Result<UnixListener> {
    if path.as_os_str().len() <= SUN_PATH_MAX {
        return UnixListener::bind(path);
    }
    long::bind(path)
}

mod long {
    //! A socket path longer than a socket address holds (a deep state directory, as in a temporary home): reached
    //! through a short symbolic link to its directory, in a private directory under /tmp that is removed at once.
    use std::io::{Error, ErrorKind, Result};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    fn via_link<T>(path: &Path, f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(Error::new(ErrorKind::InvalidInput, "not a socket path"));
        };
        let dir = if dir.is_absolute() { dir.to_path_buf() } else { std::env::current_dir()?.join(dir) };
        let tmp = tempfile::Builder::new().prefix("mascc-").tempdir_in("/tmp")?;
        let link = tmp.path().join("d");
        std::os::unix::fs::symlink(&dir, &link)?;
        f(&link.join(name))
    }

    pub fn connect(path: &Path) -> Result<UnixStream> {
        via_link(path, |p| UnixStream::connect(p))
    }

    pub fn bind(path: &Path) -> Result<UnixListener> {
        via_link(path, |p| UnixListener::bind(p))
    }
}

/// The variables whose values change what a hook event does (besides its stdin and cwd): every `MASCC_*` but the
/// `MASCC_HOOK` marker and the identity variables (sent in the request), and those that change git, the checks a
/// landing runs, or where files are.
pub fn affects_hook(name: &str) -> bool {
    (name.starts_with("MASCC_") && name != "MASCC_HOOK" && !mascc_stig_core::env::IDENTITY_VARS.contains(&name))
        || name.starts_with("GIT_")
        || name.starts_with("LC_")
        || matches!(name, "HOME" | "PATH" | "CODEX_HOME" | "TZ" | "LANG" | "TMPDIR" | "NO_COLOR")
}

/// A digest of this process's [`affects_hook`] variables. The server runs a hook event only for a hook whose digest
/// is its own: the event must see the environment the hook process would.
pub fn env_digest() -> String {
    let mut vars: Vec<(Vec<u8>, Vec<u8>)> = std::env::vars_os()
        .filter(|(k, _)| k.to_str().is_some_and(affects_hook))
        .map(|(k, v)| {
            use std::os::unix::ffi::OsStrExt;
            (k.as_bytes().to_vec(), v.as_bytes().to_vec())
        })
        .collect();
    vars.sort();
    let mut text = Vec::new();
    for (k, v) in vars {
        text.extend_from_slice(&k);
        text.push(b'=');
        text.extend_from_slice(&v);
        text.push(0);
    }
    mascc_stig_core::home::sha1_hex(&text)
}

/// What a hook event produced: its exit code and what it printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Wait (until `deadline`) for the first bytes the server sends on a new connection, without taking them: its HTTP/2
/// SETTINGS frame, which a server sends as soon as it takes the connection. Some: it answers there.
fn server_spoke(stream: &UnixStream, deadline: Instant) -> Option<()> {
    use std::os::fd::AsRawFd;
    let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
    stream.set_read_timeout(Some(left)).ok()?;
    let mut b = [0u8; 1];
    // SAFETY: recv into a 1-byte buffer we own, on a descriptor we own; MSG_PEEK leaves the byte for the client.
    let n = unsafe { libc::recv(stream.as_raw_fd(), b.as_mut_ptr().cast(), 1, libc::MSG_PEEK) };
    stream.set_read_timeout(None).ok()?;
    (n > 0).then_some(())
}

/// The hook's attempt (spec/grpc.md "What the hook does with a server"): when a server listens on this store's socket
/// and speaks first (its HTTP/2 SETTINGS) within [`CONNECT_BUDGET`] of connecting, it runs the event (the call `Hook`)
/// and this returns what it printed. None: no server, no answer in time, or the server declined (another environment,
/// an event it doesn't run): the caller handles the event itself; nothing was recorded. Once the event was sent, a
/// lost answer is not retried here (the server may have recorded it): the hook answers nothing.
pub fn hook_via_server(data_dir: &Path, args: &[String], input: &str, cwd: &Path, elapsed_ms: f64, wait: Duration) -> Option<HookOutput> {
    if mascc_stig_core::env::env_var(ENV_SERVE).as_deref() == Some("off") {
        return None;
    }
    let path = socket_path(data_dir);
    // No socket file: the common case without a server, one stat.
    std::fs::symlink_metadata(&path).ok()?;
    let started = Instant::now();
    // Connect, and the server's first bytes: it is there and answers, within the budget in all. (No call is made to
    // find out: that would be one more round trip for every event.)
    let stream = connect(&path).ok()?;
    server_spoke(&stream, started + CONNECT_BUDGET)?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    // The connection made above, once: the channel does not connect again.
    let once = std::sync::Mutex::new(Some(stream));
    let once = std::sync::Arc::new(once);
    rt.block_on(async move {
        let channel = mascc_proto::connect_unix(mascc_proto::unix_endpoint(), move || {
            once.lock().unwrap_or_else(|p| p.into_inner()).take().ok_or_else(|| std::io::Error::other("connected once already"))
        });
        let channel = tokio::time::timeout(CONNECT_BUDGET, channel).await.ok()?.ok()?;
        let mut stub = pb::mascc_client::MasccClient::new(channel);
        let req = pb::HookRequest {
            args: args.to_vec(),
            input: input.to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            env: env_digest(),
            elapsed: elapsed_ms + started.elapsed().as_secs_f64() * 1000.0,
            identity: mascc_stig_core::env::identity_of_process().into_iter().collect(),
        };
        let lost = |why: String| {
            // Sent, and no answer: the server may have recorded the event. Say nothing to the agent.
            crate::context::log_error(Some(data_dir), &format!("mascc hook: mascc serve did not answer the event: {why}"));
            Some(HookOutput::default())
        };
        match tokio::time::timeout(wait, stub.hook(req)).await {
            Ok(Ok(r)) => {
                let r = r.into_inner();
                Some(HookOutput { code: r.exit, stdout: r.stdout, stderr: r.stderr })
            }
            // Declined before running it: the server's own error (unsupported, invalid), or a server without the call.
            Ok(Err(s)) if mascc_proto::error_detail(&s).is_some() || s.code() == tonic::Code::Unimplemented => None,
            Ok(Err(s)) => lost(s.to_string()),
            Err(_) => lost(format!("no answer within {} ms", wait.as_millis())),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_affects_a_hook() {
        assert!(affects_hook("MASCC_NOW"));
        assert!(!affects_hook("MASCC_HOOK"));
        assert!(affects_hook("GIT_DIR"));
        assert!(affects_hook("PATH"));
        assert!(!affects_hook("TERM"));
        assert!(!affects_hook("PWD"));
    }

    #[test]
    fn long_socket_paths() {
        use std::io::{BufRead, BufReader, Write};
        let d = tempfile::tempdir().unwrap();
        let deep = d.path().join("x".repeat(60)).join("y".repeat(60));
        std::fs::create_dir_all(&deep).unwrap();
        let p = deep.join(SOCKET);
        assert!(p.as_os_str().len() > SUN_PATH_MAX);
        let l = bind(&p).unwrap();
        assert!(p.exists());
        let t = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            s.write_all(b"hi\n").unwrap();
        });
        let s = connect(&p).unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        assert_eq!(line, "hi\n");
        t.join().unwrap();
    }

    #[test]
    fn no_socket_no_attempt() {
        let d = tempfile::tempdir().unwrap();
        assert!(hook_via_server(d.path(), &[], "{}", d.path(), 0.0, Duration::from_secs(1)).is_none());
        // Nothing to wait on: no socket file, no connection attempt (a stale socket file is refused by the system).
        assert!(!socket_path(d.path()).exists());
    }

    /// The hook's wait for a silent socket (spec/daemon.md: 50 ms). Wall time, so the bounds point where load can't
    /// fail them: no earlier than the budget (a busy machine only makes it later), and within a slack after it that
    /// no machine load plausibly reaches but a wait for the event's answer (`wait`, 5 s here) or for ever would.
    #[test]
    fn a_socket_that_does_not_answer_is_given_up_within_the_budget() {
        assert_eq!(CONNECT_BUDGET, Duration::from_millis(50));
        let d = tempfile::tempdir().unwrap();
        let _l = bind(&socket_path(d.path())).unwrap(); // listens, never accepts
        let t = Instant::now();
        assert!(hook_via_server(d.path(), &[], "{}", d.path(), 0.0, Duration::from_secs(5)).is_none());
        let e = t.elapsed();
        assert!(e >= CONNECT_BUDGET && e < CONNECT_BUDGET + Duration::from_secs(1), "{e:?}");
    }

    #[test]
    fn a_stale_socket_file_is_refused_at_once() {
        let d = tempfile::tempdir().unwrap();
        drop(bind(&socket_path(d.path())).unwrap()); // the file stays, nobody listens
        assert!(socket_path(d.path()).exists());
        assert_eq!(connect(&socket_path(d.path())).map_err(|e| e.kind()).err(), Some(std::io::ErrorKind::ConnectionRefused));
        assert!(hook_via_server(d.path(), &[], "{}", d.path(), 0.0, Duration::from_secs(5)).is_none());
    }
}
