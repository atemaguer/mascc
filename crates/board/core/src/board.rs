//! Opening a board on a kernel store.

use crate::access::Caller;
use crate::cursor::{tag_of, Cursor};
use crate::error::{BoardError, Code, Result};
use crate::model::{Actor, Tier};
use crate::store::Header;
use mascc_identity::{OrgId, Principal, ProjectId, Verbs};
use mascc_kernel::memory::MemoryStore;
use mascc_kernel::migrate::Component;
use mascc_kernel::sqlite::SqliteStore;
use mascc_kernel::{Store, StoreConfig};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

/// The name of a board when none is given (§2.1).
pub const MAIN: &str = "main";

/// The longest project, board or profile name, in bytes (§2.1).
pub const MAX_NAME: usize = 64;

/// Check a project, board or profile name (§2.1): a channel segment (`[a-z0-9][a-z0-9._-]*`) of at most 64 bytes;
/// `invalid` reason `options` otherwise. `what` names it in the message.
pub fn check_name(what: &str, name: &str) -> Result<()> {
    if name.len() <= MAX_NAME && crate::channel::segment_ok(name) {
        return Ok(());
    }
    Err(BoardError::invalid("options", format!("{what} name {name:?}: [a-z0-9][a-z0-9._-]*, at most {MAX_NAME} bytes (spec/board.md §2.1)")))
}

/// Which board: an organisation (the tenant), a project, a board (§2.1).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BoardAddress {
    pub org: OrgId,
    pub project: ProjectId,
    pub board: String,
}

impl BoardAddress {
    /// The one implicit organisation and project of local use, and the board `main`.
    pub fn local() -> BoardAddress {
        let t = mascc_identity::Project::local();
        BoardAddress { org: t.org, project: t.project, board: MAIN.to_string() }
    }

    /// An address, its names checked: the organisation by identity's rules, the project and the board as
    /// [`check_name`] says (`invalid` reason `options`).
    pub fn new(org: &str, project: &str, board: &str) -> Result<BoardAddress> {
        let org = OrgId::new(org).map_err(|e| BoardError::invalid("options", e.to_string()))?;
        check_name("project", project)?;
        check_name("board", board)?;
        let project = ProjectId::new(project).map_err(|e| BoardError::invalid("options", e.to_string()))?;
        Ok(BoardAddress { org, project, board: board.to_string() })
    }
}

impl std::fmt::Display for BoardAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.org, self.project, self.board)
    }
}

/// How a board is opened.
#[derive(Debug, Clone)]
pub struct BoardConfig {
    pub address: BoardAddress,
    /// The implicit grant to everyone on `*` (§9.3): every verb locally; none for a hosted board.
    pub implicit_grant: Verbs,
    /// Service principals whose items are at the `observed` tier (§3.2): an application reporting what it saw, sync adapters importing facts.
    pub observers: Vec<Principal>,
    /// The work layer's: leases, caps and plan limits of tasks and claims (§5, §6).
    pub tasks: crate::TaskSettings, // part-slot
    /// The inbox's limits: debounce, brakes, the digest's default budget, who is told of a brake (§7.5–§7.7).
    pub inbox: crate::inbox::InboxSettings,
}

impl Default for BoardConfig {
    fn default() -> BoardConfig {
        BoardConfig { address: BoardAddress::local(), implicit_grant: Verbs::ALL, observers: vec![], tasks: Default::default(), inbox: Default::default() } // part-slot
    }
}

impl BoardConfig {
    pub fn local() -> BoardConfig {
        BoardConfig::default()
    }

    /// A hosted board: nothing is allowed until a grant allows it.
    pub fn hosted(address: BoardAddress) -> BoardConfig {
        BoardConfig { address, implicit_grant: Verbs::NONE, observers: vec![], tasks: Default::default(), inbox: Default::default() } // part-slot
    }
}

/// A compiled schema and the revision it was registered at (§3.6, §2.12).
pub(crate) type Compiled = (u64, Arc<jsonschema::Validator>);

pub(crate) struct Inner {
    pub store: Arc<dyn Store>,
    pub tenant: mascc_kernel::Tenant,
    pub config: BoardConfig,
    /// `<project>|<board>`: the start of every key.
    pub scope: String,
    /// The kernel stream of the board's events.
    pub stream: String,
    pub tag: u64,
    pub source: String,
    /// Compiled schemas, with the revision each was registered at.
    pub validators: Mutex<HashMap<(String, u32), Compiled>>,
    pub pending: Mutex<BTreeMap<String, u64>>,
    pub streams_open: AtomicU64,
    /// The board is `main`, which always exists (§2.1). Whether another board exists is read from the store each
    /// time: a delete on any server of the store ends it (§2.12).
    pub is_main: bool,
}

/// A board, opened on a kernel store. Cheap to clone; every clone is the same board. Safe to share between threads:
/// writes are serialised by the store, reads and waits run in parallel.
#[derive(Clone)]
pub struct Board {
    pub(crate) inner: Arc<Inner>,
    /// The implicit grant this view of the board decides with (§9.3): its configuration's, unless
    /// [`Board::with_implicit_grant`] set another.
    pub(crate) implicit_grant: Verbs,
}

impl std::fmt::Debug for Board {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Board").field("address", &self.inner.config.address).field("backend", &self.inner.store.backend()).finish()
    }
}

/// The board's component in the kernel's per-component migrations. Its data is in the kernel's own tables, so its
/// one version has no step; later versions rewrite data if they must.
fn sqlite_component() -> Component<rusqlite::Connection> {
    Component::new("board").migration("board core (records and one stream per board)", |_| Ok(()))
}

fn memory_component() -> Component<MemoryStore> {
    Component::new("board").migration("board core (records and one stream per board)", |_| Ok(()))
}

#[cfg(feature = "postgres")]
fn postgres_component() -> Component<mascc_kernel::postgres::PgMigration> {
    Component::new("board").migration("board core (records and one stream per board)", |_| Ok(()))
}

impl Board {
    /// Open a board on a store. The store may hold other boards, projects and organisations.
    pub fn open(store: Arc<dyn Store>, config: BoardConfig) -> Result<Board> {
        let a = &config.address;
        check_name("project", a.project.as_str())?;
        check_name("board", &a.board)?;
        let tenant = mascc_kernel::Tenant::new(a.org.as_str())?;
        let scope = format!("{}|{}", a.project, a.board);
        let is_main = a.board == MAIN;
        let implicit_grant = config.implicit_grant;
        let inner = Inner {
            store,
            tenant,
            stream: format!("board:{scope}"),
            scope,
            tag: tag_of(&a.to_string()),
            source: format!("mascc://{}/{}/{}", a.org, a.project, a.board),
            config,
            validators: Mutex::new(HashMap::new()),
            pending: Mutex::new(BTreeMap::new()),
            streams_open: AtomicU64::new(0),
            is_main,
        };
        Ok(Board { inner: Arc::new(inner), implicit_grant })
    }

    /// Open (create) the SQLite store at `path` and a board on it: the local, zero-setup board.
    pub fn open_sqlite(path: &Path, config: BoardConfig) -> Result<Board> {
        Board::open_sqlite_with(path, config, StoreConfig::default())
    }

    pub fn open_sqlite_with(path: &Path, config: BoardConfig, store: StoreConfig) -> Result<Board> {
        let s = SqliteStore::open(path, store)?;
        s.migrate(&sqlite_component())?;
        Board::open(Arc::new(s), config)
    }

    /// Open the Postgres store at `url` (feature `postgres`; `postgres://user:password@host/database`, with
    /// `?schema=<name>` for a schema of its own) and a board on it: a board shared by a team. Several processes may
    /// open one database; they share its revisions and wake each other's waits.
    #[cfg(feature = "postgres")]
    pub fn open_postgres(url: &str, config: BoardConfig, store: StoreConfig) -> Result<Board> {
        Board::open(Board::postgres_store(url, store, Default::default())?, config)
    }

    /// The Postgres store at `url`, the board's component migrated: for several boards (projects, organisations) on
    /// one store, each opened with [`Board::open`].
    #[cfg(feature = "postgres")]
    pub fn postgres_store(url: &str, store: StoreConfig, options: mascc_kernel::postgres::PostgresOptions) -> Result<Arc<dyn Store>> {
        let s = mascc_kernel::postgres::PostgresStore::open_with(url, store, options)?;
        s.migrate(&postgres_component())?;
        Ok(Arc::new(s))
    }

    /// A board on a new in-memory store.
    pub fn open_memory(config: BoardConfig, store: StoreConfig) -> Result<Board> {
        let s = MemoryStore::new(store);
        s.migrate(&memory_component())?;
        Board::open(Arc::new(s), config)
    }

    /// The same board (its store, caches, meters and reaper shared) deciding with another implicit grant to everyone
    /// on `*` (§9.3): for a server whose listeners differ, the Unix socket a local board's (every verb), TCP a hosted
    /// one's (none). Stored grants are the board's, whichever view writes or reads them.
    pub fn with_implicit_grant(&self, verbs: Verbs) -> Board {
        Board { inner: self.inner.clone(), implicit_grant: verbs }
    }

    /// The implicit grant to everyone on `*` this view decides with (§9.3).
    pub fn implicit_grant(&self) -> Verbs {
        self.implicit_grant
    }

    pub fn address(&self) -> &BoardAddress {
        &self.inner.config.address
    }

    /// The store the board is on.
    pub fn store(&self) -> &Arc<dyn Store> {
        &self.inner.store
    }

    /// The kernel tenant the board's rows are in (its organisation).
    pub fn tenant(&self) -> &mascc_kernel::Tenant {
        &self.inner.tenant
    }

    /// The events' `source` (§8.2): `mascc://<organisation>/<project>/<board>`.
    pub fn source(&self) -> &str {
        &self.inner.source
    }

    pub(crate) fn scope(&self) -> &str {
        &self.inner.scope
    }

    /// Whether the board exists (§2.1): it is `main`, it has events since it was last deleted (§2.12), or it was made
    /// by an `Open` since (on any server of its store).
    pub fn exists(&self) -> Result<bool> {
        if self.inner.is_main {
            return Ok(true);
        }
        let (exists, _) = self.snapshot(|rd| self.exists_in(rd))?;
        Ok(exists)
    }

    pub(crate) fn exists_in(&self, rd: &mut dyn crate::store::Rd) -> Result<bool> {
        if self.inner.is_main || rd.get_raw(crate::store::MADE, self.scope())?.is_some() {
            return Ok(true);
        }
        Ok(rd.log_head(&self.inner.stream)?.1 > crate::delete::gone_seq(self, rd)?)
    }

    /// Make the board (§2.1) without asking who may: a marker in the store, so that every server of the store knows
    /// it, written by an amend (no revision, no event). For a server that checked the caller itself.
    pub fn make(&self) -> Result<()> {
        if self.inner.is_main {
            return Ok(());
        }
        let now = self.inner.store.now_ms();
        self.inner.store.amend(&self.inner.tenant, crate::store::MADE, self.scope(), &mut |old| Ok(if old.is_some() { None } else { Some(now.to_string().into_bytes()) }))?;
        Ok(())
    }

    /// Who the caller is here, the tier it writes at, and the board's current cursor (what `Open` answers, §10.3).
    ///
    /// A board other than `main` that does not exist yet (no events, and not made by an earlier `Open`) is made by
    /// this call if the caller has `manage` on the project's `main` board as a whole: a marker in the store, which
    /// takes no revision and appends no event. Without `manage` it fails with `not-found` reason `board` (§2.1).
    pub fn whoami(&self, caller: &Caller) -> Result<(Actor, Tier, Header)> {
        crate::access::check_profile(caller)?;
        let ((exists, make), snap) = self.snapshot(|rd| {
            if self.exists_in(rd)? {
                return Ok((true, false));
            }
            let main = self.grants_of(rd, &format!("{}|{MAIN}", self.inner.config.address.project))?;
            let may = self.check_with(&main, caller, None, mascc_identity::Verb::Manage).is_ok();
            Ok((may, may))
        })?;
        if !exists {
            return Err(self.fail(BoardError::not_found(
                "board",
                format!("no board {:?} in project {}: a caller with manage makes one by opening it", self.inner.config.address.board, self.inner.config.address.project),
            )));
        }
        if make {
            self.make().map_err(|e| self.fail(e))?;
        }
        self.inner.count_read();
        Ok((caller.actor(), self.tier_of(caller), Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: false }))
    }

    /// Compact the log up to `cursor` (a cursor or an item id of this board): the events before it are dropped, as a
    /// hosted board's retention would (§8.3), and it becomes the oldest cursor. Items and records stay. The store's
    /// log is per tenant, so this compacts the other boards of the store up to the same revision. For the server's
    /// test control (§10.2) and retention; it checks no grant.
    pub fn compact_to(&self, cursor: &str) -> Result<Cursor> {
        let (c, _) = self.snapshot(|rd| self.resolve_cursor(rd, cursor))?;
        let oldest = self.inner.store.compact(&self.inner.tenant, c.revision).map_err(|e| self.kernel_err(e))?;
        Ok(Cursor::new(self.inner.tag, oldest, 1))
    }

    /// A kernel error as a board error, with the oldest cursor of a compacted log.
    pub(crate) fn kernel_err(&self, e: mascc_kernel::Error) -> BoardError {
        if let mascc_kernel::Error::Compacted { oldest, .. } = &e {
            let c = Cursor::new(self.inner.tag, *oldest, 1);
            return BoardError::new(Code::Compacted, None, format!("the cursor is behind the log's retention; continue from {c} after a snapshot"))
                .with(|d| d.oldest_cursor = Some(c.to_string()));
        }
        e.into()
    }
}
