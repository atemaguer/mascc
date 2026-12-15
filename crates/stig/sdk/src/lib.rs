//! stig tracks shared files in Git workspaces. For messages and tasks, see the separate `mascc-board` crate.
//! An application opens a repository, begins one transaction per workspace,
//! reports what its agents read, write and search, and gets invalidations, findings and landings back as data. The
//! hooks and the CLI commands `check`, `prepare`, `abort` and `land` work on the same store with the same code.
//!
//! ```no_run
//! use mascc_stig_sdk::{open, BeginOptions, OpenOptions, ReadObservation};
//!
//! let m = open("/path/to/repo", OpenOptions::default())?;
//! let txn = m.begin(BeginOptions::new("/path/to/repo-wt-a").agent("writer"))?;
//! txn.observe(ReadObservation::new("sales.csv"))?;
//! let text = m.format(&txn.invalidations()?);
//! # Ok::<(), mascc_stig_sdk::Error>(())
//! ```
//!
//! The calls are synchronous. [`Mascc`] and [`Transaction`] are `Send + Sync`: a harness may call them from several
//! threads (the store serializes them). Where the work is done is a [`Backend`]: [`open`] works on the store in this
//! process ([`local::Local`]); [`Mascc::with_backend`] takes another (a client of `mascc serve`).

pub mod backend;
pub mod client;
pub mod error;
pub mod events;
pub mod local;
pub mod types;
mod work_state;
pub use work_state::*;
pub mod wire;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

pub use backend::{Backend, ObserveOutcome, TxnHandle};
pub use error::{Error, ErrorCode, MasccError, PolicyError, Result};
pub use events::{EventStream, EventsOptions, EVENT_KINDS};
pub use types::*;

/// Open mascc for the git repository that contains `repo_dir`: its store (enabling mascc there unless
/// `create: false`), its policy (the policy files, with `policy` on top) and the parsers. Close it with
/// [`Mascc::close`] (dropping it closes it too).
///
/// Errors: `not-a-repository`; `not-enabled` (with `create: false`); [`PolicyError`] (an invalid `policy` object).
///
/// With a coordinator on another machine (`server`, or `$MASCC_SERVER`), the calls go to it ([`client::connect`]).
pub fn open(repo_dir: impl AsRef<Path>, o: OpenOptions) -> Result<Mascc> {
    if o.remote_server().is_some() || mascc_stig_git::clone::joined::joined_at(repo_dir.as_ref()).is_some() {
        return client::connect(repo_dir, o);
    }
    let poll_ms = o.poll_ms;
    let local = local::Local::open(repo_dir.as_ref(), &o)?;
    Ok(Mascc::with_backend(Arc::new(local), poll_ms))
}

type InvalidateFn = dyn Fn(&Warning, &Transaction) + Send + Sync;
type ErrorFn = dyn Fn(&Error) + Send + Sync;

/// A listener added with [`Mascc::on_invalidate`] or [`Mascc::on_error`], for [`Mascc::off`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ListenerId(u64);

/// What a Mascc and its transactions share.
struct Core {
    backend: Arc<dyn Backend>,
    closed: AtomicBool,
    next_id: AtomicU64,
    invalidate: Mutex<Vec<(u64, Arc<InvalidateFn>)>>,
    error: Mutex<Vec<(u64, Arc<ErrorFn>)>>,
    /// The event-stream listeners (`on`): set to stop one.
    streams: Mutex<Vec<(u64, Arc<AtomicBool>)>>,
    /// Wakes the polling thread: set after an observation (look soon), or to stop it.
    wake: Mutex<Wake>,
    wake_cv: Condvar,
}

#[derive(Default)]
struct Wake {
    kicked: bool,
    stop: bool,
}

impl Core {
    fn live(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            Err(Error::closed())
        } else {
            Ok(())
        }
    }

    /// An error in background work (polling, an automatic sync): to the error listeners; false when there are none.
    fn report(&self, e: &Error) -> bool {
        let fs: Vec<Arc<ErrorFn>> = self.error.lock().unwrap().iter().map(|(_, f)| f.clone()).collect();
        for f in &fs {
            f(e);
        }
        !fs.is_empty()
    }

    fn kick(&self) {
        if self.invalidate.lock().unwrap().is_empty() {
            return;
        }
        self.wake.lock().unwrap().kicked = true;
        self.wake_cv.notify_all();
    }
}

struct Poller {
    handle: JoinHandle<()>,
    thread: ThreadId,
}

/// mascc for one repository (spec/sdk.md `Mascc`).
pub struct Mascc {
    core: Arc<Core>,
    /// The transactions begun here: polling looks for their invalidations.
    txns: Arc<Mutex<Vec<Transaction>>>,
    poll_ms: u64,
    poller: Mutex<Option<Poller>>,
}

impl Mascc {
    /// A Mascc over any backend (a client of `mascc serve`, a test double). `poll_ms`: how often `on_invalidate`
    /// looks for new invalidations.
    pub fn with_backend(backend: Arc<dyn Backend>, poll_ms: u64) -> Mascc {
        Mascc {
            core: Arc::new(Core {
                backend,
                closed: AtomicBool::new(false),
                next_id: AtomicU64::new(1),
                invalidate: Mutex::new(Vec::new()),
                error: Mutex::new(Vec::new()),
                streams: Mutex::new(Vec::new()),
                wake: Mutex::new(Wake::default()),
                wake_cv: Condvar::new(),
            }),
            txns: Arc::new(Mutex::new(Vec::new())),
            poll_ms: poll_ms.max(1),
            poller: Mutex::new(None),
        }
    }

    /// The workspaces of the repository: [`Workspaces::register`] one a harness made itself, [`Workspaces::list`] them.
    pub fn workspaces(&self) -> Workspaces<'_> {
        Workspaces { m: self }
    }

    /// Start, or continue, the transaction of one workspace (a [`Workspace`], its id, or a path inside a `git-worktree`
    /// workspace). Writes nothing to the store until the first observation, but the workspace's own row.
    ///
    /// Errors: `closed`; `not-a-workspace` (for a path, the workspace list is read again once before this error).
    pub fn begin(&self, o: BeginOptions) -> Result<Transaction> {
        self.core.live()?;
        let handle = self.core.backend.begin(&o)?;
        let t = Transaction { inner: Arc::new(TxnInner { core: self.core.clone(), handle }) };
        self.txns.lock().unwrap().push(t.clone());
        Ok(t)
    }

    /// Push instead of poll: `f` is called with each new invalidation of a transaction begun here, which then counts as
    /// delivered. While at least one listener exists, a thread polls every `poll_ms`, and soon after each `observe()`.
    /// `f` runs on that thread; it may call the SDK.
    pub fn on_invalidate(&self, f: impl Fn(&Warning, &Transaction) + Send + Sync + 'static) -> ListenerId {
        let id = self.core.next_id.fetch_add(1, Ordering::Relaxed);
        self.core.invalidate.lock().unwrap().push((id, Arc::new(f)));
        if !self.core.closed.load(Ordering::SeqCst) {
            self.start_polling();
        }
        ListenerId(id)
    }

    /// Errors from background work (polling, an automatic sync in `observe`). Without an error listener, `observe`
    /// returns its automatic sync's error, and the polling thread writes its errors to stderr.
    pub fn on_error(&self, f: impl Fn(&Error) + Send + Sync + 'static) -> ListenerId {
        let id = self.core.next_id.fetch_add(1, Ordering::Relaxed);
        self.core.error.lock().unwrap().push((id, Arc::new(f)));
        ListenerId(id)
    }

    /// Remove a listener (false: it was not there). With no invalidate listener left, polling stops.
    pub fn off(&self, id: ListenerId) -> bool {
        let mut found = false;
        {
            let mut l = self.core.invalidate.lock().unwrap();
            let n = l.len();
            l.retain(|(i, _)| *i != id.0);
            found |= l.len() != n;
            if found && l.is_empty() {
                drop(l);
                self.stop_polling();
            }
        }
        {
            let mut s = self.core.streams.lock().unwrap();
            if let Some(p) = s.iter().position(|(i, _)| *i == id.0) {
                s.remove(p).1.store(true, Ordering::SeqCst);
                found = true;
            }
        }
        let mut e = self.core.error.lock().unwrap();
        let n = e.len();
        e.retain(|(i, _)| *i != id.0);
        found || e.len() != n
    }

    /// The store's revision (store.md §5.1): every store transaction that records events advances it. Orders events
    /// whatever the clocks say. Errors: `closed`.
    pub fn revision(&self) -> Result<i64> {
        self.core.live()?;
        self.core.backend.revision()
    }

    /// The repository's event stream (spec/grpc.md "Events", spec/sdk.md `events`): work begun and ended, what it read
    /// and wrote, syncs, warnings, readiness, landings and their outcome, in revision order, as their JSON form (the
    /// one `mascc events --json` prints). From `o.since` (replayed from the store, then live), else from now.
    /// [`EventStream::revision`] is where to resume. Errors: `closed`; an unknown kind or attention (`invalid`, as an
    /// internal error); `unsupported` for a backend without a stream.
    pub fn events(&self, o: &EventsOptions) -> Result<EventStream> {
        self.core.live()?;
        self.core.backend.events(o)
    }

    /// Read the repository's policy files now (spec/sdk.md `reloadPolicy`): what changed since mascc last looked, and
    /// what of it applies at once and what to new work only. Each call reads the files anyway and `mascc serve` looks
    /// at each tick; this is for an answer now (a UI that just wrote the local policy). A change is recorded once, as
    /// a `policy` event. Errors: `closed`, `policy` (a file doesn't load).
    pub fn reload_policy(&self) -> Result<PolicyReload> {
        self.core.live()?;
        self.core.backend.reload_policy()
    }

    /// Where works stand against their target (spec/sdk.md `state`): behind (how many commits, by whom,
    /// their landing sentences), ahead (committed, and uncommitted when observed), fits (would syncing the target in be
    /// clean, or the units that would not fit; nothing changes), the landing, who lands, as of when; one JSON object
    /// per work (`o.work`, else every open work). Errors: `closed`; `invalid` (as an internal error: a bad level, no
    /// such work).
    pub fn state(&self, o: &StateOptions) -> Result<Vec<serde_json::Value>> {
        self.core.live()?;
        self.core.backend.state(o)
    }

    /// Typed view of [Self::state]. Unknown fields and future status names survive decoding.
    pub fn typed_state(&self, o: &StateOptions) -> Result<Vec<WorkState>> {
        self.state(o)?.into_iter().map(|v| serde_json::from_value(v).map_err(Into::into)).collect()
    }

    /// `f` is called with each new event of the stream kind `kind` (`state`, `landed`, …; spec/grpc.md "Events"), of
    /// every work, from now on, on a thread of its own, until [`Mascc::off`] or `close()`. Errors: `closed`; an
    /// unknown kind (`invalid`, as an internal error); the backend's, subscribing.
    pub fn on(&self, kind: &str, f: impl Fn(&serde_json::Value) + Send + Sync + 'static) -> Result<ListenerId> {
        self.core.live()?;
        let mut stream = self.events(&EventsOptions::default().kinds([kind]))?;
        let id = self.core.next_id.fetch_add(1, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        self.core.streams.lock().unwrap().push((id, stop.clone()));
        let core = self.core.clone();
        std::thread::Builder::new()
            .name(format!("mascc-sdk-on-{kind}"))
            .spawn(move || {
                while !stop.load(Ordering::SeqCst) && !core.closed.load(Ordering::SeqCst) {
                    match stream.next_timeout(Duration::from_millis(100)) {
                        Some(Ok(e)) if e.get("kind").and_then(serde_json::Value::as_str) == Some("gap") => {}
                        Some(Ok(e)) => f(&e),
                        Some(Err(e)) => {
                            if !core.report(&e) {
                                eprintln!("mascc: the event stream failed: {e}");
                            }
                            return;
                        }
                        None => {}
                    }
                }
                stream.close();
            })
            .map_err(|e| Error::Internal(format!("start the event listener: {e}")))?;
        Ok(ListenerId(id))
    }

    /// The text block the hooks put in the agent's context; empty for no warnings. Starts with `[mascc]`; uses `more`.
    pub fn format(&self, warnings: &Warnings) -> String {
        format_warnings(warnings)
    }

    /// Stop polling, remove the listeners, close the store. Safe to call twice. After it, every call fails with
    /// `closed`.
    pub fn close(&self) -> Result<()> {
        if self.core.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.stop_polling();
        self.core.invalidate.lock().unwrap().clear();
        self.core.error.lock().unwrap().clear();
        for (_, stop) in self.core.streams.lock().unwrap().drain(..) {
            stop.store(true, Ordering::SeqCst);
        }
        self.txns.lock().unwrap().clear();
        self.core.backend.close()
    }

    fn start_polling(&self) {
        let mut p = self.poller.lock().unwrap();
        if p.as_ref().is_some_and(|p| !p.handle.is_finished()) {
            return;
        }
        if let Some(old) = p.take() {
            let _ = old.handle.join();
        }
        self.core.wake.lock().unwrap().stop = false;
        let core = self.core.clone();
        let txns = self.txns.clone();
        let every = Duration::from_millis(self.poll_ms);
        let handle = std::thread::Builder::new()
            .name("mascc-sdk-poll".into())
            .spawn(move || poll_loop(&core, &txns, every))
            .expect("start the mascc polling thread");
        let thread = handle.thread().id();
        *p = Some(Poller { handle, thread });
    }

    fn stop_polling(&self) {
        let Some(p) = self.poller.lock().unwrap().take() else { return };
        self.core.wake.lock().unwrap().stop = true;
        self.core.wake_cv.notify_all();
        // From a listener (on the polling thread itself): it stops after this round.
        if std::thread::current().id() != p.thread {
            let _ = p.handle.join();
        }
    }
}

impl std::fmt::Debug for Mascc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mascc").field("closed", &self.core.closed.load(Ordering::SeqCst)).field("poll_ms", &self.poll_ms).finish()
    }
}

impl Drop for Mascc {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn poll_loop(core: &Core, txns: &Mutex<Vec<Transaction>>, every: Duration) {
    loop {
        {
            let mut w = core.wake.lock().unwrap();
            if !w.stop && !w.kicked {
                w = core.wake_cv.wait_timeout(w, every).unwrap().0;
            }
            if w.stop || core.closed.load(Ordering::SeqCst) {
                return;
            }
            w.kicked = false;
        }
        let list: Vec<Transaction> = txns.lock().unwrap().clone();
        for t in list {
            if core.closed.load(Ordering::SeqCst) || core.wake.lock().unwrap().stop {
                return;
            }
            match core.backend.invalidations(&t.inner.handle, &InvalidationsOptions::default()) {
                Ok(ws) => {
                    let fs: Vec<Arc<InvalidateFn>> = core.invalidate.lock().unwrap().iter().map(|(_, f)| f.clone()).collect();
                    for w in &ws.warnings {
                        for f in &fs {
                            f(w, &t);
                        }
                    }
                }
                Err(e) => {
                    if !core.report(&e) {
                        eprintln!("mascc: looking for invalidations failed: {e}");
                    }
                    break;
                }
            }
        }
    }
}

/// The block of text the hooks put in the agent's context (src/sdk.ts Mascc.format); empty for no warnings.
pub fn format_warnings(warnings: &Warnings) -> String {
    if warnings.is_empty() && warnings.held.is_none() {
        return String::new();
    }
    let extra: Vec<(Vec<String>, Vec<String>)> = warnings
        .iter()
        .map(|w| serde_json::to_value(w).ok().and_then(|v| mascc_stig_live::txn::Warning::from_json(&v)).map(|w| w.extra_lines()).unwrap_or_default())
        .collect();
    let notices: Vec<mascc_stig_live::live::Notice> =
        warnings.iter().zip(extra).map(|(w, (head, extra))| mascc_stig_live::live::Notice { severity: &w.severity, message: &w.text, kind: Some(&w.kind), head, extra }).collect();
    let text = mascc_stig_live::live::format_with(&notices, warnings.more, warnings.held.as_deref());
    if warnings.no_commands {
        mascc_stig_live::harness::without_commands(&text)
    } else {
        text
    }
}

struct TxnInner {
    core: Arc<Core>,
    handle: TxnHandle,
}

/// The workspaces of an open repository (spec/sdk.md `workspaces`).
pub struct Workspaces<'a> {
    m: &'a Mascc,
}

impl Workspaces<'_> {
    /// Tell mascc about a workspace a harness made itself, by its kind and where it is (`git-worktree`: a directory
    /// inside the worktree), and get it with its id. Errors: `unsupported` (a kind this version can't register: every
    /// kind but `git-worktree`), `not-a-workspace`.
    pub fn register(&self, kind: &str, locator: &str) -> Result<Workspace> {
        self.register_for(kind, locator, None)
    }

    /// [`Workspaces::register`], for an owner (an agent session's id).
    pub fn register_for(&self, kind: &str, locator: &str, owner: Option<&str>) -> Result<Workspace> {
        self.m.core.live()?;
        self.m.core.backend.register_workspace(kind, locator, owner)
    }

    /// The workspaces mascc knows, by id.
    pub fn list(&self) -> Result<Vec<Workspace>> {
        self.m.core.live()?;
        self.m.core.backend.list_workspaces(None)
    }
}

/// One workspace's transaction (spec/sdk.md `Transaction`): what its agent reads, writes and searches, until it is
/// committed (lands) or aborted. A cheap handle: clones are the same transaction (`==` compares identity).
#[derive(Clone)]
pub struct Transaction {
    inner: Arc<TxnInner>,
}

impl PartialEq for Transaction {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for Transaction {}

impl std::fmt::Debug for Transaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction").field("workspace", &self.inner.handle.workspace_id).field("session", &self.inner.handle.session).finish()
    }
}

impl Transaction {
    fn live(&self) -> Result<&dyn Backend> {
        self.inner.core.live()?;
        Ok(&*self.inner.core.backend)
    }

    fn h(&self) -> &TxnHandle {
        &self.inner.handle
    }

    /// The id of the transaction's workspace.
    pub fn workspace_id(&self) -> &str {
        &self.inner.handle.workspace_id
    }

    pub fn session(&self) -> &str {
        &self.inner.handle.session
    }

    pub fn agent(&self) -> Option<&str> {
        self.inner.handle.agent.as_deref()
    }

    pub fn task(&self) -> Option<&str> {
        self.inner.handle.task.as_deref()
    }

    /// The lease of the workspace's open transaction; None when none is open. `observe`, `read`, `sync` and
    /// `invalidations` renew it. When it expires, the write locks and task reservation are released and it is
    /// `expired`, not aborted: `commit()` still lands it, and the next call makes it active again.
    pub fn lease(&self) -> Result<Option<Lease>> {
        self.live()?.lease(self.h())
    }

    /// Record one thing the agent did, as one tool call in the store; warnings for other transactions are queued at
    /// once. Then, under `automation.sync: auto`, it may merge the target into the workspace (as `sync()`, within a 3 s
    /// budget); that sync's errors go to the `on_error` listeners (else they are returned).
    ///
    /// Errors: `closed`; [`PolicyError`].
    pub fn observe(&self, o: impl Into<Observation>) -> Result<()> {
        let out = self.live()?.observe(self.h(), &o.into())?;
        self.inner.core.kick();
        match out.sync_error {
            Some(e) if !self.inner.core.report(&e) => Err(e),
            _ => Ok(()),
        }
    }

    /// What other transactions changed that this one read or calls, most severe first, at most
    /// `warn.max_per_delivery`; marks them delivered (each is returned once).
    ///
    /// Errors: `closed`; [`PolicyError`].
    pub fn invalidations(&self) -> Result<Warnings> {
        self.live()?.invalidations(self.h(), &InvalidationsOptions::default())
    }

    /// [`Transaction::invalidations`] with a filter (by path glob, name and kind; the coordinator keeps the others
    /// queued) and the warnings held at the `digest` or `silent` delivery level (the policy's `signals.delivery`).
    ///
    /// Errors: `closed`; [`PolicyError`].
    pub fn invalidations_with(&self, o: &InvalidationsOptions) -> Result<Warnings> {
        self.live()?.invalidations(self.h(), o)
    }

    /// Other transactions' uncommitted changes for a file (workspace-relative path) or a symbol, before they land. Recorded
    /// as a dirty read: code this transaction writes later that uses a symbol read this way makes it depend on that
    /// transaction (it lands after it, and is warned if that one changes the symbol again or aborts).
    ///
    /// Errors: `unsupported` (an isolation other than `read-uncommitted`); `uncommitted-off`; `closed`.
    pub fn read(&self, target: &str, o: &ReadOptions) -> Result<UncommittedRead> {
        self.live()?.read(self.h(), target, o)
    }

    /// Merge the target into the workspace now, if it is safe. A failure is a `Skipped` result, not an error.
    ///
    /// Errors: `closed`; [`PolicyError`].
    pub fn sync(&self) -> Result<SyncResult> {
        self.live()?.sync(self.h())
    }

    /// Would it land? The findings `mascc check` shows for this workspace's open transactions, under the landing policy.
    ///
    /// Errors: `no-target`; `closed`; [`PolicyError`].
    pub fn validate(&self, o: &ValidateOptions) -> Result<Vec<Finding>> {
        self.live()?.validate(self.h(), o)
    }

    /// Validate and land the transaction, as `mascc land` does. A rejection is a result, not an error.
    ///
    /// Errors: `no-target`; `no-transaction`; `closed`; [`PolicyError`].
    pub fn commit(&self, o: &LandOptions) -> Result<LandResult> {
        self.live()?.commit(self.h(), o)
    }

    /// Two-phase commit's prepare, as `mascc prepare`: validate the newest open transaction; if no finding blocks,
    /// record it as prepared against the target commit it was validated against. It stays open either way.
    ///
    /// Errors: `no-transaction`; `no-target`; `closed`; [`PolicyError`].
    pub fn prepare(&self, o: &PrepareOptions) -> Result<PrepareResult> {
        self.live()?.prepare(self.h(), o)
    }

    /// Abort the newest open transaction, as `mascc abort`: write locks released, its task's reservation too unless
    /// `redo`, and the transactions that read its unlanded changes are warned.
    ///
    /// Errors: `no-transaction`; `closed`.
    pub fn abort(&self, o: &AbortOptions) -> Result<AbortResult> {
        self.live()?.abort(self.h(), o)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn handles_are_send_and_sync() {
        assert_send_sync::<Mascc>();
        assert_send_sync::<Transaction>();
    }

    #[test]
    fn error_codes_are_the_contract_strings() {
        let all: Vec<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
        assert_eq!(all, ["not-a-repository", "not-enabled", "not-a-workspace", "no-target", "no-transaction", "closed", "uncommitted-off", "unsupported", "workspace-broken"]);
        for c in ErrorCode::ALL {
            assert_eq!(ErrorCode::parse(c.as_str()), Some(c));
        }
    }

    #[test]
    fn observations_have_the_typescript_json_shape() {
        let created = Observation::Write(WriteObservation { path: "a.py".into(), created: true, after: Some("x\n".into()), ..Default::default() });
        let v = serde_json::to_value(&created).unwrap();
        assert_eq!(v, serde_json::json!({ "kind": "write", "path": "a.py", "before": null, "after": "x\n" }));
        assert_eq!(serde_json::from_value::<Observation>(v).unwrap(), created);
        let disk: Observation = serde_json::from_value(serde_json::json!({ "kind": "write", "path": "a.py", "after": null })).unwrap();
        assert!(matches!(&disk, Observation::Write(w) if w.deleted && !w.created && w.before.is_none()));
        let read: Observation = serde_json::from_value(serde_json::json!({ "kind": "read", "path": "a.py", "lines": [1, 3] })).unwrap();
        assert_eq!(read, Observation::Read(ReadObservation { path: "a.py".into(), lines: Some((1, 3)), ..Default::default() }));
    }

    /// A backend whose observations record, then fail their automatic sync.
    struct FailingSync;

    impl Backend for FailingSync {
        fn begin(&self, o: &BeginOptions) -> Result<TxnHandle> {
            Ok(TxnHandle::new(format!("{:?}", o.workspace), "s".into(), None, None))
        }
        fn observe(&self, _: &TxnHandle, _: &Observation) -> Result<ObserveOutcome> {
            Ok(ObserveOutcome { sync: None, sync_error: Some(Error::Internal("merge failed".into())) })
        }
        fn invalidations(&self, _: &TxnHandle, _: &InvalidationsOptions) -> Result<Warnings> {
            Ok(Warnings::default())
        }
        fn read(&self, _: &TxnHandle, _: &str, _: &ReadOptions) -> Result<UncommittedRead> {
            unimplemented!()
        }
        fn sync(&self, _: &TxnHandle) -> Result<SyncResult> {
            unimplemented!()
        }
        fn validate(&self, _: &TxnHandle, _: &ValidateOptions) -> Result<Vec<Finding>> {
            unimplemented!()
        }
        fn commit(&self, _: &TxnHandle, _: &LandOptions) -> Result<LandResult> {
            unimplemented!()
        }
        fn prepare(&self, _: &TxnHandle, _: &PrepareOptions) -> Result<PrepareResult> {
            unimplemented!()
        }
        fn abort(&self, _: &TxnHandle, _: &AbortOptions) -> Result<AbortResult> {
            unimplemented!()
        }
        fn lease(&self, _: &TxnHandle) -> Result<Option<Lease>> {
            Ok(None)
        }
        fn revision(&self) -> Result<i64> {
            Ok(7)
        }
        fn register_workspace(&self, _: &str, _: &str, _: Option<&str>) -> Result<Workspace> {
            unimplemented!()
        }
        fn list_workspaces(&self, _: Option<&str>) -> Result<Vec<Workspace>> {
            Ok(vec![])
        }
        fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_automatic_sync_error_goes_to_the_error_listeners_else_observe_returns_it() {
        let m = Mascc::with_backend(Arc::new(FailingSync), 50);
        let t = m.begin(BeginOptions::new("/w")).unwrap();
        assert_eq!(t.observe(ReadObservation::new("a.py")), Err(Error::Internal("merge failed".into())));
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let id = m.on_error(move |e| s.lock().unwrap().push(e.to_string()));
        assert_eq!(t.observe(ReadObservation::new("a.py")), Ok(()));
        assert_eq!(*seen.lock().unwrap(), ["merge failed"]);
        assert!(m.off(id));
        assert!(t.observe(ReadObservation::new("a.py")).is_err());
        assert_eq!(m.revision(), Ok(7));
        drop(m);
        assert_eq!(t.lease().unwrap_err().code(), Some(ErrorCode::Closed), "dropping the Mascc closes it");
    }

    #[test]
    fn format_of_nothing_is_empty() {
        assert_eq!(format_warnings(&Warnings::default()), "");
    }
}
