//! The mascc.v1 gRPC service (spec/grpc.md, proto/mascc/v1/mascc.proto) on the server's socket (`<state
//! dir>/grpc.sock`). The operations are the SDK's in-process backend's, `lease_*`, `commit_expect` and `run_hook`
//! (the parent module); this module is the wire:
//!
//! - A handle names its transaction by its fields (no connection-local key): any connection, any server.
//! - A connection's options come with every call (`mascc-options-bin`); the in-process backends are kept per
//!   distinct options, idle ones reused, so calls of every connection run concurrently. `Open` checks the options.
//! - Only the calls that are work in a transaction renew the session's lease: Observe, Read, Sync, Prepare, Commit,
//!   Abort. Begin, Invalidations, Validate, TxnLease, Watch, Status and Revision only look.
//! - A Watch without `from` starts at the store's revision when the request arrives (the log is read up to it
//!   first), and its first response says so.
//!
//! - Every call passes the interceptor ([`Gate`]): over TCP it checks the bearer token and names the caller's user
//!   (spec/grpc.md "Authentication", "Identity"); on the Unix socket the caller is the server's own user.

use super::*;
use crate::events::{Event, Filter};
use serde_json::Value;
use mascc_proto::v1 as pb;
use mascc_proto::v1::mascc_server::{Mascc, MasccServer};
use mascc_stig_sdk::wire;
use prost::Message;
use tonic::{Request, Response, Status};

/// Every call passes here first: it counts the call and says who makes it ([`Caller`], in the request's extensions).
/// On the Unix socket (whose file mode is the authentication) the caller is the server's own user. Over TCP the call
/// must carry `authorization: Bearer <token>` with a token of the tokens file: the caller is that token's user;
/// without one, or with another, the call fails with `unauthenticated`.
#[derive(Clone)]
pub(crate) struct Gate {
    sh: Arc<Shared>,
    tcp: bool,
}

impl tonic::service::Interceptor for Gate {
    fn call(&mut self, mut req: Request<()>) -> Result<Request<()>, Status> {
        self.sh.calls.fetch_add(1, Ordering::Relaxed);
        if !self.tcp {
            req.extensions_mut().insert(Caller { user: self.sh.user.clone(), remote: false, sandbox: None });
            return Ok(req);
        }
        let given = req.metadata().get(mascc_proto::AUTHORIZATION).and_then(|v| v.to_str().ok()).map(str::trim);
        let token = given.and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer "))).map(str::trim).filter(|t| !t.is_empty());
        let entry = match (&self.sh.tokens, token) {
            (Some(t), Some(token)) => t.lock().unwrap_or_else(|p| p.into_inner()).entry_of(token),
            _ => None,
        };
        match identify(entry, token.is_some(), req.metadata()) {
            Ok(caller) => {
                req.extensions_mut().insert(caller);
                Ok(req)
            }
            Err(message) => Err(status(&self.sh, err("unauthenticated", message))),
        }
    }
}

/// Who a call over TCP is, from its token's entry and its metadata (spec/grpc.md "Authentication", "Gateways"): the
/// token's user; for a gateway's token, the sandbox's identity in the identity metadata, which must be there (a
/// gateway relays only for sandboxes it names). The identity metadata of any other call is ignored.
pub(crate) fn identify(entry: Option<crate::tokens::Entry>, token_given: bool, md: &tonic::metadata::MetadataMap) -> Result<Caller, &'static str> {
    let Some(entry) = entry else {
        return Err(if token_given { "the token is not one this server accepts" } else { "this server needs a token over TCP: send `authorization: Bearer <token>` (MASCC_TOKEN)" });
    };
    if !entry.gateway {
        return Ok(Caller { user: entry.user, remote: true, sandbox: None });
    }
    let get = |k: &str| md.get(k).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    match (get(mascc_proto::IDENTITY_USER), get(mascc_proto::IDENTITY_AGENT), get(mascc_proto::IDENTITY_SANDBOX)) {
        (Some(user), Some(agent), Some(sandbox)) => Ok(Caller { user, remote: true, sandbox: Some(super::Sandboxed { agent, sandbox }) }),
        _ => Err("a gateway's token is accepted only with the sandbox's identity (mascc-identity-user, -agent and -sandbox): mascc gateway adds it"),
    }
}

pub(super) type Service = tonic::codegen::InterceptedService<MasccServer<Svc>, Gate>;

pub(super) fn service(sh: Arc<Shared>, tcp: bool) -> Service {
    MasccServer::with_interceptor(Svc { sh: sh.clone() }, Gate { sh, tcp })
}

/// Who makes the call (set by the [`Gate`]; a call that did not pass it is the server's own user's).
fn caller_of<T>(sh: &Shared, req: &Request<T>) -> Caller {
    req.extensions().get::<Caller>().cloned().unwrap_or_else(|| Caller { user: sh.user.clone(), remote: false, sandbox: None })
}

/// The owner of a workspace: its recorded user (else the server's own user), and its machine.
fn owner_of(sh: &Shared, workspace_id: &str) -> Result<Option<(String, String, String)>, WireError> {
    let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
    let Some(row) = db.find_workspace(workspace_id)? else {
        return Ok(None);
    };
    Ok(Some((db.workspace_user(workspace_id)?.unwrap_or_else(|| sh.user.clone()), row.workspace.machine, row.workspace.kind)))
}

/// A write to a workspace (work in its transaction, or registering it) is its owner's: a caller over TCP whose user
/// is another is refused with `forbidden`, and so is a sandbox's call (through a gateway) to a workspace of another
/// machine than its sandbox, and a call to a workspace of kind `sandbox` that does not come through a gateway (a
/// sandbox's identity is only ever its gateway's). Local callers (the server's own user, on its machine) may act on any. An unknown
/// workspace passes here and fails in the call (`not-a-workspace`).
fn may_write(sh: &Shared, caller: &Caller, workspace_id: &str) -> Result<(), WireError> {
    if !caller.remote {
        return Ok(());
    }
    match owner_of(sh, workspace_id)? {
        Some((owner, _, _)) if owner != caller.user => {
            Err(err("forbidden", format!("the workspace {workspace_id} is {owner}'s: {} may see its news, not work in it", caller.user)))
        }
        Some((_, machine, _)) if caller.sandbox.as_ref().is_some_and(|s| s.sandbox != machine) => Err(err(
            "forbidden",
            format!("the workspace {workspace_id} is on {machine}, not in the sandbox {}: a sandbox works only in its own workspaces", caller.sandbox.as_ref().map(|s| s.sandbox.as_str()).unwrap_or_default()),
        )),
        Some((_, machine, kind)) if kind == mascc_stig_core::workspace::SANDBOX && caller.sandbox.is_none() => Err(err(
            "forbidden",
            format!("the workspace {workspace_id} is the sandbox {machine}'s: it is worked in only through its gateway, which names who works there"),
        )),
        _ => Ok(()),
    }
}

/// Serve one connection (HTTP/2) until the client closes it or the server's runtime shuts down. Any `:authority` is
/// accepted, and the empty DATA frames that end nothing are dropped ([`super::inbound`]). Every call gets an answer
/// ([`super::answered`]); a connection that ends with an error, or in the middle of calls, is logged with their names.
/// It counts as open (`Status.connections`) until then.
pub(super) async fn connection<S>(sh: Arc<Shared>, service: Service, stream: S)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    struct Open(Arc<Shared>);
    impl Drop for Open {
        fn drop(&mut self) {
            self.0.connections.fetch_sub(1, Ordering::Relaxed);
        }
    }
    sh.connections.fetch_add(1, Ordering::Relaxed);
    let _open = Open(sh.clone());
    let pending = super::answered::Pending::default();
    let io = hyper_util::rt::TokioIo::new(super::inbound::Inbound::new(stream));
    let svc = hyper_util::service::TowerToHyperService::new(super::answered::Answered::new(service, sh.clone(), pending.clone()));
    let r = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new()).serve_connection(io, svc).await;
    if super::exiting() {
        return;
    }
    let calls = pending.names();
    let during = || if calls.is_empty() { String::new() } else { format!(" during {}", calls.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ")) };
    match r {
        Err(e) => {
            let lost = if calls.is_empty() { String::new() } else { " (their answers are lost; they may still finish)".into() };
            super::log_line(&sh, &format!("mascc serve: a connection ended with an error{}: {e}{lost}", during()), true);
        }
        Ok(()) if !calls.is_empty() => super::log_line(&sh, &format!("mascc serve: the client closed its connection{} (their answers are lost; they may still finish)", during()), false),
        Ok(()) => {}
    }
}

pub(super) struct Svc {
    sh: Arc<Shared>,
}

fn header(sh: &Shared) -> Option<pb::ResponseHeader> {
    Some(pb::ResponseHeader { revision: sh.revision() })
}

/// A failed call: the gRPC code of the mascc code, and the `MasccError` detail with the store's revision.
pub(super) fn status(sh: &Shared, e: WireError) -> Status {
    let f = e.fields.map(|f| *f).unwrap_or_default();
    let detail = pb::MasccError {
        code: e.code,
        message: e.message,
        target: f.target,
        target_tip: f.target_tip,
        revision: f.revision.or_else(|| Some(sh.revision())),
        compact_revision: f.compact_revision,
    };
    mascc_proto::error_status(detail)
}

/// The options bytes of a call (empty: the defaults). Over TCP the repository is always the server's: a `repo` the
/// client sent (a directory on its machine) is dropped.
fn options_of<T>(req: &Request<T>) -> Vec<u8> {
    let raw = req.metadata().get_bin(mascc_proto::OPTIONS_METADATA).and_then(|v| v.to_bytes().ok()).map(|b| b.to_vec()).unwrap_or_default();
    let remote = req.extensions().get::<Caller>().is_some_and(|c| c.remote);
    if !remote || raw.is_empty() {
        return raw;
    }
    match pb::ConnectionOptions::decode(raw.as_slice()) {
        Ok(mut o) if o.repo.is_some() => {
            o.repo = None;
            o.encode_to_vec()
        }
        _ => raw,
    }
}

/// An in-process backend for one call, with the call's options; back to the idle ones when dropped.
struct Lent {
    sh: Arc<Shared>,
    key: Vec<u8>,
    local: Option<Arc<Local>>,
}

impl std::ops::Deref for Lent {
    type Target = Local;
    fn deref(&self) -> &Local {
        self.local.as_deref().expect("lent")
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        if let Some(l) = self.local.take() {
            self.sh.locals.lock().unwrap_or_else(|p| p.into_inner()).entry(std::mem::take(&mut self.key)).or_default().push(l);
        }
    }
}

/// Check a connection's options and open a backend with them: `invalid` (not ConnectionOptions, another
/// repository's store), `not-a-repository`, `not-enabled`, `policy`.
fn open_local(sh: &Shared, key: &[u8]) -> Result<Local, WireError> {
    let o = pb::ConnectionOptions::decode(key).map_err(|e| invalid(format!("`mascc-options-bin` is not a mascc.v1.ConnectionOptions: {e}")))?;
    let repo = o.repo.map(PathBuf::from).unwrap_or_else(|| sh.ctx.repo.workspace_root.clone());
    match RepoContext::resolve(&repo) {
        Some(c) if c.data_dir == sh.ctx.data_dir => {
            if !c.is_enabled() {
                return Err(err("not-enabled", format!("mascc is not enabled for {} (run `mascc setup`)", c.repo.workspace_root.display())));
            }
        }
        Some(_) => return Err(invalid(format!("{} is another repository's: this server serves {}", repo.display(), sh.ctx.db_path.display()))),
        None => return Err(err("not-a-repository", format!("not inside a git repository: {}", repo.display()))),
    }
    let open = OpenOptions { policy: o.policy.as_ref().map(wire::from_struct), policy_files: o.policy_files.unwrap_or(true), create: false, ..OpenOptions::default() };
    Ok(Local::open(&repo, &open)?)
}

fn lend(sh: &Arc<Shared>, key: Vec<u8>) -> Result<Lent, WireError> {
    let idle = sh.locals.lock().unwrap_or_else(|p| p.into_inner()).get_mut(&key).and_then(Vec::pop);
    let local = match idle {
        Some(l) => l,
        None => Arc::new(open_local(sh, &key)?),
    };
    Ok(Lent { sh: sh.clone(), key, local: Some(local) })
}

/// The handle a request names: its fields.
fn handle(t: Option<&pb::TxnHandle>) -> Result<TxnHandle, WireError> {
    let t = t.ok_or_else(|| invalid("name the transaction: `txn`, the handle Begin returned"))?;
    if t.workspace_id.is_empty() || t.session.is_empty() {
        return Err(invalid("`txn` needs its `workspace_id` and `session` (the handle Begin returned)"));
    }
    Ok(wire::from_handle(t))
}

/// The session's work renews its server lease.
fn activity(sh: &Shared, h: &TxnHandle) {
    sh.leases.lock().unwrap_or_else(|p| p.into_inner()).touch_session(&h.session);
}

impl Svc {
    /// Run `f` off the async threads with a backend for the call's options and the request's transaction.
    /// `writer`: the caller of a call that works in the transaction (its workspace must be the caller's: [`may_write`]).
    async fn txn<R: Send + 'static>(&self, key: Vec<u8>, writer: Option<Caller>, txn: Option<pb::TxnHandle>, renews: bool, f: impl FnOnce(&Shared, &Local, &TxnHandle) -> Result<R, WireError> + Send + 'static) -> Result<R, Status> {
        let sh = self.sh.clone();
        let r = blocking(move || {
            let mut h = handle(txn.as_ref())?;
            if let Some(c) = &writer {
                may_write(&sh, c, &h.workspace_id)?;
                // Through a gateway the agent is the gateway's tag, whatever the handle says.
                if let Some(s) = &c.sandbox {
                    h = TxnHandle::new(h.workspace_id, h.session, Some(s.agent.clone()), h.task);
                }
            }
            let local = lend(&sh, key)?;
            if renews {
                activity(&sh, &h);
            }
            let r = f(&sh, &local, &h);
            // A long call (a landing with checks) counts as activity until it ends.
            if renews {
                activity(&sh, &h);
            }
            r
        })
        .await;
        r.map_err(|e| status(&self.sh, e))
    }

    async fn run<R: Send + 'static>(&self, f: impl FnOnce(&Arc<Shared>) -> Result<R, WireError> + Send + 'static) -> Result<R, Status> {
        let sh = self.sh.clone();
        blocking(move || f(&sh)).await.map_err(|e| status(&self.sh, e))
    }

    /// The observe path shares the parsers switch with hook events.
    fn shared(sh: &Shared) -> std::sync::RwLockReadGuard<'_, ()> {
        sh.engine.read().unwrap_or_else(|p| p.into_inner())
    }
}

/// A watch event as its message: the common fields, and the ones of its kind.
fn to_event(e: &Event) -> pb::WatchEvent {
    let b = &e.body;
    let s = |k: &str| b.get(k).and_then(Value::as_str).map(str::to_string);
    let n = |k: &str| b.get(k).and_then(Value::as_i64);
    use pb::watch_event::Body;
    let body = match e.kind.as_str() {
        "invalidate" => Some(Body::Invalidate(pb::InvalidateEvent {
            session: s("session").unwrap_or_default(),
            notification: n("notification").unwrap_or(0),
            kind: s("kind").unwrap_or_default(),
            severity: s("severity").unwrap_or_default(),
            path: s("path"),
            message: s("message").unwrap_or_default(),
            source_txn: b.get("source").and_then(|v| v.get("txn")).and_then(Value::as_i64),
        })),
        "land" => Some(Body::Land(pb::LandEvent { target: s("target"), commit: s("commit") })),
        "sync" => Some(Body::Sync(pb::SyncEvent { skipped: b.get("skipped").and_then(Value::as_bool).unwrap_or(false) })),
        k if crate::events::LEASE_EVENTS.contains(&k) => Some(Body::Lease(pb::LeaseEvent { lease: n("lease").unwrap_or(0), session: s("session") })),
        _ => None,
    };
    pb::WatchEvent { revision: e.rev, event: e.kind.clone(), txn: e.txn, ts: n("ts"), detail: b.get("detail").filter(|d| !d.is_null()).map(wire::to_value), body }
}

// Hold the slot until the producer exits, including disconnect and spawn failure.
struct Subscription(Arc<Shared>);

impl Subscription {
    fn acquire(sh: &Arc<Shared>) -> Result<Self, Status> {
        sh.watches.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n < 256).then_some(n + 1))
            .map_err(|_| Status::resource_exhausted("subscriber limit reached, retry with backoff"))?;
        Ok(Self(sh.clone()))
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.watches.fetch_sub(1, Ordering::Relaxed);
    }
}

type WatchStream = tokio_stream::wrappers::ReceiverStream<Result<pb::WatchResponse, Status>>;
type EventsStream = OneAtATime<tokio_stream::wrappers::ReceiverStream<Result<pb::EventsResponse, Status>>>;

/// A response stream that hands out one message per poll: after a message it says "not ready" once (and wakes itself
/// at once). tonic encodes every message a stream has ready into one chunk, and hyper sends a chunk whole as soon as
/// the HTTP/2 window has one byte free, and holds the next one: with a whole buffer per chunk, a stalled subscriber of
/// the event stream was sent up to its buffer two or three times over before its gap (57 events for a buffer of 16).
/// One message per chunk makes the bound what flow control says: the subscriber's buffer, what fits in its window, and
/// one event (spec/grpc.md "Events", "A slow subscriber").
pub(super) struct OneAtATime<S> {
    inner: S,
    gave: bool,
}

impl<S> OneAtATime<S> {
    pub(super) fn new(inner: S) -> OneAtATime<S> {
        OneAtATime { inner, gave: false }
    }
}

impl<S: tokio_stream::Stream + Unpin> tokio_stream::Stream for OneAtATime<S> {
    type Item = S::Item;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<S::Item>> {
        if std::mem::take(&mut self.gave) {
            cx.waker().wake_by_ref();
            return std::task::Poll::Pending;
        }
        let r = std::pin::Pin::new(&mut self.inner).poll_next(cx);
        self.gave = matches!(r, std::task::Poll::Ready(Some(_)));
        r
    }
}

/// The default and smallest `buffer` of an Events subscription, and the largest.
const EVENTS_BUFFER: (i64, i64, i64) = (1000, 16, 100_000);

/// An event of the stream (mascc-stig-live `events`, its JSON form) as its message.
fn to_stream_event(e: &Value) -> pb::Event {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_i64);
    let kind = s(e, "kind").unwrap_or_default();
    let work = e.get("work").filter(|w| w.is_object()).map(|w| pb::EventWork {
        txn: n(w, "txn").unwrap_or(0),
        session: s(w, "session"),
        agent: s(w, "agent"),
        owner: s(w, "owner").unwrap_or_default(),
        workspace: s(w, "workspace").unwrap_or_default(),
        workspace_name: s(w, "workspaceName"),
        branch: s(w, "branch"),
        task: s(w, "task"),
    });
    use pb::event::Body;
    let strings = |v: Option<&Value>| v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let body = match kind.as_str() {
        "read" | "wrote" => Some(Body::Attention(pb::Attention {
            files: e
                .get("files")
                .and_then(Value::as_array)
                .map(|fs| {
                    fs.iter()
                        .map(|f| {
                            let lines: Option<Vec<pb::LineRange>> = f.get("lines").and_then(Value::as_array).map(|ls| {
                                ls.iter().filter_map(|l| Some(pb::LineRange { start: l.get(0)?.as_i64()?, end: l.get(1)?.as_i64()? })).collect()
                            });
                            pb::TouchedFile { path: s(f, "path").unwrap_or_default(), whole: lines.is_none(), lines: lines.unwrap_or_default(), symbols: strings(f.get("symbols")) }
                        })
                        .collect()
                })
                .unwrap_or_default(),
            calls: n(e, "calls").unwrap_or(0),
            from_revision: n(e, "fromRevision").unwrap_or(0),
        })),
        "warned" => e.get("warning").map(|w| {
            Body::Warned(pb::Warned {
                id: n(w, "id").unwrap_or(0),
                kind: s(w, "kind").unwrap_or_default(),
                severity: s(w, "severity").unwrap_or_default(),
                path: s(w, "path"),
                sentence: s(w, "sentence").unwrap_or_default(),
                session: s(w, "session").unwrap_or_default(),
                source_txn: n(w, "sourceTxn"),
                finding: w.get("finding").filter(|f| !f.is_null()).map(wire::to_value),
                envelope: w.get("envelope").filter(|f| !f.is_null()).map(wire::to_value),
            })
        }),
        "landed" | "rejected" | "deferred" => Some(Body::Outcome(pb::Outcome {
            result: s(e, "result").unwrap_or_default(),
            target: s(e, "target").unwrap_or_default(),
            candidate: s(e, "candidate"),
            files: strings(e.get("files")),
            checks: e
                .get("checks")
                .and_then(Value::as_array)
                .map(|cs| {
                    cs.iter()
                        .map(|c| pb::CheckResult { command: s(c, "command").unwrap_or_default(), source: s(c, "source").unwrap_or_default(), ok: c.get("ok").and_then(Value::as_bool).unwrap_or(false), ms: n(c, "ms").unwrap_or(0) })
                        .collect()
                })
                .unwrap_or_default(),
            summary: s(e, "summary").unwrap_or_default(),
            findings: e
                .get("findings")
                .and_then(Value::as_array)
                .map(|fs| fs.iter().map(|f| pb::FindingBrief { kind: s(f, "kind").unwrap_or_default(), severity: s(f, "severity").unwrap_or_default(), path: s(f, "path"), message: s(f, "message").unwrap_or_default() }).collect())
                .unwrap_or_default(),
            reason: s(e, "reason"),
            target_tip: s(e, "targetTip"),
        })),
        _ => None,
    };
    // The kinds without a body have their fields as the JSON form has them.
    let fields = match (&body, e.as_object()) {
        (None, Some(o)) => {
            let rest: serde_json::Map<String, Value> = o.iter().filter(|(k, _)| !["revision", "kind", "ts", "work"].contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
            wire::to_struct(&Value::Object(rest))
        }
        _ => None,
    };
    pb::Event { revision: n(e, "revision").unwrap_or(0), kind, ts: n(e, "ts").unwrap_or(0), work, fields, body }
}

/// Follow the store for one subscriber, on a thread of its own with its own connection: what it reads goes to a
/// bounded channel, so a subscriber that reads slowly holds up nothing but itself. When the channel has no room for
/// the next revision's events, the thread stops reading, sends a gap (it keeps one place for it) and ends.
fn follow(mut reader: mascc_stig_live::events::Reader, tx: mpsc::Sender<Result<pb::EventsResponse, Status>>, every: Duration) {
    loop {
        if tx.is_closed() {
            return;
        }
        let events = match reader.poll() {
            Ok(evs) => evs,
            Err(e) => {
                let _ = tx.try_send(Err(Status::internal(format!("mascc serve: reading the store's events: {e}"))));
                return;
            }
        };
        let mut i = 0;
        while i < events.len() {
            let rev = events[i].get("revision").and_then(Value::as_i64).unwrap_or(0);
            let j = events[i..].iter().position(|e| e.get("revision").and_then(Value::as_i64).unwrap_or(0) != rev).map(|k| i + k).unwrap_or(events.len());
            // A revision's events go together, or not at all; one place stays free for the gap. (A revision with more
            // events than the buffer holds goes out as the subscriber makes room.)
            if j - i >= tx.max_capacity() - 1 {
                for e in &events[i..j] {
                    let mut m = Ok(pb::EventsResponse { revision: rev, kind: Some(pb::events_response::Kind::Event(to_stream_event(e))) });
                    loop {
                        match tx.try_send(m) {
                            Ok(()) => break,
                            Err(mpsc::error::TrySendError::Full(back)) => {
                                m = back;
                                std::thread::sleep(every);
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => return,
                        }
                    }
                }
                i = j;
                continue;
            }
            if tx.capacity() <= j - i {
                let gap = pb::EventsGap { resume_from: rev - 1, reason: "the subscriber read too slowly: subscribe again from resume_from".into() };
                let _ = tx.try_send(Ok(pb::EventsResponse { revision: rev - 1, kind: Some(pb::events_response::Kind::Gap(gap)) }));
                return;
            }
            for e in &events[i..j] {
                let m = pb::EventsResponse { revision: rev, kind: Some(pb::events_response::Kind::Event(to_stream_event(e))) };
                if tx.try_send(Ok(m)).is_err() {
                    return;
                }
            }
            i = j;
        }
        std::thread::sleep(every);
    }
}

#[tonic::async_trait]
impl Mascc for Svc {
    async fn open(&self, req: Request<pb::OpenRequest>) -> Result<Response<pb::OpenResponse>, Status> {
        // The options in the body are checked; a client then sends the same as metadata with every call.
        let caller = caller_of(&self.sh, &req);
        let mut options = req.into_inner().options.unwrap_or_default();
        if caller.remote {
            options.repo = None; // the server's repository: a directory of the client's machine means nothing here
        }
        let key = options.encode_to_vec();
        self.run(move |sh| {
            drop(lend(sh, key)?);
            Ok(pb::OpenResponse {
                header: header(sh),
                server: SERVER.into(),
                version: crate::VERSION.into(),
                store: sh.ctx.db_path.to_string_lossy().into_owned(),
                pid: i64::from(std::process::id()),
                serving_since: Some(sh.serving_since),
                user: caller.user,
            })
        })
        .await
        .map(Response::new)
    }

    async fn begin(&self, req: Request<pb::BeginRequest>) -> Result<Response<pb::BeginResponse>, Status> {
        let key = options_of(&req);
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.run(move |sh| {
            use pb::begin_request::Where;
            // Over TCP a workspace is named by its id: a path is a directory of the client's machine.
            match &r.r#where {
                Some(Where::WorkspaceId(id)) => may_write(sh, &caller, id)?,
                Some(Where::Locate(_)) if caller.remote => {
                    return Err(err("unsupported", "over TCP, name the workspace by its id (`workspace_id`): a path is a directory of the client's machine, not of the server's"));
                }
                _ => {}
            }
            let local = lend(sh, key)?;
            let workspace = match r.r#where {
                Some(Where::WorkspaceId(id)) if !id.is_empty() => WorkspaceRef::Id(id),
                Some(Where::Locate(l)) if [mascc_stig_core::workspace::GIT_WORKTREE, mascc_stig_core::workspace::CLONE].contains(&l.kind.as_str()) && !l.locator.is_empty() => WorkspaceRef::Path(l.locator.into()),
                Some(Where::Locate(l)) if !l.kind.is_empty() && !l.locator.is_empty() => {
                    return Err(err(
                        "unsupported",
                        format!("this server can't find workspaces of kind {} by their locator (only {} and {}): give the workspace's id", l.kind, mascc_stig_core::workspace::GIT_WORKTREE, mascc_stig_core::workspace::CLONE),
                    ));
                }
                _ => return Err(invalid("Begin needs the workspace: `workspace_id`, or `locate` with its `kind` and `locator`")),
            };
            // Through a gateway the agent is the gateway's tag, whatever the request says.
            let agent = caller.sandbox.as_ref().map(|s| s.agent.clone()).or(r.agent);
            // An owner is a local harness's to name; over TCP the token's user is the user.
            let owner = if caller.remote { None } else { r.owner };
            let h = local.begin(&BeginOptions { workspace, agent, task: r.task, session: r.session, owner })?;
            let id = open_txn_id(sh, &h);
            Ok(pb::BeginResponse { header: header(sh), txn: Some(wire::to_handle(&h, id)) })
        })
        .await
        .map(Response::new)
    }

    async fn observe(&self, req: Request<pb::ObserveRequest>) -> Result<Response<pb::ObserveResponse>, Status> {
        let key = options_of(&req);
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.txn(key, Some(caller), r.txn, true, move |sh, local, h| {
            let o = r.observation.as_ref().and_then(wire::from_observation).ok_or_else(|| invalid("Observe needs `observation`: read, write or search"))?;
            let out = {
                let _g = Svc::shared(sh);
                local.observe(h, &o)?
            };
            Ok(pb::ObserveResponse {
                header: header(sh),
                txn_id: open_txn_id(sh, h),
                sync: out.sync.as_ref().map(wire::to_sync),
                sync_error: out.sync_error.as_ref().map(wire::to_error),
            })
        })
        .await
        .map(Response::new)
    }

    async fn invalidations(&self, req: Request<pb::InvalidationsRequest>) -> Result<Response<pb::InvalidationsResponse>, Status> {
        let key = options_of(&req);
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        let o = mascc_stig_sdk::InvalidationsOptions {
            filter: r.filter.map(|f| mascc_stig_sdk::WarningFilter { paths: f.paths, names: f.names, kinds: f.kinds }).filter(|f| !(f.paths.is_empty() && f.names.is_empty() && f.kinds.is_empty())),
            digest: r.digest,
            silent: r.silent,
        };
        self.txn(key, Some(caller), r.txn, false, move |sh, local, h| {
            let w = {
                let _g = Svc::shared(sh);
                local.invalidations(h, &o)?
            };
            Ok(wire::to_invalidations(&w, header(sh)))
        })
        .await
        .map(Response::new)
    }

    async fn read(&self, req: Request<pb::ReadRequest>) -> Result<Response<pb::ReadResponse>, Status> {
        let key = options_of(&req);
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.txn(key, Some(caller), r.txn, true, move |sh, local, h| {
            let isolation = r.isolation.unwrap_or_else(|| mascc_stig_sdk::READ_UNCOMMITTED.into());
            let out = {
                let _g = Svc::shared(sh);
                local.read(h, &r.target, &ReadOptions { isolation })?
            };
            Ok(wire::to_read(&out, header(sh)))
        })
        .await
        .map(Response::new)
    }

    async fn sync(&self, req: Request<pb::SyncRequest>) -> Result<Response<pb::SyncResponse>, Status> {
        let key = options_of(&req);
        let caller = caller_of(&self.sh, &req);
        self.txn(key, Some(caller), req.into_inner().txn, true, |sh, local, h| {
            let out = {
                let _g = Svc::shared(sh);
                local.sync(h)?
            };
            Ok(pb::SyncResponse { header: header(sh), result: Some(wire::to_sync(&out)) })
        })
        .await
        .map(Response::new)
    }

    async fn validate(&self, req: Request<pb::ValidateRequest>) -> Result<Response<pb::ValidateResponse>, Status> {
        let key = options_of(&req);
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.txn(key, None, r.txn, false, move |sh, local, h| {
            let f = local.validate(h, &ValidateOptions { target: r.target, live: r.live })?;
            let mut findings: Vec<pb::Finding> = f.iter().map(wire::to_finding).collect();
            if r.live {
                findings = screen_findings(sh, &caller.user, findings)?;
            }
            Ok(pb::ValidateResponse { header: header(sh), findings })
        })
        .await
        .map(Response::new)
    }

    async fn prepare(&self, req: Request<pb::PrepareRequest>) -> Result<Response<pb::PrepareResponse>, Status> {
        let key = options_of(&req);
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.txn(key, Some(caller), r.txn, true, move |sh, local, h| {
            let p = local.prepare(h, &PrepareOptions { target: r.target })?;
            Ok(wire::to_prepare(&p, header(sh)))
        })
        .await
        .map(Response::new)
    }

    async fn commit(&self, req: Request<pb::CommitRequest>) -> Result<Response<pb::CommitResponse>, Status> {
        let key = options_of(&req);
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.txn(key, Some(caller), r.txn, true, move |sh, local, h| {
            let o = LandOptions { target: r.target, force: r.force, dry_run: r.dry_run, accept: r.accept, max_attempts: r.max_attempts, no_defer: r.no_defer };
            let landed = match r.expect {
                None => local.commit(h, &o)?,
                Some(e) => commit_expect(sh, local, h, o, e.target_tip.as_deref(), e.revision)?,
            };
            Ok(pb::CommitResponse { header: header(sh), result: Some(wire::to_land(&landed)) })
        })
        .await
        .map(Response::new)
    }

    async fn abort(&self, req: Request<pb::AbortRequest>) -> Result<Response<pb::AbortResponse>, Status> {
        let key = options_of(&req);
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.txn(key, Some(caller), r.txn, true, move |sh, local, h| {
            let a = local.abort(h, &AbortOptions { reason: r.reason, redo: r.redo })?;
            Ok(wire::to_abort(&a, header(sh)))
        })
        .await
        .map(Response::new)
    }

    async fn txn_lease(&self, req: Request<pb::TxnLeaseRequest>) -> Result<Response<pb::TxnLeaseResponse>, Status> {
        let key = options_of(&req);
        self.txn(key, None, req.into_inner().txn, false, |sh, local, h| Ok(pb::TxnLeaseResponse { header: header(sh), lease: local.lease(h)?.as_ref().map(wire::to_lease) })).await.map(Response::new)
    }

    type WatchStream = WatchStream;

    async fn watch(&self, req: Request<pb::WatchRequest>) -> Result<Response<WatchStream>, Status> {
        let r = req.into_inner();
        let given = r.from_revision;
        let warnings = r.filter.map(|f| mascc_stig_live::signals::WarningFilter { paths: f.paths, names: f.names, kinds: f.kinds }).filter(|f| !f.is_empty());
        let filter = Filter { txns: (!r.txns.is_empty()).then_some(r.txns), events: (!r.events.is_empty()).then_some(r.events), warnings };
        // Read the store's new events first, so that "from now" is the store's revision, not the last tick's.
        let (cursor, from) = self
            .run(move |sh| {
                let grew = {
                    let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
                    sh.log.lock().unwrap_or_else(|p| p.into_inner()).poll(&db)?
                };
                if grew {
                    sh.log_grew.notify_waiters();
                }
                let log = sh.log.lock().unwrap_or_else(|p| p.into_inner());
                let from = given.unwrap_or(log.polled);
                let cursor = log.start(from).map_err(|c| WireError {
                    fields: Some(Box::new(ErrorFields { compact_revision: Some(c.0), ..ErrorFields::default() })),
                    ..err("compacted", format!("revision {from} is compacted: watch from {} or later, after reading the state again", c.0))
                })?;
                Ok((cursor, from))
            })
            .await?;
        let sh = self.sh.clone();
        let id = format!("w{}", sh.next_watch.fetch_add(1, Ordering::Relaxed) + 1);
        let slot = Subscription::acquire(&sh)?;
        // Backpressure lets the existing revision log compact past a stalled watch.
        let (tx, rx) = mpsc::channel(256);
        let created = pb::WatchCreated { watch_id: id, from_revision: from, from_current: given.is_none() };
        let _ = tx.try_send(Ok(pb::WatchResponse { header: header(&sh), kind: Some(pb::watch_response::Kind::Created(created)) }));
        tokio::spawn(async move {
            let _slot = slot;
            let mut cursor = cursor;
            loop {
                let grew = sh.log_grew.notified();
                let batch = sh.log.lock().unwrap_or_else(|p| p.into_inner()).since(cursor);
                match batch {
                    Ok((events, next)) => {
                        cursor = next;
                        for e in events.iter().filter(|e| e.rev > from && filter.wants(e)) {
                            let m = pb::WatchResponse { header: Some(pb::ResponseHeader { revision: e.rev }), kind: Some(pb::watch_response::Kind::Event(to_event(e))) };
                            if tx.send(Ok(m)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(c) => {
                        // Too slow: the events it had not sent are gone.
                        let m = pb::WatchResponse { header: header(&sh), kind: Some(pb::watch_response::Kind::Compacted(pb::WatchCompacted { compact_revision: c.0 })) };
                        let _ = tx.send(Ok(m)).await;
                        break;
                    }
                }
                tokio::select! {
                    _ = grew => {}
                    _ = tx.closed() => break,
                }
            }
        });
        Ok(Response::new(tokio_stream::wrappers::ReceiverStream::new(rx)))
    }

    type EventsStream = EventsStream;

    async fn events(&self, req: Request<pb::EventsRequest>) -> Result<Response<EventsStream>, Status> {
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        let attention = match r.attention.as_deref().filter(|a| !a.is_empty()) {
            None => mascc_stig_live::events::Attention::default(),
            Some(a) => mascc_stig_live::events::Attention::parse(a).ok_or_else(|| status(&self.sh, invalid(format!("`attention` is one of off, files, symbols, not {a:?}"))))?,
        };
        if let Some(k) = r.kinds.iter().chain(&r.also).find(|k| !mascc_stig_live::events::KINDS.contains(&k.as_str())) {
            return Err(status(&self.sh, invalid(format!("no event kind {k:?}: the kinds are {}", mascc_stig_live::events::KINDS.join(", ")))));
        }
        // The subscriber's user: a local harness may name the one it watches for; over TCP, the token's.
        let user = match r.as_user.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
            Some(u) if !caller.remote => u.to_string(),
            _ => caller.user.clone(),
        };
        let coalesce_ms = r.coalesce_ms.unwrap_or(mascc_stig_live::events::DEFAULT_COALESCE_MS).clamp(0, 60_000);
        let o = mascc_stig_live::events::Options {
            kinds: (!r.kinds.is_empty()).then_some(r.kinds),
            also: r.also,
            txn: r.txn,
            task: r.task.filter(|t| !t.is_empty()),
            owner: r.owner.filter(|t| !t.is_empty()),
            workspace: r.workspace.filter(|t| !t.is_empty()),
            attention,
            coalesce_ms,
            reader: user.clone(),
        };
        let since = r.since;
        let carried = o.carried();
        let slot = Subscription::acquire(&self.sh)?;
        let reader = self.run(move |sh| Ok(mascc_stig_live::events::Reader::open(&sh.ctx, o, since)?)).await?;
        let (lo, mid, hi) = EVENTS_BUFFER;
        let buffer = r.buffer.unwrap_or(lo).clamp(mid, hi) as usize;
        let (tx, rx) = mpsc::channel(buffer + 1);
        let started = pb::EventsStarted { since: reader.cursor(), from_current: since.is_none(), user, kinds: carried };
        let _ = tx.try_send(Ok(pb::EventsResponse { revision: reader.cursor(), kind: Some(pb::events_response::Kind::Started(started)) }));
        let every = Duration::from_millis(coalesce_ms.max(self.sh.tick.as_millis() as i64).max(1) as u64);
        let spawned = std::thread::Builder::new().name("mascc-events".into()).spawn(move || {
            let _slot = slot;
            follow(reader, tx, every);
        });
        if let Err(e) = spawned {
            return Err(status(&self.sh, internal(e)));
        }
        Ok(Response::new(OneAtATime::new(tokio_stream::wrappers::ReceiverStream::new(rx))))
    }

    async fn lease_grant(&self, req: Request<pb::LeaseGrantRequest>) -> Result<Response<pb::LeaseGrantResponse>, Status> {
        let r = req.into_inner();
        self.run(move |sh| {
            let (l, ttl) = lease_grant(sh, &r.session, r.ttl)?;
            Ok(pb::LeaseGrantResponse { header: header(sh), lease: l.id, ttl, session: r.session })
        })
        .await
        .map(Response::new)
    }

    async fn lease_keep_alive(&self, req: Request<pb::LeaseKeepAliveRequest>) -> Result<Response<pb::LeaseKeepAliveResponse>, Status> {
        let id = req.into_inner().lease;
        self.run(move |sh| {
            let l = lease_keepalive(sh, id)?;
            Ok(pb::LeaseKeepAliveResponse { header: header(sh), lease: id, ttl: l.ttl.as_secs_f64() })
        })
        .await
        .map(Response::new)
    }

    async fn lease_revoke(&self, req: Request<pb::LeaseRevokeRequest>) -> Result<Response<pb::LeaseRevokeResponse>, Status> {
        let id = req.into_inner().lease;
        self.run(move |sh| {
            let expired = lease_revoke(sh, id)?;
            Ok(pb::LeaseRevokeResponse { header: header(sh), lease: id, expired })
        })
        .await
        .map(Response::new)
    }

    async fn status(&self, _req: Request<pb::StatusRequest>) -> Result<Response<pb::StatusResponse>, Status> {
        let sh = &self.sh;
        let (events, compact) = {
            let log = sh.log.lock().unwrap_or_else(|p| p.into_inner());
            (log.len() as i64, log.compacted)
        };
        let leases = sh
            .leases
            .lock()
            .unwrap()
            .list()
            .iter()
            .map(|l| pb::LeaseInfo { lease: l.id, session: l.session.clone(), ttl: l.ttl.as_secs_f64(), left: l.expires.saturating_duration_since(std::time::Instant::now()).as_secs_f64() })
            .collect();
        let n = |a: &AtomicU64| a.load(Ordering::Relaxed) as i64;
        Ok(Response::new(pb::StatusResponse {
            header: header(sh),
            server: SERVER.into(),
            version: crate::VERSION.into(),
            pid: i64::from(std::process::id()),
            store: sh.ctx.db_path.to_string_lossy().into_owned(),
            connections: n(&sh.connections),
            hooks: n(&sh.hooks_served),
            watches: n(&sh.watches),
            events,
            compact_revision: compact,
            leases,
            grpc_calls: n(&sh.calls),
            grpc_connections: n(&sh.connections),
        }))
    }

    async fn revision(&self, _req: Request<pb::RevisionRequest>) -> Result<Response<pb::RevisionResponse>, Status> {
        Ok(Response::new(pb::RevisionResponse { header: header(&self.sh) }))
    }

    async fn reload_policy(&self, _req: Request<pb::ReloadPolicyRequest>) -> Result<Response<pb::ReloadPolicyResponse>, Status> {
        self.run(|sh| {
            let r = {
                let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
                mascc_stig_sdk::local::reload_policy(&db, &sh.ctx, "reload")?
            };
            Ok(pb::ReloadPolicyResponse {
                header: header(sh),
                changed: r.changed,
                keys: r.keys,
                at_once: r.at_once,
                new_work: r.new_work,
                summary: r.summary,
                profile: r.profile,
                policy: wire::to_struct(&r.policy),
                before: wire::to_struct(&r.before),
                after: wire::to_struct(&r.after),
            })
        })
        .await
        .map(Response::new)
    }

    async fn state(&self, req: Request<pb::StateRequest>) -> Result<Response<pb::StateResponse>, Status> {
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        // Who asks (signals.events): a local harness may name the user it asks for; over TCP, the token's.
        let user = match r.as_user.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
            Some(u) if !caller.remote => u.to_string(),
            _ => caller.user.clone(),
        };
        self.run(move |sh| {
            // On a connection of its own: the works' git runs without holding the server's store.
            let db = SqliteStore::open(&sh.ctx.db_path, mascc_stig_store::StoreOptions::default())?;
            let o = mascc_stig_sdk::StateOptions { work: r.work, level: r.level, as_user: None };
            let states = mascc_stig_sdk::local::state(Some(&db), &sh.ctx, &o, Some(&user)).map_err(|e| match e {
                SdkError::Internal(m) if m.starts_with("invalid: ") => invalid(m.trim_start_matches("invalid: ").to_string()),
                e => WireError::from(e),
            })?;
            Ok(pb::StateResponse { header: header(sh), states: states.iter().filter_map(wire::to_struct).collect() })
        })
        .await
        .map(Response::new)
    }

    async fn register_workspace(&self, req: Request<pb::RegisterWorkspaceRequest>) -> Result<Response<pb::Workspace>, Status> {
        let key = options_of(&req);
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.run(move |sh| {
            let w = r.workspace.ok_or_else(|| invalid("RegisterWorkspace needs `workspace`: its `kind` and `locator`"))?;
            if w.kind.is_empty() || w.locator.is_empty() {
                return Err(invalid("RegisterWorkspace needs the workspace's `kind` and `locator`"));
            }
            let local = lend(sh, key)?;
            // Through a gateway the machine is the sandbox and the owner the agent, whatever the request says.
            let (machine, owner) = match &caller.sandbox {
                Some(s) => (Some(s.sandbox.clone()), Some(s.agent.clone())),
                None => (r.machine.clone(), r.owner.clone()),
            };
            if caller.sandbox.is_some() && r.clone_id.as_deref().is_none_or(|c| c.trim().is_empty()) {
                return Err(invalid("a sandbox registers its clone with a `clone_id` (the gateway names its machine)"));
            }
            let remote_clone = machine.as_deref().filter(|m| !m.trim().is_empty()).zip(r.clone_id.as_deref().filter(|c| !c.trim().is_empty()));
            let Some((machine, clone_id)) = remote_clone else {
                if caller.remote {
                    return Err(err("unsupported", "over TCP only a clone on the client's machine can be registered: give `machine` and `clone_id` (the server never reads a client's directory)"));
                }
                let ws = local.register_workspace(&w.kind, &w.locator, owner.as_deref())?;
                return Ok(wire::to_workspace(&ws));
            };
            if !mascc_stig_core::workspace::is_clone_kind(&w.kind) {
                return Err(err("unsupported", format!("a workspace on another machine is of kind {} or {} here (not {})", mascc_stig_core::workspace::CLONE, mascc_stig_core::workspace::SANDBOX, w.kind)));
            }
            // Through a gateway the workspace is a sandbox, whatever the request says; and only through a gateway.
            let kind = if caller.sandbox.is_some() { mascc_stig_core::workspace::SANDBOX } else { mascc_stig_core::workspace::CLONE };
            if w.kind == mascc_stig_core::workspace::SANDBOX && caller.sandbox.is_none() {
                return Err(err("forbidden", "a workspace of kind sandbox is registered only through its gateway (the gateway names the sandbox, its user and its agent)"));
            }
            if clone_id.contains(char::is_whitespace) || clone_id.contains('/') {
                return Err(invalid("a clone id is one word"));
            }
            let id = mascc_stig_core::workspace::derive_id(kind, &mascc_stig_core::workspace::machine_or_default(Some(machine)), clone_id);
            may_write(sh, &caller, &id)?;
            let (ws, target) = local.register_remote_clone(kind, machine, clone_id, &w.locator, owner.as_deref())?;
            let user = {
                let db = sh.store.lock().unwrap_or_else(|p| p.into_inner());
                match db.workspace_user(&ws.id)? {
                    Some(u) => u,
                    None if caller.user != sh.user => {
                        db.set_workspace_user(&ws.id, &caller.user)?;
                        caller.user.clone()
                    }
                    None => sh.user.clone(),
                }
            };
            Ok(pb::Workspace { target: Some(target), user: Some(user), ..wire::to_workspace(&ws) })
        })
        .await
        .map(Response::new)
    }

    async fn list_workspaces(&self, req: Request<pb::ListWorkspacesRequest>) -> Result<Response<pb::ListWorkspacesResponse>, Status> {
        let key = options_of(&req);
        let r = req.into_inner();
        self.run(move |sh| {
            let local = lend(sh, key)?;
            let list = local.list_workspaces(r.kind.as_deref().filter(|k| !k.is_empty()))?;
            Ok(pb::ListWorkspacesResponse { header: header(sh), workspaces: list.iter().map(wire::to_workspace).collect() })
        })
        .await
        .map(Response::new)
    }

    async fn hook(&self, req: Request<pb::HookRequest>) -> Result<Response<pb::HookResponse>, Status> {
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.run(move |sh| {
            if caller.remote {
                return Err(err("unsupported", "the Hook call is for hooks on the server's machine; a clone on another machine forwards its events (Forward)"));
            }
            let out = run_hook(sh, &r.env, r.args, r.input, r.cwd, r.elapsed, r.identity.into_iter().collect())?;
            Ok(pb::HookResponse { header: header(sh), exit: out.code, stdout: out.stdout, stderr: out.stderr })
        })
        .await
        .map(Response::new)
    }

    async fn forward(&self, req: Request<pb::ForwardRequest>) -> Result<Response<pb::ForwardResponse>, Status> {
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        let mut r = r;
        if let Some(s) = &caller.sandbox {
            // Through a gateway the agent of every event is the gateway's tag, whatever the event says.
            for e in &mut r.events {
                e.agent_label = Some(s.agent.clone());
            }
        }
        self.run(move |sh| {
            may_write(sh, &caller, &r.workspace_id)?;
            super::forward::forward(sh, r)
        })
        .await
        .map(Response::new)
    }

    async fn news(&self, req: Request<pb::NewsRequest>) -> Result<Response<pb::NewsResponse>, Status> {
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.run(move |sh| {
            // A workspace's news is what its owner may see: with warn.other_users restricting it, only its owner reads it.
            if mascc_stig_live::privacy::sight(&sh.ctx) != mascc_stig_live::privacy::Sight::All {
                may_write(sh, &caller, &r.workspace_id)?;
            }
            super::forward::news(sh, &r.workspace_id)
        })
        .await
        .map(Response::new)
    }

    async fn publish(&self, req: Request<pb::PublishRequest>) -> Result<Response<pb::PublishResponse>, Status> {
        let caller = caller_of(&self.sh, &req);
        let r = req.into_inner();
        self.run(move |sh| {
            may_write(sh, &caller, &r.workspace_id)?;
            super::forward::publish(sh, r)
        })
        .await
        .map(Response::new)
    }
}

/// `Validate` with `live`: the findings about another user's open work, as the caller may see them
/// (`warn.other_users`, mascc-stig-live `privacy`): without their code (`names`), or left out (`none`).
fn screen_findings(sh: &Shared, reader: &str, findings: Vec<pb::Finding>) -> Result<Vec<pb::Finding>, WireError> {
    use mascc_stig_live::privacy::{names_only, private_to_another, sight, Sight};
    let sight = sight(&sh.ctx);
    if sight == Sight::All {
        return Ok(findings);
    }
    let db = SqliteStore::open(&sh.ctx.db_path, StoreOptions::default())?;
    let mut out = Vec::with_capacity(findings.len());
    for mut f in findings {
        if !private_to_another(&db, f.other.as_ref().and_then(|o| o.txn_id), reader)? {
            out.push(f);
            continue;
        }
        if sight == Sight::Names {
            f.message = names_only(&f.message);
            f.diff.clear();
            for c in &mut f.callers {
                c.text.clear();
            }
            out.push(f);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::Entry;

    fn md(pairs: &[(&'static str, &str)]) -> tonic::metadata::MetadataMap {
        let mut m = tonic::metadata::MetadataMap::new();
        for (k, v) in pairs {
            m.insert(*k, v.parse().unwrap());
        }
        m
    }

    const TAG: &[(&str, &str)] = &[(mascc_proto::IDENTITY_USER, "carol"), (mascc_proto::IDENTITY_AGENT, "agent-7"), (mascc_proto::IDENTITY_SANDBOX, "sb-7")];

    #[test]
    fn identity_metadata_counts_only_with_a_gateway_token() {
        let user = Entry { user: "alice".into(), gateway: false };
        let gateway = Entry { user: "gw".into(), gateway: true };
        // A user's token: the identity metadata is ignored.
        let c = identify(Some(user.clone()), true, &md(TAG)).unwrap();
        assert_eq!(c, Caller { user: "alice".into(), remote: true, sandbox: None });
        // A gateway's token: the sandbox's identity.
        let c = identify(Some(gateway.clone()), true, &md(TAG)).unwrap();
        assert_eq!(c, Caller { user: "carol".into(), remote: true, sandbox: Some(super::super::Sandboxed { agent: "agent-7".into(), sandbox: "sb-7".into() }) });
        // A gateway's token without the whole identity: refused.
        for missing in 0..3 {
            let partial: Vec<(&'static str, &str)> = TAG.iter().enumerate().filter(|(i, _)| *i != missing).map(|(_, p)| *p).collect();
            assert!(identify(Some(gateway.clone()), true, &md(&partial)).unwrap_err().contains("identity"));
        }
        assert!(identify(Some(gateway), true, &md(&[(mascc_proto::IDENTITY_USER, " "), TAG[1], TAG[2]])).is_err(), "a blank name is no name");
        // No token, an unknown token.
        assert!(identify(None, false, &md(TAG)).unwrap_err().contains("needs a token"));
        assert!(identify(None, true, &md(TAG)).unwrap_err().contains("not one this server accepts"));
    }
}
