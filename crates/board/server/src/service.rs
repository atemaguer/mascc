//! The `Board` service (proto/mascc/board/v1/board.proto): every RPC resolves its connection's options and its
//! caller ([`Shared::context`]), then runs the part's handler (core.rs, tasks.rs, inbox.rs) on a blocking thread,
//! since the library is synchronous. `Events` runs the library's stream on a thread of its own, feeding a bounded
//! channel: a subscriber that falls behind by the channel's size gets `gap` and the stream ends (§8.4).

use crate::convert as cv;
use crate::{core, inbox, tasks};
use mascc_board::{Board, BoardAddress, BoardConfig, BoardError, Caller, Code, Result};
use mascc_identity::{Principal, ProfileName, Verbs};
use mascc_proto::board::v1 as pb;
use mascc_proto::board::v1::board_server::{Board as BoardRpc, BoardServer};
use prost::Message;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status};

/// The test control that moves the board's clock forward (§10.2), in milliseconds.
pub const TEST_ADVANCE_MS: &str = "mascc-board-test-advance-ms";
/// The test control that compacts the log up to a cursor (§10.2).
pub const TEST_COMPACT: &str = "mascc-board-test-compact";

/// The board's clock: the system's plus every advance of the test control (§10.2); it never goes back.
#[derive(Debug, Default)]
pub struct TestClock {
    offset: AtomicI64,
}

impl TestClock {
    pub fn advance(&self, ms: i64) {
        self.offset.fetch_add(ms.max(0), Ordering::SeqCst);
    }
}

impl mascc_kernel::clock::Clock for TestClock {
    fn now_ms(&self) -> i64 {
        mascc_kernel::clock::SystemClock.now_ms() + self.offset.load(Ordering::SeqCst)
    }
}

/// What every call of a server shares.
pub struct Shared {
    pub org: String,
    pub project: String,
    /// The store every board of the project is on.
    pub store: Arc<dyn mascc_kernel::Store>,
    pub main: Board,
    /// The main board's configuration, which the others share but for their address.
    main_config: BoardConfig,
    boards: Mutex<HashMap<String, Board>>,
    /// The claim reapers of the boards opened (§6.4): stopped when dropped.
    reapers: Mutex<Vec<mascc_board::Reaper>>,
    /// The boards made by an `Open` (§2.1) that an older server kept in `made_path`, beside the store. The store now
    /// keeps them ([`Board::make`]), so every server of a database knows them; the file is still read.
    made: Mutex<BTreeSet<String>>,
    /// That file: a board deleted (§2.12) is taken out of it.
    made_path: PathBuf,
    /// The local principal: the server's OS user, a person (§9.2).
    pub user: Principal,
    /// `--test`: the test controls are taken (§10.2).
    pub test: bool,
    pub clock: Arc<TestClock>,
    /// The keys of the TCP listener's tokens (None: no TCP listener).
    pub keys: Option<Mutex<crate::keys::Keys>>,
    /// The implicit grant to everyone on `*` of a call over TCP (§9.3): none, a hosted board's, unless the server was
    /// started with `--tcp-implicit-grant` (every verb, the local one). A call on the socket has every verb.
    pub tcp_implicit_grant: Verbs,
    /// The longest one `Wait` waits (§8.5), in milliseconds: 5 minutes, unless `--max-wait-ms` lowers it.
    pub max_wait_ms: i64,
    // Keep blocking workers available to renew claims and service short calls.
    subscriptions: Arc<tokio::sync::Semaphore>,
}

/// A segment of a channel (§2.2) of at most 64 bytes: what a project, board and profile name is (§2.1, §10.3).
pub fn segment_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 64 && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
}

fn options_err(message: impl Into<String>) -> BoardError {
    BoardError::invalid("options", message)
}

/// Who the transport says the caller is: the local user (Unix socket), or a verified token (TCP).
#[derive(Clone)]
enum Credential {
    Local,
    Token(Box<mascc_identity::Verified>),
}

impl Shared {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        org: &str,
        project: &str,
        main: Board,
        main_config: BoardConfig,
        made_path: PathBuf,
        user: Principal,
        test: bool,
        clock: Arc<TestClock>,
        keys: Option<crate::keys::Keys>,
    ) -> Shared {
        let made: BTreeSet<String> = std::fs::read_to_string(&made_path).unwrap_or_default().lines().map(str::trim).filter(|l| segment_ok(l)).map(str::to_string).collect();
        Shared {
            org: org.into(),
            project: project.into(),
            store: main.store().clone(),
            boards: Mutex::new(HashMap::from([(mascc_board::MAIN.to_string(), main.clone())])),
            reapers: Mutex::new(vec![main.spawn_reaper(REAP_EVERY)]),
            main,
            main_config,
            made: Mutex::new(made),
            made_path,
            user,
            test,
            clock,
            keys: keys.map(Mutex::new),
            tcp_implicit_grant: Verbs::NONE,
            max_wait_ms: core::MAX_WAIT_MS,
            subscriptions: Arc::new(tokio::sync::Semaphore::new(256)),
        }
    }

    fn board_object(&self, name: &str) -> Result<Board> {
        let mut boards = self.boards.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(b) = boards.get(name) {
            return Ok(b.clone());
        }
        let config = BoardConfig { address: BoardAddress::new(&self.org, &self.project, name)?, implicit_grant: Verbs::ALL, ..self.main_config.clone() };
        let b = Board::open(self.store.clone(), config)?;
        self.reapers.lock().unwrap_or_else(|p| p.into_inner()).push(b.spawn_reaper(REAP_EVERY));
        boards.insert(name.to_string(), b.clone());
        Ok(b)
    }

    /// Whether the board exists (§2.1): `main`, one with events, or one made by an `Open` on any server of the store
    /// (or listed in an older server's file).
    fn exists(&self, name: &str, board: &Board) -> Result<bool> {
        if name == mascc_board::MAIN || self.made.lock().unwrap_or_else(|p| p.into_inner()).contains(name) {
            return Ok(true);
        }
        board.exists()
    }

    fn credential(&self, md: &MetadataMap, tcp: bool) -> Result<Credential> {
        if !tcp {
            return Ok(Credential::Local);
        }
        let given = md.get(mascc_proto::AUTHORIZATION).and_then(|v| v.to_str().ok()).map(str::trim);
        let token = given.and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer "))).map(str::trim).filter(|t| !t.is_empty());
        let unauth = |reason: &str, m: String| BoardError::new(Code::Unauthenticated, Some(reason), m);
        let Some(token) = token else {
            return Err(unauth("missing", "this server needs a token over TCP: send `authorization: Bearer <token>` (mascc board token mints one)".into()));
        };
        let Some(keys) = &self.keys else { return Err(unauth("unknown", "this listener has no keys".into())) };
        let v = keys.lock().unwrap_or_else(|p| p.into_inner()).verify(token).map_err(|e| match e {
            mascc_identity::TokenError::Expired => unauth("expired", e.to_string()),
            _ => unauth("unknown", e.to_string()),
        })?;
        if v.tenant().org.as_str() != self.org || v.tenant().project.as_str() != self.project {
            return Err(unauth("unknown", format!("the token is for {}, not {}/{}", v.tenant(), self.org, self.project)));
        }
        Ok(Credential::Token(Box::new(v)))
    }

    /// The board and the caller of a call, from its metadata (§10.3), after its test controls (§10.2). `entry`: `Open`
    /// may make a board (§2.1); `DeleteBoard` is answered on one that does not exist (§2.12).
    pub fn context(&self, md: &MetadataMap, tcp: bool, entry: Entry) -> Result<(Board, Caller)> {
        let advance = md.get(TEST_ADVANCE_MS).map(|v| v.to_str().map(str::to_string).unwrap_or_default());
        let compact = md.get(TEST_COMPACT).map(|v| v.to_str().map(str::to_string).unwrap_or_default());
        if (advance.is_some() || compact.is_some()) && (!self.test || tcp) {
            return Err(options_err(format!("{TEST_ADVANCE_MS} and {TEST_COMPACT} are test controls: only a local server started with --test takes them (spec/board.md §10.2)")));
        }
        let cred = self.credential(md, tcp)?;
        let opts = match md.get_bin(mascc_proto::board::OPTIONS_METADATA) {
            None => pb::BoardOptions::default(),
            Some(v) => {
                let bytes = v.to_bytes().map_err(|_| options_err(format!("{}: not base64", mascc_proto::board::OPTIONS_METADATA)))?;
                pb::BoardOptions::decode(bytes).map_err(|e| options_err(format!("{}: not a BoardOptions: {e}", mascc_proto::board::OPTIONS_METADATA)))?
            }
        };
        if let Some(p) = &opts.project {
            if !segment_ok(p) {
                return Err(options_err(format!("project {p:?}: a channel segment ([a-z0-9][a-z0-9._-]*) of at most 64 bytes")));
            }
            if *p != self.project {
                return Err(BoardError::not_found("project", format!("this server serves the project {}, not {p}: start `mascc board serve --project {p}` for it", self.project)));
            }
        }
        let name = opts.board.clone().unwrap_or_else(|| mascc_board::MAIN.to_string());
        if !segment_ok(&name) {
            return Err(options_err(format!("board {name:?}: a channel segment ([a-z0-9][a-z0-9._-]*) of at most 64 bytes")));
        }
        let profile = match &opts.profile {
            None => None,
            Some(p) if segment_ok(p) => Some(ProfileName::new(p.as_str()).map_err(|e| options_err(e.to_string()))?),
            Some(p) => return Err(options_err(format!("profile {p:?}: a channel segment ([a-z0-9][a-z0-9._-]*) of at most 64 bytes"))),
        };
        let service = match &opts.service {
            None => None,
            Some(n) => {
                let p = Principal::service(n.as_str()).map_err(|e| options_err(format!("service {n:?}: {e}")))?;
                if !self.main_config.observers.contains(&p) {
                    return Err(BoardError::new(Code::Forbidden, Some("observer"), format!("service {n:?} is not an observer of this server (spec/board.md §3.2): start it with `mascc board serve --observer {n}`")));
                }
                Some(p)
            }
        };
        let caller = match cred {
            Credential::Local => Caller { principal: service.unwrap_or_else(|| self.user.clone()), profile, capabilities: None, boards: None },
            Credential::Token(v) => {
                // A token's profile is the caller's; the options may name it again, or name one when it has none.
                let profile = match (&v.claims.profile, profile) {
                    (Some(t), Some(o)) if *t != o => return Err(options_err(format!("profile {o}: the token is for the profile {t}"))),
                    (Some(t), _) => Some(t.clone()),
                    (None, o) => o,
                };
                if let Some(p) = service.filter(|p| *p != v.claims.principal) {
                    return Err(options_err(format!("service {}: the token is for {}", p.name(), v.claims.principal)));
                }
                Caller { principal: v.claims.principal.clone(), profile, capabilities: Some(v.caps.clone()), boards: v.claims.boards.clone() }
            }
        };
        // A token limited to boards is refused on any other, before the board is looked at (§9.6): it neither makes
        // one nor learns whether it exists.
        mascc_board::check_board(&caller, &name)?;
        let board = self.board_object(&name)?;
        // The implicit grant follows the listener (§9.3): the socket's caller has a local board's, a TCP caller the
        // server's for TCP (none unless `--tcp-implicit-grant`).
        let board = if tcp { board.with_implicit_grant(self.tcp_implicit_grant) } else { board };
        // An Open makes a board that does not exist for a caller with `manage` on the project's `main` (§2.1): the
        // library decides that ([`Board::whoami`]), on the main board's grants, the new board having none yet.
        if entry == Entry::Call && !self.exists(&name, &board)? {
            return Err(BoardError::not_found("board", format!("the project {} has no board {name}: an Open from a caller with manage makes it", self.project)));
        }
        if let Some(ms) = advance {
            let n: i64 = ms.trim().parse().ok().filter(|n| *n >= 0).ok_or_else(|| options_err(format!("{TEST_ADVANCE_MS}: {ms:?} is not a number of milliseconds")))?;
            self.clock.advance(n);
            // What fell due by the new time is done before the call runs (§10.2): expired claims are reaped.
            let boards: Vec<Board> = self.boards.lock().unwrap_or_else(|p| p.into_inner()).values().cloned().collect();
            for b in boards {
                b.reap_expired_claims()?;
            }
        }
        if let Some(c) = compact {
            board.compact_to(c.trim())?;
        }
        Ok((board, caller))
    }

    /// `DeleteBoard` (§2.12): the board named again, then the library's delete; a board an older server listed in
    /// its file is taken out of it, so that it does not exist again at the next start.
    fn delete_board(&self, board: &Board, caller: &Caller, r: pb::DeleteBoardRequest) -> Result<pb::DeleteBoardResponse> {
        let name = &board.address().board;
        if r.board != *name {
            return Err(BoardError::field(format!("board: {:?} is not the connection's board {name:?}: name the board to delete (spec/board.md §2.12)", r.board)));
        }
        // A board an older server's file lists but nothing in the store knows has nothing to delete in the store; it is
        // taken out of the file all the same.
        let (deleted, h) = board.delete_board(caller)?;
        let listed = self.forget(name);
        Ok(pb::DeleteBoardResponse { header: cv::header(&h), deleted: deleted || listed })
    }

    /// Take a deleted board out of the boards an older server's file listed; whether it was listed.
    fn forget(&self, name: &str) -> bool {
        let mut made = self.made.lock().unwrap_or_else(|p| p.into_inner());
        if !made.remove(name) {
            return false;
        }
        let rest: String = made.iter().map(|b| format!("{b}\n")).collect();
        let _ = std::fs::write(&self.made_path, rest);
        true
    }

    /// The parts this server has built (§1.3), by the names `Open` lists.
    pub fn parts() -> Vec<String> {
        let mut parts = vec!["core".to_string(), "grants".to_string(), "keys".to_string()];
        if tasks::BUILT {
            parts.push(tasks::PART.into());
        }
        if inbox::BUILT {
            parts.push(inbox::PART.into());
        }
        if DIRECT_BUILT {
            parts.push("direct".into());
        }
        parts
    }

    fn open(&self, board: &Board, caller: &Caller) -> Result<pb::OpenResponse> {
        let (actor, tier, h) = board.whoami(caller)?;
        let a = board.address();
        Ok(pb::OpenResponse {
            header: cv::header(&h),
            server: format!("mascc/{}", env!("CARGO_PKG_VERSION")),
            version: env!("CARGO_PKG_VERSION").into(),
            organisation: a.org.to_string(),
            project: a.project.to_string(),
            board: a.board.clone(),
            caller: Some(cv::actor(&actor)),
            tier: cv::tier(tier) as i32,
            limits: Some(limits()),
            parts: Shared::parts(),
        })
    }
}

/// Which call a context is for (§2.1, §2.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// `Open`: makes a board that does not exist, for a caller with `manage`.
    Open,
    /// `DeleteBoard`: answered on a board that does not exist too (`deleted` false).
    Delete,
    /// Any other call: fails on a board that does not exist.
    Call,
}

/// How often each board's reaper ends expired claims (§6.4); a reader never sees an expired claim as live anyway.
const REAP_EVERY: Duration = Duration::from_secs(1);

/// The limits and brakes this server applies (§3, §6.3, §7.7): the specification's defaults, as the board defines them
/// (its limits, [`TaskSettings`](mascc_board::TaskSettings) and [`InboxSettings`](mascc_board::InboxSettings)).
pub fn limits() -> pb::Limits {
    use mascc_board::limits as l;
    let (t, i) = (mascc_board::TaskSettings::default(), mascc_board::InboxSettings::default());
    let ms = |d: Duration| d.as_millis() as i64;
    pb::Limits {
        text_bytes: l::MAX_TEXT as i64,
        labels_per_item: l::MAX_LABELS as i32,
        data_blocks_per_item: l::MAX_BLOCKS as i32,
        data_block_bytes: l::MAX_BLOCK_BYTES as i64,
        refs_per_item: l::MAX_REFS as i32,
        tasks_per_plan: t.max_plan as i32,
        lease_min_ms: ms(t.lease_min),
        lease_max_ms: ms(t.lease_max),
        lease_default_ms: ms(t.lease_default),
        max_claim_ms: ms(t.max_claim),
        max_attempts: t.max_attempts as i32,
        wakes_per_actor_hour: i.wakes_per_actor_hour as i32,
        wakes_per_pair_task: i.wakes_per_pair_task as i32,
        wakes_per_thread_hour: i.wakes_per_thread_hour as i32,
        max_hops: i.max_hops,
        duplicate_window_ms: i.duplicate_window_ms,
        debounce_ms: i.debounce_ms,
        digest_bytes: i.digest_budget_bytes as i64,
        wait_max_ms: ms(l::MAX_WAIT),
    }
}

/// The service, for one transport (`tcp`: calls need a token).
#[derive(Clone)]
pub struct Svc {
    sh: Arc<Shared>,
    tcp: bool,
}

pub fn service(sh: Arc<Shared>, tcp: bool) -> BoardServer<Svc> {
    BoardServer::new(Svc { sh, tcp })
}

/// Whether direct channels (part `direct`, §2.2) are served: the library's inbox addresses and wakes their members.
const DIRECT_BUILT: bool = true;

/// A channel of a direct conversation, refused unless the part `direct` is built (§2.2, §1.3).
fn no_direct(channel: &str, call: &str) -> Result<()> {
    if !DIRECT_BUILT && (channel == "direct" || channel.starts_with("direct/")) {
        return Err(tasks::not_built("direct", call));
    }
    Ok(())
}

type Handler<Q, A> = fn(&Board, &Caller, Q) -> Result<A>;

impl Svc {
    /// Run a call: its context, then `f`, on a blocking thread; a failure as its status with the board error.
    async fn run<Q: Send + 'static, A: Send + 'static>(&self, req: Request<Q>, f: Handler<Q, A>) -> std::result::Result<Response<A>, Status> {
        self.run_with_slot(req, f, None).await
    }

    fn subscription(&self) -> std::result::Result<tokio::sync::OwnedSemaphorePermit, Status> {
        self.sh.subscriptions.clone().try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("subscriber limit reached, retry with backoff"))
    }

    async fn run_with_slot<Q: Send + 'static, A: Send + 'static>(&self, req: Request<Q>, f: Handler<Q, A>, slot: Option<tokio::sync::OwnedSemaphorePermit>) -> std::result::Result<Response<A>, Status> {
        let (sh, tcp) = (self.sh.clone(), self.tcp);
        let (md, _, q) = req.into_parts();
        let out = tokio::task::spawn_blocking(move || -> Result<A> {
            let _slot = slot;
            let (board, caller) = sh.context(&md, tcp, Entry::Call)?;
            f(&board, &caller, q).map_err(|e| fill_revision(&board, e))
        })
        .await
        .unwrap_or_else(|e| Err(BoardError::internal(format!("the call's thread failed: {e}"))));
        out.map(Response::new).map_err(|e| cv::status(&e))
    }
}

/// The tenant's revision on an error that has none yet (§11).
fn fill_revision(board: &Board, mut e: BoardError) -> BoardError {
    if e.revision == 0 {
        e.revision = board.store().head(board.tenant()).unwrap_or(0);
    }
    e
}

type EventsStream = std::pin::Pin<Box<dyn tokio_stream::Stream<Item = std::result::Result<pb::EventsResponse, Status>> + Send>>;

#[tonic::async_trait]
impl BoardRpc for Svc {
    async fn open(&self, req: Request<pb::OpenRequest>) -> std::result::Result<Response<pb::OpenResponse>, Status> {
        let (sh, tcp) = (self.sh.clone(), self.tcp);
        let (md, _, q) = req.into_parts();
        let out = tokio::task::spawn_blocking(move || -> Result<pb::OpenResponse> {
            // Options in the request body are checked like those of the metadata: they must agree.
            let mut md = md;
            if let Some(o) = q.options {
                let given = md.get_bin(mascc_proto::board::OPTIONS_METADATA).and_then(|v| v.to_bytes().ok()).and_then(|b| pb::BoardOptions::decode(b).ok());
                match given {
                    Some(g) if g.project != o.project || g.board != o.board || g.profile != o.profile => {
                        return Err(options_err("the options of the request and of the metadata differ: send the same options on every call (§10.3)"));
                    }
                    Some(_) => {}
                    None => {
                        md.insert_bin(mascc_proto::board::OPTIONS_METADATA, tonic::metadata::MetadataValue::from_bytes(&o.encode_to_vec()));
                    }
                }
            }
            let (board, caller) = sh.context(&md, tcp, Entry::Open)?;
            sh.open(&board, &caller)
        })
        .await
        .unwrap_or_else(|e| Err(BoardError::internal(format!("the call's thread failed: {e}"))));
        out.map(Response::new).map_err(|e| cv::status(&e))
    }

    async fn channels(&self, req: Request<pb::ChannelsRequest>) -> std::result::Result<Response<pb::ChannelsResponse>, Status> {
        self.run(req, |b, c, r| {
            let mut out = core::channels(b, c, r)?;
            out.channels.retain(|ch| DIRECT_BUILT || !ch.direct);
            Ok(out)
        })
        .await
    }
    async fn post(&self, req: Request<pb::PostRequest>) -> std::result::Result<Response<pb::PostResponse>, Status> {
        self.run(req, |b, c, r| {
            no_direct(&r.channel, "Post")?;
            core::post(b, c, r)
        })
        .await
    }
    async fn reply(&self, req: Request<pb::ReplyRequest>) -> std::result::Result<Response<pb::ReplyResponse>, Status> {
        self.run(req, core::reply).await
    }
    async fn edit(&self, req: Request<pb::EditRequest>) -> std::result::Result<Response<pb::EditResponse>, Status> {
        self.run(req, core::edit).await
    }
    async fn delete(&self, req: Request<pb::DeleteRequest>) -> std::result::Result<Response<pb::DeleteResponse>, Status> {
        self.run(req, core::delete).await
    }
    async fn react(&self, req: Request<pb::ReactRequest>) -> std::result::Result<Response<pb::ReactResponse>, Status> {
        self.run(req, core::react).await
    }
    async fn label(&self, req: Request<pb::LabelRequest>) -> std::result::Result<Response<pb::LabelResponse>, Status> {
        self.run(req, core::label).await
    }
    async fn get_item(&self, req: Request<pb::GetItemRequest>) -> std::result::Result<Response<pb::GetItemResponse>, Status> {
        self.run(req, core::get_item).await
    }
    async fn read(&self, req: Request<pb::ReadRequest>) -> std::result::Result<Response<pb::ReadResponse>, Status> {
        self.run(req, |b, c, r| {
            if let Some(pb::read_request::Scope::Channel(ch)) = &r.scope {
                no_direct(ch, "Read")?;
            }
            core::read(b, c, r)
        })
        .await
    }
    async fn threads(&self, req: Request<pb::ThreadsRequest>) -> std::result::Result<Response<pb::ThreadsResponse>, Status> {
        self.run(req, |b, c, r| {
            no_direct(&r.channel, "Threads")?;
            core::threads(b, c, r)
        })
        .await
    }
    async fn register_schema(&self, req: Request<pb::RegisterSchemaRequest>) -> std::result::Result<Response<pb::RegisterSchemaResponse>, Status> {
        self.run(req, core::register_schema).await
    }
    async fn get_schema(&self, req: Request<pb::GetSchemaRequest>) -> std::result::Result<Response<pb::GetSchemaResponse>, Status> {
        self.run(req, core::get_schema).await
    }
    async fn list_schemas(&self, req: Request<pb::ListSchemasRequest>) -> std::result::Result<Response<pb::ListSchemasResponse>, Status> {
        self.run(req, core::list_schemas).await
    }
    async fn create_task(&self, req: Request<pb::CreateTaskRequest>) -> std::result::Result<Response<pb::CreateTaskResponse>, Status> {
        self.run(req, tasks::create_task).await
    }
    async fn plan_tasks(&self, req: Request<pb::PlanTasksRequest>) -> std::result::Result<Response<pb::PlanTasksResponse>, Status> {
        self.run(req, tasks::plan_tasks).await
    }
    async fn list_tasks(&self, req: Request<pb::ListTasksRequest>) -> std::result::Result<Response<pb::ListTasksResponse>, Status> {
        self.run(req, tasks::list_tasks).await
    }
    async fn ready_tasks(&self, req: Request<pb::ReadyTasksRequest>) -> std::result::Result<Response<pb::ReadyTasksResponse>, Status> {
        self.run(req, tasks::ready_tasks).await
    }
    async fn claim_task(&self, req: Request<pb::ClaimTaskRequest>) -> std::result::Result<Response<pb::ClaimTaskResponse>, Status> {
        self.run(req, tasks::claim_task).await
    }
    async fn renew_claim(&self, req: Request<pb::RenewClaimRequest>) -> std::result::Result<Response<pb::RenewClaimResponse>, Status> {
        self.run(req, tasks::renew_claim).await
    }
    async fn release_claim(&self, req: Request<pb::ReleaseClaimRequest>) -> std::result::Result<Response<pb::ReleaseClaimResponse>, Status> {
        self.run(req, tasks::release_claim).await
    }
    async fn block_task(&self, req: Request<pb::BlockTaskRequest>) -> std::result::Result<Response<pb::BlockTaskResponse>, Status> {
        self.run(req, tasks::block_task).await
    }
    async fn unblock_task(&self, req: Request<pb::UnblockTaskRequest>) -> std::result::Result<Response<pb::UnblockTaskResponse>, Status> {
        self.run(req, tasks::unblock_task).await
    }
    async fn complete_task(&self, req: Request<pb::CompleteTaskRequest>) -> std::result::Result<Response<pb::CompleteTaskResponse>, Status> {
        self.run(req, tasks::complete_task).await
    }
    async fn fail_task(&self, req: Request<pb::FailTaskRequest>) -> std::result::Result<Response<pb::FailTaskResponse>, Status> {
        self.run(req, tasks::fail_task).await
    }
    async fn cancel_task(&self, req: Request<pb::CancelTaskRequest>) -> std::result::Result<Response<pb::CancelTaskResponse>, Status> {
        self.run(req, tasks::cancel_task).await
    }
    async fn assign_task(&self, req: Request<pb::AssignTaskRequest>) -> std::result::Result<Response<pb::AssignTaskResponse>, Status> {
        self.run(req, tasks::assign_task).await
    }
    async fn link(&self, req: Request<pb::LinkRequest>) -> std::result::Result<Response<pb::LinkResponse>, Status> {
        self.run(req, tasks::link).await
    }
    async fn unlink(&self, req: Request<pb::UnlinkRequest>) -> std::result::Result<Response<pb::UnlinkResponse>, Status> {
        self.run(req, tasks::unlink).await
    }
    async fn inbox(&self, req: Request<pb::InboxRequest>) -> std::result::Result<Response<pb::InboxResponse>, Status> {
        self.run(req, inbox::inbox).await
    }
    async fn ack_inbox(&self, req: Request<pb::AckInboxRequest>) -> std::result::Result<Response<pb::AckInboxResponse>, Status> {
        self.run(req, inbox::ack_inbox).await
    }
    async fn set_presence(&self, req: Request<pb::SetPresenceRequest>) -> std::result::Result<Response<pb::SetPresenceResponse>, Status> {
        self.run(req, inbox::set_presence).await
    }
    async fn mark_read(&self, req: Request<pb::MarkReadRequest>) -> std::result::Result<Response<pb::MarkReadResponse>, Status> {
        self.run(req, inbox::mark_read).await
    }
    async fn follow(&self, req: Request<pb::FollowRequest>) -> std::result::Result<Response<pb::FollowResponse>, Status> {
        self.run(req, inbox::follow).await
    }
    async fn unfollow(&self, req: Request<pb::UnfollowRequest>) -> std::result::Result<Response<pb::UnfollowResponse>, Status> {
        self.run(req, inbox::unfollow).await
    }
    async fn list_grants(&self, req: Request<pb::ListGrantsRequest>) -> std::result::Result<Response<pb::ListGrantsResponse>, Status> {
        self.run(req, core::list_grants).await
    }
    async fn put_grant(&self, req: Request<pb::PutGrantRequest>) -> std::result::Result<Response<pb::PutGrantResponse>, Status> {
        self.run(req, core::put_grant).await
    }
    async fn delete_grant(&self, req: Request<pb::DeleteGrantRequest>) -> std::result::Result<Response<pb::DeleteGrantResponse>, Status> {
        self.run(req, core::delete_grant).await
    }
    async fn explain_grant(&self, req: Request<pb::ExplainGrantRequest>) -> std::result::Result<Response<pb::ExplainGrantResponse>, Status> {
        self.run(req, core::explain_grant).await
    }
    async fn delete_board(&self, req: Request<pb::DeleteBoardRequest>) -> std::result::Result<Response<pb::DeleteBoardResponse>, Status> {
        let (sh, tcp) = (self.sh.clone(), self.tcp);
        let (md, _, q) = req.into_parts();
        let out = tokio::task::spawn_blocking(move || -> Result<pb::DeleteBoardResponse> {
            let (board, caller) = sh.context(&md, tcp, Entry::Delete)?;
            sh.delete_board(&board, &caller, q).map_err(|e| fill_revision(&board, e))
        })
        .await
        .unwrap_or_else(|e| Err(BoardError::internal(format!("the call's thread failed: {e}"))));
        out.map(Response::new).map_err(|e| cv::status(&e))
    }
    async fn wait(&self, req: Request<pb::WaitRequest>) -> std::result::Result<Response<pb::WaitResponse>, Status> {
        let max = self.sh.max_wait_ms;
        let mut req = req;
        let r = req.get_mut();
        r.timeout_ms = Some(core::clamp(r.timeout_ms, core::DEFAULT_WAIT_MS.min(max), 1, max));
        self.run_with_slot(req, core::wait, Some(self.subscription()?)).await
    }

    type EventsStream = EventsStream;

    async fn events(&self, req: Request<pb::EventsRequest>) -> std::result::Result<Response<EventsStream>, Status> {
        let (sh, tcp) = (self.sh.clone(), self.tcp);
        let (md, _, r) = req.into_parts();
        let slot = self.subscription()?;
        let buffer = core::clamp(r.buffer, 1000, 16, 100_000) as usize;
        let progress = Duration::from_millis(core::clamp(r.progress_ms, 10_000, 10, 3_600_000) as u64);
        let started = tokio::task::spawn_blocking(move || -> Result<(mascc_board::Events, bool, Board)> {
            let (board, caller) = sh.context(&md, tcp, Entry::Call)?;
            let filter = cv::filter_in(r.filter.as_ref())?;
            for c in &filter.channels {
                no_direct(c.trim_end_matches('/'), "Events")?;
            }
            // Poll for cancellation even when the requested progress interval is an hour.
            // Split evenly so a 1.1 s interval takes two 550 ms waits, not two full seconds.
            let polls = progress.as_millis().div_ceil(1000);
            let progress = Duration::from_millis(progress.as_millis().div_ceil(polls) as u64);
            let from_current = r.cursor.is_none();
            let events = board.events(&caller, r.cursor.as_deref(), filter, mascc_board::EventsOptions { progress }).map_err(|e| fill_revision(&board, e))?;
            Ok((events, from_current, board))
        })
        .await
        .unwrap_or_else(|e| Err(BoardError::internal(format!("the call's thread failed: {e}"))));
        let (events, from_current, board) = started.map_err(|e| cv::status(&e))?;
        // One slot more than the buffer, for the gap.
        let (tx, rx) = tokio::sync::mpsc::channel(buffer + 1);
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            pump(&board, events, from_current, tx, progress)
        });
        Ok(Response::new(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))))
    }
}

/// Move the library's stream into the channel until the subscriber goes, the stream fails, or the subscriber falls
/// behind by the buffer: then `gap` with the position after the last response queued, and the end (§8.4).
fn pump(board: &Board, events: mascc_board::Events, from_current: bool, tx: tokio::sync::mpsc::Sender<std::result::Result<pb::EventsResponse, Status>>, progress: Duration) {
    use pb::events_response::Response as R;
    let mut sent: Option<String> = None;
    let mut last = std::time::Instant::now();
    for s in events {
        if tx.is_closed() {
            return;
        }
        let (msg, at) = match s {
            Ok(mascc_board::Streamed::Started(c)) => (R::Started(pb::EventsStarted { cursor: c.to_string(), from_current }), c.to_string()),
            Ok(mascc_board::Streamed::Event(e)) => {
                let c = e.cursor.to_string();
                (R::Event(cv::event(&e)), c)
            }
            Ok(mascc_board::Streamed::Progress(_)) if last.elapsed() < progress => continue,
            Ok(mascc_board::Streamed::Progress(c)) => {
                let revision = board.store().head(board.tenant()).unwrap_or(0) as i64;
                (R::Progress(pb::EventsProgress { cursor: c.to_string(), revision }), c.to_string())
            }
            Err(e) => {
                let _ = tx.blocking_send(Err(cv::status(&e)));
                return;
            }
        };
        if tx.capacity() <= 1 && !matches!(msg, R::Started(_)) {
            if matches!(msg, R::Progress(_)) {
                // A mark the subscriber has no room for is not sent; the next one says the same, later.
                continue;
            }
            let gap = pb::EventsGap { resume_from: sent.clone().unwrap_or_default(), reason: "the subscriber reads too slowly: resume from resume_from".into() };
            let _ = tx.blocking_send(Ok(pb::EventsResponse { response: Some(R::Gap(gap)) }));
            return;
        }
        if tx.blocking_send(Ok(pb::EventsResponse { response: Some(msg) })).is_err() {
            return;
        }
        last = std::time::Instant::now();
        sent = Some(at);
    }
}
