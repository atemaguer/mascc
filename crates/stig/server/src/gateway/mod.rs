//! `mascc gateway --config <file>` (spec/grpc.md "Gateways"; docs/sandboxes.md): a sandbox's one link out.
//!
//! A sandbox is an isolated machine with no network of its own. The operator runs the gateway outside the sandboxes
//! and mounts one Unix socket into each. On that socket the gateway serves two things, told apart by the first bytes
//! of a connection:
//!
//! - **gRPC** (an HTTP/2 connection preface): every request is relayed to the coordinator (`mascc serve --listen`)
//!   over TLS, with the gateway's token (`role: gateway` in the coordinator's tokens file) and the sandbox's identity
//!   as the operator configured it (`mascc-identity-user`, `-agent`, `-sandbox`). What the sandbox sent as a token or
//!   as identity is dropped first. The coordinator believes the identity only because the token is a gateway's.
//! - **git** (a `mascc-git/1` request line, from the remote helper [`helper`]): `git upload-pack` or `git
//!   receive-pack` on the sandbox's shared remote ([`git`]); nothing else.
//!
//! Every request is written to the gateway's log ([`log`]), the monitored channel.

pub mod config;
pub mod git;
pub mod helper;
pub mod log;

use std::convert::Infallible;
use mascc_stig_core::fsid::{self, FileId};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tower::{Service, ServiceExt};

use config::Sandbox;
use log::{record, Log};

/// How long a connection may take to send its first bytes.
const FIRST_BYTES: Duration = Duration::from_secs(10);
/// How long the gateway waits to reach the coordinator (the connection and the TLS handshake).
const CONNECT: Duration = Duration::from_secs(10);

/// One sandbox's relay: its configuration, its channel to the coordinator, the gateway's token.
struct Relay {
    sb: Sandbox,
    channel: tonic::transport::Channel,
    token: http::HeaderValue,
    identity: Vec<(&'static str, http::HeaderValue)>,
    log: Arc<Log>,
}

/// Run the gateway with the configuration at `config_path` until SIGINT or SIGTERM. Exit 0 when stopped; 1 when the
/// configuration, a token file, a CA file or a socket is wrong.
pub fn run(config_path: &Path) -> i32 {
    let cfg = match config::load(config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mascc gateway: {e}");
            return 1;
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("mascc-gateway").enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("mascc gateway: {e}");
            return 1;
        }
    };
    let code = rt.block_on(serve(cfg));
    rt.shutdown_timeout(Duration::from_millis(500));
    code
}

/// A relay for each sandbox and its bound socket.
fn prepare(cfg: &config::Config, log: &Arc<Log>) -> Result<Vec<(Arc<Relay>, tokio::net::UnixListener, FileId)>, String> {
    let mut out = Vec::new();
    for sb in &cfg.sandboxes {
        let token = config::read_token(&sb.token_file)?;
        let ca = match &sb.ca {
            Some(p) => Some(std::fs::read(p).map_err(|e| format!("the CA file {}: {e}", p.display()))?),
            None => None,
        };
        let address = mascc_proto::Address::parse(&sb.coordinator).map_err(|e| format!("{}: {e}", sb.coordinator))?;
        let channel = mascc_proto::tls_endpoint(&address, ca.as_deref(), CONNECT).map_err(|e| format!("the coordinator {}: {e}", sb.coordinator))?.connect_lazy();
        if let Some(r) = &sb.remote {
            if !r.is_dir() {
                return Err(format!("the sandbox {}: its remote {} is not a repository on this machine", sb.id, r.display()));
            }
        }
        let header = |v: &str| http::HeaderValue::from_str(v).map_err(|_| format!("the sandbox {}: {v:?} can't go in a header", sb.id));
        let identity = vec![(mascc_proto::IDENTITY_USER, header(&sb.user)?), (mascc_proto::IDENTITY_AGENT, header(&sb.agent)?), (mascc_proto::IDENTITY_SANDBOX, header(&sb.id)?)];
        let token = http::HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| format!("the token file {} holds no token", sb.token_file.display()))?;
        let (listener, id) = bind(&sb.socket, sb.socket_mode).map_err(|e| format!("the socket of the sandbox {}, {}: {e}", sb.id, sb.socket.display()))?;
        out.push((Arc::new(Relay { sb: sb.clone(), channel, token, identity, log: log.clone() }), listener, id));
    }
    Ok(out)
}

async fn serve(cfg: config::Config) -> i32 {
    let log = match Log::open(&cfg.log) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            eprintln!("mascc gateway: {e}");
            return 1;
        }
    };
    let relays = match prepare(&cfg, &log) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("mascc gateway: {e}");
            return 1;
        }
    };
    let mut sockets: Vec<(PathBuf, FileId)> = Vec::new();
    for (relay, listener, id) in relays {
        let sb = &relay.sb;
        let git = sb.remote.as_ref().map(|r| r.display().to_string()).unwrap_or_else(|| "none".into());
        eprintln!("mascc gateway: sandbox {} ({}, agent {}) on {} to {}; git: {git}", sb.id, sb.user, sb.agent, sb.socket.display(), sb.coordinator);
        sockets.push((sb.socket.clone(), id));
        tokio::spawn(accept(relay, listener));
    }
    eprintln!("mascc gateway: relaying for {} sandbox{}; log: {}", sockets.len(), if sockets.len() == 1 { "" } else { "es" }, log.path().display());
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending::<()>().await } } => {}
    }
    for (path, id) in sockets {
        if fsid::path_nofollow(&path).is_some_and(|now| now.same(&id)) {
            let _ = std::fs::remove_file(&path);
        }
    }
    0
}

/// Bind a sandbox's socket (a stale socket file there replaced; any other file refused) with its mode.
fn bind(path: &Path, mode: u32) -> std::io::Result<(tokio::net::UnixListener, FileId)> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() => {
            if mascc_stig_hooks::serve::connect(path).is_ok() {
                return Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "another process listens there"));
            }
            std::fs::remove_file(path)?;
        }
        Ok(_) => return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "a file that is not a socket is there")),
        Err(_) => {}
    }
    let l = mascc_stig_hooks::serve::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    let id = fsid::of(path, &std::fs::symlink_metadata(path)?);
    l.set_nonblocking(true)?;
    Ok((tokio::net::UnixListener::from_std(l)?, id))
}

async fn accept(relay: Arc<Relay>, listener: tokio::net::UnixListener) {
    loop {
        match listener.accept().await {
            Ok((s, _)) => {
                tokio::spawn(connection(relay.clone(), s));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// One connection from a sandbox: gRPC or git, by its first bytes.
async fn connection(relay: Arc<Relay>, mut s: tokio::net::UnixStream) {
    let started = SystemTime::now();
    let mut head = [0u8; 4];
    let got = tokio::time::timeout(FIRST_BYTES, s.read_exact(&mut head)).await;
    if !matches!(got, Ok(Ok(_))) {
        return; // closed (or silent) before saying anything: nothing was asked
    }
    let stream = Prefixed { prefix: head.to_vec(), at: 0, inner: s };
    if &head == b"PRI " {
        let io = hyper_util::rt::TokioIo::new(crate::server::inbound::Inbound::new(stream));
        let svc = hyper::service::service_fn(move |req| relay.clone().call(req));
        let _ = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new()).serve_connection(io, svc).await;
    } else if head[..] == git::MAGIC.as_bytes()[..4] {
        git::serve(stream, &relay.sb, &relay.log).await;
    } else {
        let mut r = record(&relay.sb, started, "refused");
        r["result"] = json!("error");
        r["message"] = json!("neither gRPC (HTTP/2) nor a git request");
        relay.log.write(r);
    }
}

impl Relay {
    /// Relay one gRPC request to the coordinator, with the gateway's token and the sandbox's identity.
    async fn call(self: Arc<Self>, req: http::Request<hyper::body::Incoming>) -> Result<http::Response<Logged>, Infallible> {
        let started = SystemTime::now();
        let method = req.uri().path().to_string();
        let mut rec = record(&self.sb, started, "grpc");
        rec["method"] = json!(method);
        let (mut parts, body) = req.into_parts();
        let h = &mut parts.headers;
        h.remove(http::header::AUTHORIZATION);
        for k in mascc_proto::IDENTITY_METADATA {
            h.remove(*k);
        }
        h.insert(http::header::AUTHORIZATION, self.token.clone());
        for (k, v) in &self.identity {
            h.insert(*k, v.clone());
        }
        let req = http::Request::from_parts(parts, tonic::body::Body::new(body));
        let mut ch = self.channel.clone();
        let answer = match ch.ready().await {
            Ok(ch) => ch.call(req).await,
            Err(e) => Err(e),
        };
        let resp = match answer {
            Ok(r) => r,
            Err(e) => {
                let mut msg = e.to_string();
                let mut src = std::error::Error::source(&e);
                while let Some(s) = src {
                    msg = format!("{msg}: {s}");
                    src = s.source();
                }
                tonic::Status::unavailable(format!("mascc gateway: the coordinator {} does not answer: {msg}", self.sb.coordinator)).into_http::<tonic::body::Body>()
            }
        };
        let (parts, body) = resp.into_parts();
        let status = grpc_status(&parts.headers);
        let logged = Logged { inner: body, log: self.log.clone(), started, rec: Some(rec), status };
        Ok(http::Response::from_parts(parts, logged))
    }
}

/// The gRPC status in a header map (a trailers-only response's headers, or the trailers): code and message.
fn grpc_status(h: &http::HeaderMap) -> Option<(i64, String)> {
    let code = h.get("grpc-status")?.to_str().ok()?.trim().parse::<i64>().ok()?;
    let message = h.get("grpc-message").and_then(|m| m.to_str().ok()).map(percent_decode).unwrap_or_default();
    Some((code, message))
}

/// grpc-message is percent-encoded.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Why an answer ended without a gRPC status.
enum Gone {
    /// The sandbox stopped reading (dropped the call).
    Sandbox,
    /// The coordinator's stream broke.
    Broke(String),
}

/// The coordinator's answer on its way to the sandbox: when it ends (or the sandbox goes away), its request is
/// written to the log with the gRPC status it ended with.
struct Logged {
    inner: tonic::body::Body,
    log: Arc<Log>,
    started: SystemTime,
    rec: Option<Value>,
    status: Option<(i64, String)>,
}

impl Logged {
    fn finish(&mut self, error: Option<Gone>) {
        let Some(mut rec) = self.rec.take() else { return };
        rec["ms"] = json!(self.started.elapsed().map(|d| d.as_millis() as i64).unwrap_or(0));
        match (&self.status, error) {
            (Some((0, _)), _) => {
                rec["status"] = json!(0);
                rec["result"] = json!("ok");
            }
            (Some((code, message)), _) => {
                rec["status"] = json!(code);
                rec["result"] = json!("error");
                rec["message"] = json!(message);
            }
            (None, Some(Gone::Sandbox)) => {
                rec["result"] = json!("cancelled");
                rec["message"] = json!("the sandbox ended the call before its answer ended (a watch it stopped, a client that exited)");
            }
            (None, Some(Gone::Broke(e))) => {
                rec["result"] = json!("error");
                rec["message"] = json!(format!("the coordinator's answer broke off: {e}"));
            }
            (None, None) => {
                rec["result"] = json!("error");
                rec["message"] = json!("the answer ended without a gRPC status");
            }
        }
        self.log.write(rec);
    }
}

impl http_body::Body for Logged {
    type Data = Bytes;
    type Error = tonic::Status;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<http_body::Frame<Bytes>, tonic::Status>>> {
        let this = &mut *self;
        let r = Pin::new(&mut this.inner).poll_frame(cx);
        match &r {
            Poll::Ready(Some(Ok(f))) => {
                if let Some(s) = f.trailers_ref().and_then(grpc_status) {
                    this.status = Some(s);
                }
            }
            Poll::Ready(Some(Err(e))) => this.finish(Some(Gone::Broke(e.to_string()))),
            Poll::Ready(None) => this.finish(None),
            Poll::Pending => {}
        }
        r
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for Logged {
    fn drop(&mut self) {
        self.finish(Some(Gone::Sandbox));
    }
}

/// A stream whose first bytes were read already: they are read again first.
struct Prefixed<S> {
    prefix: Vec<u8>,
    at: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.at < this.prefix.len() {
            let n = (this.prefix.len() - this.at).min(buf.remaining());
            buf.put_slice(&this.prefix[this.at..this.at + n]);
            this.at += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grpc_messages_are_percent_decoded() {
        assert_eq!(percent_decode("the%20workspace%20is%20alice%27s"), "the workspace is alice's");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }
}
