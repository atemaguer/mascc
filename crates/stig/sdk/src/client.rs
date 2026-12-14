//! The client backend: the SDK's calls sent to `mascc serve` over gRPC (spec/grpc.md, the mascc.v1 service), on the
//! socket `<state dir>/grpc.sock`. The server runs them on the store with the in-process backend ([`Local`]), with the
//! connection options given here, so the results are the same.
//!
//! The connection's options (`repo`, `policy`, `policyFiles`) go with every call as the metadata entry
//! `mascc-options-bin`; [`Client::connect`] sends them first with `Open`, which checks them: an invalid policy fails
//! there, with code `policy`. A handle names its transaction by its fields, so calls go on after a reconnect or a
//! server restart without a new `begin`. Calls may run concurrently (one HTTP/2 connection).
//!
//! [`open`] uses the server when it answers `Open` within 50 ms, and the store in this process otherwise: the server
//! is never required. [`connect`] insists on the server.
//!
//! **A coordinator on another machine** (`OpenOptions::server`, or `$MASCC_SERVER`: `<host>:<port>`) is reached over
//! TCP with TLS (its certificate checked against `ca` / `$MASCC_CA`) and a bearer token (`token` / `$MASCC_TOKEN`):
//! every call goes there, nothing falls back to a store of this machine, and no server is ever started. A workspace
//! given by its path is a clone of this machine joined to that coordinator (`mascc workspace join`): its own config
//! names its workspace id, which is what the server is sent. Before a call that reads the clone's state (an
//! observation, validate, prepare, commit) the clone publishes it, so the coordinator reads it from the shared remote.
//!
//! [`Local`]: crate::local::Local

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use mascc_stig_hooks::serve::{socket_path, CONNECT_BUDGET};
use mascc_stig_git::context::RepoContext;
use mascc_proto::v1 as pb;
use mascc_proto::v1::mascc_client::MasccClient;
use mascc_proto::Address;
use prost::Message;
use tonic::codegen::InterceptedService;
use tonic::transport::Channel;

use crate::backend::{Backend, ObserveOutcome, TxnHandle};
use crate::events::{EventStream, EventsOptions, Feed};
use crate::error::{Error, ErrorCode, Result};
use crate::types::*;
use crate::wire;
use crate::Mascc;

/// What a client sends with every call: the connection's options, and over TCP its bearer token.
#[derive(Clone)]
pub struct Credentials {
    options: tonic::metadata::MetadataValue<tonic::metadata::Binary>,
    token: Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
}

impl tonic::service::Interceptor for Credentials {
    fn call(&mut self, mut req: tonic::Request<()>) -> std::result::Result<tonic::Request<()>, tonic::Status> {
        req.metadata_mut().insert_bin(mascc_proto::OPTIONS_METADATA, self.options.clone());
        if let Some(t) = &self.token {
            req.metadata_mut().insert(mascc_proto::AUTHORIZATION, t.clone());
        }
        Ok(req)
    }
}

/// How long a client waits to reach a coordinator on another machine (the connection and the TLS handshake), and for
/// its `Open`.
pub const REMOTE_CONNECT: std::time::Duration = std::time::Duration::from_secs(10);

type Stub = MasccClient<InterceptedService<Channel, Credentials>>;

struct Inner {
    rt: tokio::runtime::Runtime,
    stub: Stub,
}

/// A connection to the server of one repository's store.
pub struct Client {
    inner: Mutex<Option<Arc<Inner>>>,
    address: Address,
    /// A coordinator on another machine (over TCP, or through a sandbox's gateway socket).
    remote: bool,
    /// What `Open` answered.
    pub opened: pb::OpenResponse,
    /// The clones of this machine begun on a coordinator on another machine, by workspace id: they publish their state
    /// before a call reads it.
    clones: Mutex<std::collections::HashMap<String, mascc_stig_core::Workspace>>,
}

/// The SDK over the server of the repository containing `repo_dir`, if one answers within 50 ms; else in this
/// process ([`crate::open`]). An invalid policy is an error either way.
pub fn open(repo_dir: impl AsRef<Path>, o: OpenOptions) -> Result<Mascc> {
    if o.remote_server().is_some() || mascc_stig_git::clone::joined::joined_at(repo_dir.as_ref()).is_some() {
        // Another machine's coordinator: no fallback to a store of this machine.
        return connect(repo_dir, o);
    }
    match Client::connect(repo_dir.as_ref(), &o) {
        Ok(c) => Ok(Mascc::with_backend(Arc::new(c), o.poll_ms)),
        Err(e) if e.is_policy() => Err(e),
        Err(_) => crate::open(repo_dir, o),
    }
}

/// The SDK over the server of the repository containing `repo_dir`. Errors: `not-a-repository`, `not-enabled`, a
/// policy error, and an internal error when no server answers.
pub fn connect(repo_dir: impl AsRef<Path>, o: OpenOptions) -> Result<Mascc> {
    let c = Client::connect(repo_dir.as_ref(), &o)?;
    Ok(Mascc::with_backend(Arc::new(c), o.poll_ms))
}

/// Where the server of a store serves gRPC: `<state dir>/grpc.sock`.
pub fn server_address(ctx: &RepoContext) -> Address {
    Address::Unix(socket_path(&ctx.data_dir))
}

fn status_error(s: tonic::Status) -> Error {
    wire::from_error(&mascc_proto::error_of(&s))
}

fn no_answer(what: &str) -> Error {
    Error::Internal(format!("mascc serve: the answer has no {what}"))
}

impl Client {
    /// Connect to the server of the repository containing `repo_dir`, with `o`'s policy options (`create` is not the
    /// server's to do: the repository must be enabled), and `Open`, within 50 ms. With a coordinator on another
    /// machine (`o.server`, `$MASCC_SERVER`): to it, over TCP with TLS and the token, within [`REMOTE_CONNECT`].
    pub fn connect(repo_dir: &Path, o: &OpenOptions) -> Result<Client> {
        let policy = match &o.policy {
            None => None,
            Some(p) => Some(wire::to_struct(p).ok_or_else(|| Error::Policy(crate::error::PolicyError(format!("{}: the policy is not an object", crate::local::POLICY_SOURCE))))?),
        };
        // A joined clone (mascc workspace join) names its coordinator, token and CA itself, unless given.
        let joined = if o.remote_server().is_none() { mascc_stig_git::clone::joined::joined_at(repo_dir) } else { None };
        let o = &match &joined {
            Some(j) => OpenOptions { server: Some(j.server()), token: o.token.clone().or_else(|| j.token()), ca: o.ca.clone().or_else(|| j.ca()), ..o.clone() },
            None => o.clone(),
        };
        if let Some(server) = o.remote_server() {
            // TCP with TLS, or (in a sandbox) the gateway's socket, `unix:<path>`.
            let address = Address::parse(&server).map_err(|e| Error::Internal(format!("MASCC_SERVER / server: {e}")))?;
            let options = pb::ConnectionOptions { repo: None, policy, policy_files: Some(o.policy_files), client: concat!("mascc-sdk/", env!("CARGO_PKG_VERSION")).into() };
            let ca = match o.remote_ca() {
                None => None,
                Some(p) => Some(std::fs::read(&p).map_err(|e| Error::Internal(format!("the CA file {}: {e}", p.display())))?),
            };
            return Client::connect_remote(address, o.remote_token(), ca, options);
        }
        let Some(ctx) = RepoContext::resolve(repo_dir) else {
            return Err(Error::new(ErrorCode::NotARepository, format!("not inside a git repository: {}", repo_dir.display())));
        };
        if !ctx.is_enabled() {
            return Err(Error::new(ErrorCode::NotEnabled, format!("mascc is not enabled for {} (run `mascc setup`)", ctx.repo.workspace_root.display())));
        }
        let options = pb::ConnectionOptions {
            repo: Some(ctx.repo.workspace_root.to_string_lossy().into_owned()),
            policy,
            policy_files: Some(o.policy_files),
            client: concat!("mascc-sdk/", env!("CARGO_PKG_VERSION")).into(),
        };
        Client::connect_at(server_address(&ctx), options)
    }

    /// Connect to the server at `address` and `Open` with `options`, within 50 ms.
    pub fn connect_at(address: Address, options: pb::ConnectionOptions) -> Result<Client> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("mascc-sdk-client").enable_all().build().map_err(|e| Error::Internal(format!("mascc serve: {e}")))?;
        let Address::Unix(path) = &address else { return Err(Error::Internal(format!("{address} is not a Unix socket: use connect_remote"))) };
        let path: PathBuf = path.clone();
        let creds = Credentials { options: tonic::metadata::MetadataValue::from_bytes(&options.encode_to_vec()), token: None };
        let opened = rt.block_on(async {
            let connect = move || mascc_stig_hooks::serve::connect(&path);
            let channel = tokio::time::timeout(CONNECT_BUDGET, mascc_proto::connect_unix(mascc_proto::unix_endpoint(), connect))
                .await
                .map_err(|_| Error::Internal("mascc serve: no answer within 50 ms".into()))?
                .map_err(|e| Error::Internal(format!("mascc serve: {e}")))?;
            let mut stub = MasccClient::with_interceptor(channel, creds);
            let mut req = tonic::Request::new(pb::OpenRequest { options: Some(options) });
            req.set_timeout(CONNECT_BUDGET);
            let r = stub.open(req).await.map_err(status_error)?.into_inner();
            Ok::<_, Error>((stub, r))
        });
        let (stub, opened) = opened?;
        Ok(Client { inner: Mutex::new(Some(Arc::new(Inner { rt, stub }))), address, remote: false, opened, clones: Mutex::new(Default::default()) })
    }

    /// Connect to a coordinator on another machine at `address` (TCP), over TLS (its certificate signed by `ca`, PEM;
    /// else the usual web roots), with `token`, and `Open` with `options`. Errors: the server could not be reached or
    /// was not trusted (internal, naming why), `unauthenticated` (no token, or one the server does not accept), and
    /// `Open`'s.
    pub fn connect_remote(address: Address, token: Option<String>, ca: Option<Vec<u8>>, options: pb::ConnectionOptions) -> Result<Client> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("mascc-sdk-client").enable_all().build().map_err(|e| Error::Internal(format!("mascc serve: {e}")))?;
        let token = match token {
            None => None,
            Some(t) => Some(format!("Bearer {t}").parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>().map_err(|_| Error::Internal("the token is not printable ASCII".into()))?),
        };
        let creds = Credentials { options: tonic::metadata::MetadataValue::from_bytes(&options.encode_to_vec()), token };
        let at = address.clone();
        let opened = rt.block_on(async move {
            let channel = match &at {
                // A sandbox's gateway: its socket, no TLS (the gateway puts its own token on each call).
                Address::Unix(path) => {
                    let path = path.clone();
                    let connect = move || mascc_stig_hooks::serve::connect(&path);
                    mascc_proto::connect_unix(mascc_proto::unix_endpoint().connect_timeout(REMOTE_CONNECT), connect)
                        .await
                        .map_err(|e| Error::Internal(format!("the gateway at {at} does not answer: {e}")))?
                }
                Address::Tcp { .. } => mascc_proto::connect_tls(&at, ca.as_deref(), REMOTE_CONNECT).await.map_err(|e| Error::Internal(format!("mascc serve at {at}: {e}")))?,
            };
            let mut stub = MasccClient::with_interceptor(channel, creds);
            let mut req = tonic::Request::new(pb::OpenRequest { options: Some(options) });
            req.set_timeout(REMOTE_CONNECT);
            let r = stub.open(req).await.map_err(status_error)?.into_inner();
            Ok::<_, Error>((stub, r))
        });
        let (stub, opened) = opened?;
        Ok(Client { inner: Mutex::new(Some(Arc::new(Inner { rt, stub }))), address, remote: true, opened, clones: Mutex::new(Default::default()) })
    }

    /// Whether the server is on another machine (TCP, or through a sandbox's gateway).
    pub fn is_remote(&self) -> bool {
        self.remote
    }

    /// A clone of this machine begun on the remote coordinator publishes its state now (the coordinator reads it from
    /// the shared remote). Nothing for other workspaces. A failure is not the caller's: the coordinator reads the
    /// state published before.
    fn publish(&self, t: &TxnHandle) {
        let ws = self.clones.lock().unwrap_or_else(|p| p.into_inner()).get(&t.workspace_id).cloned();
        if let Some(ws) = ws {
            let _ = mascc_stig_git::clone::wip::publish_now(&ws);
        }
    }

    /// Where the server listens.
    pub fn address(&self) -> &Address {
        &self.address
    }

    /// Run one call on the client's runtime.
    fn call<T, F, Fut>(&self, f: F) -> Result<T>
    where
        F: FnOnce(Stub) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<tonic::Response<T>, tonic::Status>>,
    {
        self.call_raw(f).map_err(status_error)
    }

    /// [`Client::call`] with the call's own status on failure (a closed client: its error as an internal status).
    fn call_raw<T, F, Fut>(&self, f: F) -> std::result::Result<T, tonic::Status>
    where
        F: FnOnce(Stub) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<tonic::Response<T>, tonic::Status>>,
    {
        let Some(inner) = self.inner.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
            return Err(mascc_proto::error_status(pb::MasccError { code: "closed".into(), message: Error::closed().to_string(), ..Default::default() }));
        };
        let stub = inner.stub.clone();
        inner.rt.block_on(f(stub)).map(tonic::Response::into_inner)
    }

    /// The event stream (spec/grpc.md "Events"): the first subscription here (so that its error, `invalid`, is this
    /// call's), then a task on the client's runtime that reads it and subscribes again after a gap or a dropped
    /// connection (with `resume`). Without `since`, the store's revision now (`Revision`) is where it starts: the
    /// first subscription and every later one name a revision, so a connection lost before the server's `started`
    /// loses no event written after this call answered.
    pub fn subscribe(&self, o: &EventsOptions) -> Result<EventStream> {
        o.check()?;
        let since = match o.since {
            Some(r) => r,
            None => self.revision_now()?,
        };
        let o = EventsOptions { since: Some(since), ..o.clone() };
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner()).clone().ok_or_else(Error::closed)?;
        let mut stub = inner.stub.clone();
        let req = events_request(&o, o.since);
        let first = inner.rt.block_on(async { stub.events(req).await }).map_err(status_error)?.into_inner();
        let (stream, feed) = EventStream::new(o.since);
        inner.rt.spawn(follow_events(inner.stub.clone(), o, first, feed));
        Ok(stream)
    }

    /// The store's revision, asked again (up to three times) when the connection drops before the answer.
    fn revision_now(&self) -> Result<i64> {
        let mut tries = 0;
        loop {
            match self.call_raw(|mut s| async move { s.revision(pb::RevisionRequest {}).await }) {
                Ok(r) => return Ok(r.header.map(|h| h.revision).unwrap_or(0)),
                Err(st) if mascc_proto::error_detail(&st).is_none() && tries < 2 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50 << tries));
                }
                Err(st) => return Err(status_error(st)),
            }
        }
    }

    /// The server's status.
    pub fn status(&self) -> Result<pb::StatusResponse> {
        self.call(|mut s| async move { s.status(pb::StatusRequest {}).await })
    }
}

fn events_request(o: &EventsOptions, since: Option<i64>) -> pb::EventsRequest {
    pb::EventsRequest {
        since: since.filter(|r| *r >= 0),
        kinds: o.kinds.clone(),
        also: o.also.clone(),
        txn: o.txn,
        task: o.task.clone(),
        owner: o.owner.clone(),
        workspace: o.workspace.clone(),
        attention: o.attention.clone(),
        coalesce_ms: o.coalesce_ms,
        buffer: o.buffer,
        as_user: o.as_user.clone(),
    }
}

/// Queue an item, waiting (without blocking the runtime, and without reading the connection) for room: false when
/// the stream is closed.
async fn put(feed: &Feed, mut item: crate::events::Item) -> bool {
    loop {
        match feed.try_put(item) {
            Ok(open) => return open,
            Err(back) => {
                item = back;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    }
}

/// Read an Events stream into `feed`, subscribing again from the last event received after a gap or a lost
/// connection (with `o.resume`); a server's error (one with a mascc detail) ends it.
async fn follow_events(mut stub: Stub, o: EventsOptions, mut s: tonic::Streaming<pb::EventsResponse>, feed: Feed) {
    use pb::events_response::Kind;
    let mut received = o.since.unwrap_or(-1);
    let mut backoff = std::time::Duration::from_millis(100);
    loop {
        loop {
            if feed.stopped() {
                return;
            }
            let m = match tokio::time::timeout(std::time::Duration::from_millis(200), s.message()).await {
                Err(_) => continue, // look whether the stream was closed
                Ok(Ok(Some(m))) => m,
                Ok(Ok(None)) => break,
                Ok(Err(st)) => {
                    if mascc_proto::error_detail(&st).is_some() || !o.resume {
                        put(&feed, Err(status_error(st))).await;
                        return;
                    }
                    break;
                }
            };
            match m.kind {
                Some(Kind::Started(st)) => {
                    received = received.max(st.since);
                    backoff = std::time::Duration::from_millis(100);
                }
                Some(Kind::Event(e)) => {
                    let v = wire::from_stream_event(&e);
                    received = received.max(e.revision);
                    if !put(&feed, Ok(v)).await {
                        return;
                    }
                }
                Some(Kind::Gap(g)) => {
                    received = g.resume_from;
                    let gap = serde_json::json!({ "revision": g.resume_from, "kind": "gap", "ts": mascc_stig_core::clock::wall_ms(), "work": null, "resumeFrom": g.resume_from, "reason": g.reason });
                    if !put(&feed, Ok(gap)).await {
                        return;
                    }
                    break;
                }
                None => {}
            }
        }
        if !o.resume {
            return; // dropping the feed ends the iterator
        }
        // Again from the last event received, backing off to 2 s while the server does not answer.
        loop {
            if feed.stopped() {
                return;
            }
            match stub.events(events_request(&o, Some(received))).await {
                Ok(r) => {
                    s = r.into_inner();
                    break;
                }
                Err(st) if mascc_proto::error_detail(&st).is_some() => {
                    put(&feed, Err(status_error(st))).await;
                    return;
                }
                Err(_) => {
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(std::time::Duration::from_secs(2));
                }
            }
        }
    }
}

fn h(t: &TxnHandle) -> Option<pb::TxnHandle> {
    Some(wire::to_handle(t, None))
}

impl Backend for Client {
    fn begin(&self, o: &BeginOptions) -> Result<TxnHandle> {
        use pb::begin_request::Where;
        let place = match &o.workspace {
            WorkspaceRef::Path(p) if self.is_remote() => {
                // The server can't read this machine: the clone's own config names its workspace.
                let abs = if p.is_absolute() { p.clone() } else { mascc_stig_git::context::cwd().join(p) };
                let ws = mascc_stig_git::clone::joined::joined_at(&abs).map(|j| j.workspace).ok_or_else(|| {
                    Error::new(ErrorCode::NotAWorkspace, format!("{} is not a clone joined to a coordinator on another machine (mascc workspace join)", abs.display()))
                })?;
                let id = ws.id.clone();
                self.clones.lock().unwrap_or_else(|p| p.into_inner()).insert(id.clone(), ws);
                Where::WorkspaceId(id)
            }
            WorkspaceRef::Path(p) => {
                let abs = if p.is_absolute() { p.clone() } else { mascc_stig_git::context::cwd().join(p) };
                Where::Locate(pb::WorkspaceLocator { kind: mascc_stig_core::workspace::GIT_WORKTREE.into(), locator: abs.to_string_lossy().into_owned() })
            }
            WorkspaceRef::Id(id) => Where::WorkspaceId(id.clone()),
            WorkspaceRef::Workspace(w) => Where::WorkspaceId(w.id.clone()),
        };
        let req = pb::BeginRequest { r#where: Some(place), agent: o.agent.clone(), task: o.task.clone(), session: o.session.clone(), owner: o.owner.clone() };
        let r = self.call(|mut s| async move { s.begin(req).await })?;
        Ok(wire::from_handle(r.txn.as_ref().ok_or_else(|| no_answer("handle"))?))
    }

    fn register_workspace(&self, kind: &str, locator: &str, owner: Option<&str>) -> Result<Workspace> {
        let locator = if kind == mascc_stig_core::workspace::GIT_WORKTREE && !std::path::Path::new(locator).is_absolute() {
            mascc_stig_git::context::cwd().join(locator).to_string_lossy().into_owned()
        } else {
            locator.to_string()
        };
        let req = pb::RegisterWorkspaceRequest { workspace: Some(pb::WorkspaceLocator { kind: kind.into(), locator }), owner: owner.map(str::to_string), machine: None, clone_id: None };
        Ok(wire::from_workspace(&self.call(|mut s| async move { s.register_workspace(req).await })?))
    }

    fn list_workspaces(&self, kind: Option<&str>) -> Result<Vec<Workspace>> {
        let req = pb::ListWorkspacesRequest { kind: kind.map(str::to_string) };
        Ok(self.call(|mut s| async move { s.list_workspaces(req).await })?.workspaces.iter().map(wire::from_workspace).collect())
    }

    fn observe(&self, t: &TxnHandle, o: &Observation) -> Result<ObserveOutcome> {
        self.publish(t);
        let req = pb::ObserveRequest { txn: h(t), observation: Some(wire::to_observation(o)) };
        let r = self.call(|mut s| async move { s.observe(req).await })?;
        Ok(ObserveOutcome { sync: r.sync.as_ref().and_then(wire::from_sync), sync_error: r.sync_error.as_ref().map(wire::from_error) })
    }

    fn invalidations(&self, t: &TxnHandle, o: &InvalidationsOptions) -> Result<Warnings> {
        let filter = o.filter.as_ref().map(|f| pb::WarningFilter { paths: f.paths.clone(), names: f.names.clone(), kinds: f.kinds.clone() });
        let req = pb::InvalidationsRequest { txn: h(t), filter, digest: o.digest, silent: o.silent };
        Ok(wire::from_invalidations(&self.call(|mut s| async move { s.invalidations(req).await })?))
    }

    fn read(&self, t: &TxnHandle, target: &str, o: &ReadOptions) -> Result<UncommittedRead> {
        let req = pb::ReadRequest { txn: h(t), target: target.into(), isolation: Some(o.isolation.clone()) };
        Ok(wire::from_read(&self.call(|mut s| async move { s.read(req).await })?))
    }

    fn sync(&self, t: &TxnHandle) -> Result<SyncResult> {
        let req = pb::SyncRequest { txn: h(t) };
        let r = self.call(|mut s| async move { s.sync(req).await })?;
        r.result.as_ref().and_then(wire::from_sync).ok_or_else(|| no_answer("sync result"))
    }

    fn validate(&self, t: &TxnHandle, o: &ValidateOptions) -> Result<Vec<Finding>> {
        self.publish(t);
        let req = pb::ValidateRequest { txn: h(t), target: o.target.clone(), live: o.live };
        Ok(self.call(|mut s| async move { s.validate(req).await })?.findings.iter().map(wire::from_finding).collect())
    }

    fn commit(&self, t: &TxnHandle, o: &LandOptions) -> Result<LandResult> {
        self.publish(t);
        let req = pb::CommitRequest {
            txn: h(t),
            target: o.target.clone(),
            force: o.force,
            dry_run: o.dry_run,
            accept: o.accept.clone(),
            max_attempts: o.max_attempts,
            no_defer: o.no_defer,
            expect: None,
        };
        // A work lands once, and a landing asked for again answers the one done (`already_landed`, spec/sdk.md "Landing
        // work twice"): a commit whose connection was lost (no answer from the server, only the transport's status) is
        // sent once more, on the channel's new connection.
        let again = req.clone();
        let r = match self.call_raw(|mut s| async move { s.commit(req).await }) {
            Err(st) if mascc_proto::error_detail(&st).is_none() && matches!(st.code(), tonic::Code::Unavailable | tonic::Code::Unknown | tonic::Code::Cancelled) => {
                self.call_raw(|mut s| async move { s.commit(again).await }).map_err(|st| match mascc_proto::error_detail(&st) {
                    Some(_) => status_error(st),
                    None => Error::Internal(format!("mascc serve: the connection was lost during `commit`, after it was sent again: it may have landed, and commit() again answers whether it did (already_landed): {}", st.message())),
                })?
            }
            r => r.map_err(status_error)?,
        };
        Ok(wire::from_land(r.result.as_ref().ok_or_else(|| no_answer("landing result"))?))
    }

    fn prepare(&self, t: &TxnHandle, o: &PrepareOptions) -> Result<PrepareResult> {
        self.publish(t);
        let req = pb::PrepareRequest { txn: h(t), target: o.target.clone() };
        Ok(wire::from_prepare(&self.call(|mut s| async move { s.prepare(req).await })?))
    }

    fn abort(&self, t: &TxnHandle, o: &AbortOptions) -> Result<AbortResult> {
        let req = pb::AbortRequest { txn: h(t), reason: o.reason.clone(), redo: o.redo };
        Ok(wire::from_abort(&self.call(|mut s| async move { s.abort(req).await })?))
    }

    fn lease(&self, t: &TxnHandle) -> Result<Option<Lease>> {
        let req = pb::TxnLeaseRequest { txn: h(t) };
        Ok(self.call(|mut s| async move { s.txn_lease(req).await })?.lease.as_ref().map(wire::from_lease))
    }

    fn revision(&self) -> Result<i64> {
        let r = self.call(|mut s| async move { s.revision(pb::RevisionRequest {}).await })?;
        Ok(r.header.map(|h| h.revision).unwrap_or(0))
    }

    fn events(&self, o: &EventsOptions) -> Result<EventStream> {
        self.subscribe(o)
    }

    fn state(&self, o: &crate::types::StateOptions) -> Result<Vec<serde_json::Value>> {
        let req = pb::StateRequest { work: o.work.clone(), level: o.level.clone(), as_user: o.as_user.clone() };
        let r = self.call(|mut s| async move { s.state(req).await })?;
        Ok(r.states.iter().map(wire::from_struct).collect())
    }

    fn reload_policy(&self) -> Result<PolicyReload> {
        let r = self.call(|mut s| async move { s.reload_policy(pb::ReloadPolicyRequest {}).await })?;
        let obj = |v: Option<&prost_types::Struct>| v.map(wire::from_struct).unwrap_or_else(|| serde_json::json!({}));
        Ok(PolicyReload {
            changed: r.changed,
            keys: r.keys.clone(),
            at_once: r.at_once.clone(),
            new_work: r.new_work.clone(),
            summary: r.summary.clone(),
            profile: r.profile.clone(),
            policy: obj(r.policy.as_ref()),
            before: obj(r.before.as_ref()),
            after: obj(r.after.as_ref()),
            revision: r.header.map(|h| h.revision).unwrap_or(0),
        })
    }

    fn close(&self) -> Result<()> {
        if let Some(inner) = self.inner.lock().unwrap_or_else(|p| p.into_inner()).take() {
            // The runtime is dropped off any async context (here, or by the last call still holding it).
            drop(inner);
        }
        Ok(())
    }
}
