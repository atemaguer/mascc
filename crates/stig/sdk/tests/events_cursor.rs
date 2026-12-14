//! An Events stream opened without `since` (spec/grpc.md "Events", "Where a stream starts"): the client takes the
//! store's revision first (`Revision`) and names it on every subscription, so a connection lost before the first
//! event (or before `started`) loses none of the events written meanwhile, at the first reconnect and at every later
//! one. Against a fake server (this file), whose streams drop where the test says.

use std::collections::VecDeque;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mascc_proto::v1 as pb;
use mascc_proto::v1::mascc_server::{Mascc as MasccService, MasccServer};
use mascc_stig_sdk::client::Client;
use mascc_stig_sdk::{EventStream, EventsOptions, Mascc};
use tonic::{Request, Response, Status};

type Stream<T> = Pin<Box<dyn tokio_stream::Stream<Item = Result<T, Status>> + Send>>;

/// What one Events call does: append these revisions to the log first (events written while the client is not
/// connected), then send `started` (unless `before_started`), then at most `events` events, then drop (a status
/// without a mascc detail, as a lost connection is); `events: None`: stay open.
#[derive(Clone, Copy)]
struct Plan {
    append: usize,
    before_started: bool,
    events: Option<usize>,
}

#[derive(Default)]
struct State {
    revision: i64,
    plans: VecDeque<Plan>,
    /// The `since` of each Events call, in order.
    asked: Vec<Option<i64>>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<State>>);

fn event(revision: i64) -> pb::EventsResponse {
    let e = pb::Event { revision, kind: "begun".into(), ts: revision, ..Default::default() };
    pb::EventsResponse { revision, kind: Some(pb::events_response::Kind::Event(e)) }
}

#[tonic::async_trait]
impl MasccService for Fake {
    type WatchStream = Stream<pb::WatchResponse>;
    type EventsStream = Stream<pb::EventsResponse>;

    async fn open(&self, _: Request<pb::OpenRequest>) -> Result<Response<pb::OpenResponse>, Status> {
        Ok(Response::new(pb::OpenResponse::default()))
    }

    async fn revision(&self, _: Request<pb::RevisionRequest>) -> Result<Response<pb::RevisionResponse>, Status> {
        let revision = self.0.lock().unwrap().revision;
        Ok(Response::new(pb::RevisionResponse { header: Some(pb::ResponseHeader { revision }) }))
    }

    async fn events(&self, req: Request<pb::EventsRequest>) -> Result<Response<Self::EventsStream>, Status> {
        let since = req.into_inner().since;
        let mut st = self.0.lock().unwrap();
        st.asked.push(since);
        let plan = st.plans.pop_front().unwrap_or(Plan { append: 0, before_started: false, events: None });
        st.revision += plan.append as i64;
        let from = since.unwrap_or(st.revision);
        let mut out: Vec<Result<pb::EventsResponse, Status>> = vec![];
        if !plan.before_started {
            let started = pb::EventsStarted { since: from, from_current: since.is_none(), ..Default::default() };
            out.push(Ok(pb::EventsResponse { revision: from, kind: Some(pb::events_response::Kind::Started(started)) }));
            let n = plan.events.unwrap_or(usize::MAX);
            out.extend((from + 1..=st.revision).take(n).map(|r| Ok(event(r))));
        }
        if plan.events.is_some() || plan.before_started {
            out.push(Err(Status::unavailable("the connection was lost")));
            return Ok(Response::new(Box::pin(tokio_stream::iter(out))));
        }
        Ok(Response::new(Box::pin(tokio_stream::StreamExt::chain(tokio_stream::iter(out), tokio_stream::pending()))))
    }

    async fn watch(&self, _: Request<pb::WatchRequest>) -> Result<Response<Self::WatchStream>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn begin(&self, _: Request<pb::BeginRequest>) -> Result<Response<pb::BeginResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn observe(&self, _: Request<pb::ObserveRequest>) -> Result<Response<pb::ObserveResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn invalidations(&self, _: Request<pb::InvalidationsRequest>) -> Result<Response<pb::InvalidationsResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn read(&self, _: Request<pb::ReadRequest>) -> Result<Response<pb::ReadResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn sync(&self, _: Request<pb::SyncRequest>) -> Result<Response<pb::SyncResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn validate(&self, _: Request<pb::ValidateRequest>) -> Result<Response<pb::ValidateResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn prepare(&self, _: Request<pb::PrepareRequest>) -> Result<Response<pb::PrepareResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn commit(&self, _: Request<pb::CommitRequest>) -> Result<Response<pb::CommitResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn abort(&self, _: Request<pb::AbortRequest>) -> Result<Response<pb::AbortResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn txn_lease(&self, _: Request<pb::TxnLeaseRequest>) -> Result<Response<pb::TxnLeaseResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn lease_grant(&self, _: Request<pb::LeaseGrantRequest>) -> Result<Response<pb::LeaseGrantResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn lease_keep_alive(&self, _: Request<pb::LeaseKeepAliveRequest>) -> Result<Response<pb::LeaseKeepAliveResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn lease_revoke(&self, _: Request<pb::LeaseRevokeRequest>) -> Result<Response<pb::LeaseRevokeResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn status(&self, _: Request<pb::StatusRequest>) -> Result<Response<pb::StatusResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn hook(&self, _: Request<pb::HookRequest>) -> Result<Response<pb::HookResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn register_workspace(&self, _: Request<pb::RegisterWorkspaceRequest>) -> Result<Response<pb::Workspace>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn list_workspaces(&self, _: Request<pb::ListWorkspacesRequest>) -> Result<Response<pb::ListWorkspacesResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn forward(&self, _: Request<pb::ForwardRequest>) -> Result<Response<pb::ForwardResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn news(&self, _: Request<pb::NewsRequest>) -> Result<Response<pb::NewsResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn publish(&self, _: Request<pb::PublishRequest>) -> Result<Response<pb::PublishResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn reload_policy(&self, _: Request<pb::ReloadPolicyRequest>) -> Result<Response<pb::ReloadPolicyResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
    async fn state(&self, _: Request<pb::StateRequest>) -> Result<Response<pb::StateResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
}

/// Serve the fake on a socket in `dir`, on a runtime of its own (kept alive by the returned value).
fn serve(dir: &Path, fake: Fake) -> (tokio::runtime::Runtime, std::path::PathBuf) {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let sock = dir.join("grpc.sock");
    let listener = rt.block_on(async { tokio::net::UnixListener::bind(&sock) }).unwrap();
    rt.spawn(tonic::transport::Server::builder().add_service(MasccServer::new(fake)).serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener)));
    (rt, sock)
}

fn connect(sock: &Path) -> Mascc {
    let c = Client::connect_at(mascc_proto::Address::Unix(sock.to_path_buf()), pb::ConnectionOptions::default()).unwrap();
    Mascc::with_backend(Arc::new(c), 50)
}

fn take(st: &mut EventStream, n: usize) -> Vec<i64> {
    let until = Instant::now() + Duration::from_secs(10);
    let mut out = vec![];
    while out.len() < n && Instant::now() < until {
        if let Some(e) = st.next_timeout(Duration::from_millis(100)) {
            out.push(e.unwrap()["revision"].as_i64().unwrap());
        }
    }
    out
}

#[test]
fn a_stream_without_since_dropped_before_its_first_event_loses_nothing_at_any_reconnect() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    {
        let mut st = fake.0.lock().unwrap();
        st.revision = 5;
        st.plans = VecDeque::from([
            // Two events written, then the connection drops before `started`.
            Plan { append: 2, before_started: true, events: None },
            // One more; `started`, then a drop before any event.
            Plan { append: 1, before_started: false, events: Some(0) },
            // One more; two events delivered, then a drop.
            Plan { append: 1, before_started: false, events: Some(2) },
            // One more, then the rest, live.
            Plan { append: 1, before_started: false, events: None },
        ]);
    }
    let (_rt, sock) = serve(dir.path(), fake.clone());
    let m = connect(&sock);
    let mut st = m.events(&EventsOptions::default()).unwrap();
    assert_eq!(st.revision(), 5, "where it starts: the store's revision when it was opened");
    assert_eq!(take(&mut st, 5), [6, 7, 8, 9, 10], "every event after the open, once, in order");
    assert_eq!(fake.0.lock().unwrap().asked, [Some(5), Some(5), Some(5), Some(7)], "every subscription names a revision");
    m.close().unwrap();
}

#[test]
fn a_stream_from_a_revision_resumes_from_its_last_event() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::default();
    {
        let mut st = fake.0.lock().unwrap();
        st.revision = 9;
        st.plans = VecDeque::from([Plan { append: 0, before_started: true, events: None }, Plan { append: 1, before_started: false, events: Some(1) }]);
    }
    let (_rt, sock) = serve(dir.path(), fake.clone());
    let m = connect(&sock);
    let mut st = m.events(&EventsOptions::default().since(8)).unwrap();
    assert_eq!(take(&mut st, 2), [9, 10]);
    assert_eq!(fake.0.lock().unwrap().asked, [Some(8), Some(8), Some(9)]);
    m.close().unwrap();
}
