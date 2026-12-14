//! Shared helpers of the `serve` group's gRPC tests: a client of `mascc serve`'s mascc.v1 service ([`GrpcConn`]),
//! with stubs generated from proto/mascc/v1 by this crate's build script (the public definition only; the suite
//! links no mascc crate). Re-exported at the crate root.
//!
//! The client is synchronous: each call runs on the connection's own tokio runtime. A connection carries its
//! options (`mascc-options-bin`) on every call, as spec/grpc.md asks.

use crate::Sandbox;
use prost::Message;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The mascc.v1 messages and the client stub, generated from proto/mascc/v1.
#[allow(clippy::all, clippy::pedantic)]
pub mod pb {
    tonic::include_proto!("mascc.v1");
}

pub use pb::mascc_client::MasccClient;

/// The metadata entry of a call that carries the connection's options.
pub const OPTIONS_METADATA: &str = "mascc-options-bin";

/// `<state dir>/grpc.sock` of the sandbox's store.
pub fn grpc_socket(sb: &Sandbox) -> PathBuf {
    sb.store_path().parent().expect("the state directory").join("grpc.sock")
}

/// Adds the connection's options to every call.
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

pub type Stub = MasccClient<tonic::codegen::InterceptedService<tonic::transport::Channel, WithOptions>>;

/// google.rpc (proto/google/rpc/status.proto): the envelope of a failed call's details.
#[allow(clippy::all, clippy::pedantic)]
pub mod rpc {
    tonic::include_proto!("google.rpc");
}

use rpc::Status as RpcStatus;

/// A failed call: its gRPC code and its mascc error detail.
#[derive(Debug, Clone)]
pub struct Failed {
    pub status: tonic::Code,
    pub error: Box<pb::MasccError>,
}

impl Failed {
    pub fn code(&self) -> &str {
        &self.error.code
    }
}

/// The mascc error detail of a status. Every error the service answers carries one; a status without one is the
/// transport's (the connection refused or closed): code "transport".
pub fn failed(s: &tonic::Status) -> Failed {
    let detail = RpcStatus::decode(s.details())
        .ok()
        .and_then(|st| st.details.into_iter().find(|a| a.type_url == "type.googleapis.com/mascc.v1.MasccError"))
        .and_then(|a| pb::MasccError::decode(a.value.as_slice()).ok());
    let error = detail.unwrap_or_else(|| pb::MasccError { code: "transport".into(), message: format!("{s:?}"), ..Default::default() });
    Failed { status: s.code(), error: Box::new(error) }
}

/// Connect through a short link to the socket's directory (socket paths in a temporary HOME are too long).
fn connect_short(path: &Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    crate::connect_socket(path)
}

/// A connection to the gRPC service.
pub struct GrpcConn {
    pub rt: tokio::runtime::Runtime,
    pub stub: Stub,
    /// The channel under the stub (for hand-made requests).
    pub channel: tonic::transport::Channel,
}

impl GrpcConn {
    /// Connect with no options metadata (the defaults). Does not call Open.
    pub fn open(socket: &Path) -> GrpcConn {
        GrpcConn::try_open(socket, None).unwrap_or_else(|e| panic!("connect to {}: {e}", socket.display()))
    }

    /// Connect, carrying `options` on every call (None: no metadata). Does not call Open.
    pub fn try_open(socket: &Path, options: Option<&pb::ConnectionOptions>) -> Result<GrpcConn, String> {
        GrpcConn::try_open_with(socket, options, None)
    }

    /// Connect with an HTTP/2 flow-control window of `window` bytes (per stream and per connection): a client that
    /// reads its streams slowly, as the server sees it, once that much is unread.
    pub fn open_with_window(socket: &Path, window: u32) -> GrpcConn {
        GrpcConn::try_open_with(socket, None, Some(window)).unwrap_or_else(|e| panic!("connect to {}: {e}", socket.display()))
    }

    fn try_open_with(socket: &Path, options: Option<&pb::ConnectionOptions>, window: Option<u32>) -> Result<GrpcConn, String> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().map_err(|e| e.to_string())?;
        let path = socket.to_path_buf();
        let channel = rt
            .block_on(async move {
                tonic::transport::Endpoint::from_static("http://conformance.invalid")
                    .connect_timeout(Duration::from_secs(2))
                    .initial_stream_window_size(window)
                    .initial_connection_window_size(window)
                    .connect_with_connector(tower::service_fn(move |_: tonic::codegen::http::Uri| {
                        let path = path.clone();
                        async move {
                            let s = connect_short(&path)?;
                            s.set_nonblocking(true)?;
                            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tokio::net::UnixStream::from_std(s)?))
                        }
                    }))
                    .await
            })
            .map_err(|e| format!("{e:?}"))?;
        let stub = MasccClient::with_interceptor(channel.clone(), WithOptions(options.map(|o| o.encode_to_vec())));
        Ok(GrpcConn { rt, stub, channel })
    }

    /// One call: its response, or the failure with its mascc error.
    pub fn call<T, F, Fut>(&self, f: F) -> Result<T, Failed>
    where
        F: FnOnce(Stub) -> Fut,
        Fut: std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    {
        self.rt.block_on(f(self.stub.clone())).map(tonic::Response::into_inner).map_err(|s| failed(&s))
    }

    /// One call that must succeed.
    pub fn ok<T, F, Fut>(&self, what: &str, f: F) -> T
    where
        F: FnOnce(Stub) -> Fut,
        Fut: std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    {
        self.call(f).unwrap_or_else(|e| panic!("{what}: {e:?}"))
    }

    pub fn revision(&self) -> i64 {
        self.ok("Revision", |mut c| async move { c.revision(pb::RevisionRequest {}).await }).header.expect("a header").revision
    }

    pub fn begin(&self, workspace: &Path, agent: &str, session: &str) -> pb::TxnHandle {
        let locate = pb::WorkspaceLocator { kind: "git-worktree".into(), locator: workspace.to_string_lossy().into_owned() };
        let req = pb::BeginRequest { r#where: Some(pb::begin_request::Where::Locate(locate)), agent: Some(agent.into()), session: Some(session.into()), task: None, owner: None };
        self.ok("Begin", |mut c| async move { c.begin(req).await }).txn.expect("a handle")
    }

    pub fn observe(&self, txn: &pb::TxnHandle, o: pb::observation::Kind) -> Result<pb::ObserveResponse, Failed> {
        let req = pb::ObserveRequest { txn: Some(txn.clone()), observation: Some(pb::Observation { kind: Some(o) }) };
        self.call(|mut c| async move { c.observe(req).await })
    }

    pub fn invalidations(&self, txn: &pb::TxnHandle) -> Result<pb::InvalidationsResponse, Failed> {
        let req = pb::InvalidationsRequest { txn: Some(txn.clone()), ..Default::default() };
        self.call(|mut c| async move { c.invalidations(req).await })
    }

    pub fn txn_lease(&self, txn: &pb::TxnHandle) -> Option<pb::TxnLease> {
        let req = pb::TxnLeaseRequest { txn: Some(txn.clone()) };
        self.ok("TxnLease", |mut c| async move { c.txn_lease(req).await }).lease
    }

    pub fn status(&self) -> pb::StatusResponse {
        self.ok("Status", |mut c| async move { c.status(pb::StatusRequest {}).await })
    }

    /// Start a watch: its first response (created, or the failure), and the stream.
    pub fn watch(&self, req: pb::WatchRequest) -> Result<GrpcWatch<'_>, Failed> {
        let mut stream = self.call(|mut c| async move { c.watch(req).await })?;
        let first = self.rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), stream.message()).await });
        let created = match first {
            Ok(Ok(Some(m))) => match m.kind {
                Some(pb::watch_response::Kind::Created(c)) => c,
                other => panic!("the first response of a watch is `created`: {other:?}"),
            },
            Ok(Err(s)) => return Err(failed(&s)),
            other => panic!("no first response of a watch: {other:?}"),
        };
        Ok(GrpcWatch { conn: self, stream, created })
    }
}

impl GrpcConn {
    /// Subscribe to the event stream: its first response (`started`, or the failure), and the stream.
    pub fn events(&self, req: pb::EventsRequest) -> Result<GrpcEvents<'_>, Failed> {
        let mut stream = self.call(|mut c| async move { c.events(req).await })?;
        let first = self.rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), stream.message()).await });
        let started = match first {
            Ok(Ok(Some(m))) => match m.kind {
                Some(pb::events_response::Kind::Started(s)) => s,
                other => panic!("the first response of Events is `started`: {other:?}"),
            },
            Ok(Err(s)) => return Err(failed(&s)),
            other => panic!("no first response of Events: {other:?}"),
        };
        Ok(GrpcEvents { conn: self, stream, started, ended: false })
    }
}

/// An event subscription's stream.
pub struct GrpcEvents<'a> {
    conn: &'a GrpcConn,
    stream: tonic::Streaming<pb::EventsResponse>,
    pub started: pb::EventsStarted,
    /// The stream ended (after a gap, or the server's end).
    pub ended: bool,
}

impl GrpcEvents<'_> {
    /// The responses until `until(responses so far)` holds, the stream ended, or `limit` passed.
    pub fn until(&mut self, limit: Duration, done: impl Fn(&[pb::EventsResponse]) -> bool) -> Vec<pb::EventsResponse> {
        let deadline = Instant::now() + limit;
        let mut out = vec![];
        while !done(&out) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match self.conn.rt.block_on(async { tokio::time::timeout(left, self.stream.message()).await }) {
                Ok(Ok(Some(m))) => out.push(m),
                Ok(Ok(None)) | Ok(Err(_)) => {
                    self.ended = true;
                    break;
                }
                Err(_) => break,
            }
        }
        out
    }

    /// The events of the responses until `n` events came (or the stream ended, or `limit` passed).
    pub fn take(&mut self, n: usize, limit: Duration) -> Vec<pb::EventsResponse> {
        self.until(limit, |r| r.iter().filter(|m| matches!(m.kind, Some(pb::events_response::Kind::Event(_)))).count() >= n)
    }
}

/// The events of an Events stream's responses.
pub fn stream_events(ms: &[pb::EventsResponse]) -> Vec<pb::Event> {
    ms.iter()
        .filter_map(|m| match &m.kind {
            Some(pb::events_response::Kind::Event(e)) => Some(e.clone()),
            _ => None,
        })
        .collect()
}

/// A watch's stream.
pub struct GrpcWatch<'a> {
    conn: &'a GrpcConn,
    stream: tonic::Streaming<pb::WatchResponse>,
    pub created: pb::WatchCreated,
}

impl GrpcWatch<'_> {
    /// The responses until `n` events came, the stream ended, or `limit` passed.
    pub fn events(&mut self, n: usize, limit: Duration) -> Vec<pb::WatchResponse> {
        let until = Instant::now() + limit;
        let mut out = vec![];
        while out.iter().filter(|m: &&pb::WatchResponse| matches!(m.kind, Some(pb::watch_response::Kind::Event(_)))).count() < n {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match self.conn.rt.block_on(async { tokio::time::timeout(left, self.stream.message()).await }) {
                Ok(Ok(Some(m))) => out.push(m),
                _ => break,
            }
        }
        out
    }
}

/// The events of a watch's responses.
pub fn watch_events(ms: &[pb::WatchResponse]) -> Vec<pb::WatchEvent> {
    ms.iter()
        .filter_map(|m| match &m.kind {
            Some(pb::watch_response::Kind::Event(e)) => Some(e.clone()),
            _ => None,
        })
        .collect()
}

/// Does a server answer `Open` on `socket` within `limit`?
pub fn wait_grpc_answering(socket: &Path, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if socket.exists() {
            if let Ok(c) = GrpcConn::try_open(socket, None) {
                if c.call(|mut s| async move { s.open(pb::OpenRequest::default()).await }).is_ok() {
                    return true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// The observations the tests use.
pub fn read_of(path: &str, content: Option<String>) -> pb::observation::Kind {
    pb::observation::Kind::Read(pb::ReadObservation { path: path.into(), content, ..Default::default() })
}

pub fn write_of(path: &str, before: &str, after: &str) -> pb::observation::Kind {
    pb::observation::Kind::Write(pb::WriteObservation { path: path.into(), before: Some(before.into()), after: Some(after.into()), ..Default::default() })
}
