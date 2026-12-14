//! `mascc sync --once` and the sync daemon (spec/distributed.md §5 "The sync"): one exchange of this host's log with
//! the other hosts' through refs under `refs/mascc/` of the shared remote.
//!
//! An exchange, under the store's exclusive sync lock (a second caller gets [`SyncError::Busy`], exit 75):
//! 1. **fetch** the remote's `refs/mascc/hosts/*` and `refs/mascc/wip/*` into the store's own object database
//!    (`<store>/objects.git`, bare: never the repository's), by the transport: `git` (the remote's URL, git's
//!    credentials), `command` (the host's program, once per fetch and once per push), or the host's own refs
//!    (`--refs-in`, `--refs-out`);
//! 2. **apply** each other host's new log batches, in its order (crate::log::apply: each entry in its own store
//!    transaction, so a hook waits behind one entry at most), which queues the warnings for this host's sessions;
//! 3. **push** in one push: this host's new log batch (a commit on `refs/mascc/hosts/<host>/log`, its parent the last
//!    batch the remote has; an empty batch is the heartbeat, at most once per `sync.idle_interval` when nothing is new)
//!    and the work-in-progress commits of its open attached works (`refs/mascc/wip/<workspace id>`, each a commit on the
//!    one before, so every update is a create or a fast-forward; deleted at the work's end). No push is forced.
//!
//! The objects database's refs are the remote's as last seen: a fetch, a push that succeeded, or the host's
//! acknowledgement of a `--refs-out` (`--ack`, or a later `--refs-in` that shows the new values) move them. An export
//! always builds on them, so an export that was never pushed is built again, bigger, by the next one.

use crate::context::RepoContext;
use crate::log::Applied;
use mascc_stig_git::clone::background::Flock;
use mascc_stig_git::git::{run as git_run, RunOpts};
use mascc_stig_store::log as slog;
use mascc_stig_store::{SqliteStore, Store};
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The exit code of a sync that found another sync of the store running.
pub const EXIT_BUSY: i32 = 75;
/// The refs a host fetches (and `--refs-in` brings): every host's log and every work in progress.
pub const FETCH_REFSPECS: &[&str] = &["+refs/mascc/hosts/*:refs/mascc/hosts/*", "+refs/mascc/wip/*:refs/mascc/wip/*"];
/// The store's own object database, in its state directory.
pub const OBJECTS_DIR: &str = "objects.git";
/// The store's identity file: the remote it syncs with and its host.
pub const STORE_FILE: &str = "store.json";
/// The meta key of the store's id (in the commits it pushes: `Mascc-Store`).
const STORE_ID: &str = "store_id";
const LOCK_FILE: &str = "sync.lock";
const NET_TIMEOUT: Duration = Duration::from_secs(120);

/// How the refs travel.
#[derive(Debug, Clone, PartialEq)]
pub enum Transport {
    /// git with the remote's URL (a remote's name of the repository, or a URL) and git's own credentials.
    Git { remote: String },
    /// The host's program, run as `<command> fetch|push <objects dir> <refspec>…` (through `sh -c`).
    Command { command: String, remote: String },
    /// The host moves the refs: mascc reads `refs_in` (a bundle, or a directory with one and `refs.json`) and writes
    /// `refs_out` (a directory: `push.bundle`, `refs.json`). `remote` only names the remote whose URL gives the store's
    /// identity when none is given.
    Host { refs_in: Option<PathBuf>, refs_out: Option<PathBuf>, remote: String },
}

#[derive(Debug, Clone)]
pub struct Options {
    pub transport: Transport,
    /// `--remote-id` / `MASCC_REMOTE_ID`: the store's remote identity, else derived from the remote's URL.
    pub remote_id: Option<String>,
    /// An empty batch (the heartbeat) is pushed when the last batch is older than this.
    pub idle_ms: i64,
    /// Push only (the end of a turn, a prepare, a landing): no apply; a fetch only when the push is refused.
    pub push_only: bool,
    /// How long to wait for another sync of the store (0: not at all).
    pub lock_wait: Duration,
    /// The content policy this process asks for (`--content`, `MASCC_SYNC_CONTENT`; None: the works' own and the
    /// repository's). It only tightens: a work recorded `metadata`, or a repository whose policy says so, stays so
    /// (spec/distributed.md §7).
    pub content: Option<&'static str>,
}

#[derive(Debug)]
pub enum SyncError {
    /// Another sync of this store holds its lock.
    Busy,
    Msg(String),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::Busy => f.write_str("another sync of this store is running (its lock is held); try again when it is done"),
            SyncError::Msg(m) => f.write_str(m),
        }
    }
}

impl From<String> for SyncError {
    fn from(m: String) -> Self {
        SyncError::Msg(m)
    }
}

type R<T> = Result<T, SyncError>;

/// What one exchange did.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub host: String,
    pub remote_id: String,
    pub fetched: bool,
    pub applied: Vec<Applied>,
    /// Hosts whose batches failed to apply, with why (the others were applied).
    pub errors: Vec<String>,
    /// The ref updates pushed (or written to `--refs-out`): `{ref, old, new}`.
    pub updates: Vec<Update>,
    /// The log batch pushed: its first and last sequence numbers and its number of entries.
    pub batch: Option<(i64, i64, i64)>,
    /// Where the updates went: `pushed`, `written` (refs-out), or `none`.
    pub outcome: &'static str,
    /// The content policy every entry got at least (the process's tightened by the repository's).
    pub content: &'static str,
    /// The `state` entries logged for works under `metadata` (their files, blob ids, hunks and symbol lists).
    pub states: usize,
}

impl Report {
    pub fn to_json(&self) -> Value {
        json!({
            "host": self.host,
            "remoteId": self.remote_id,
            "fetched": self.fetched,
            "applied": self.applied.iter().map(Applied::to_json).collect::<Vec<_>>(),
            "errors": self.errors,
            "batch": self.batch.map(|(from, to, n)| json!({"from": from, "to": to, "entries": n})),
            "updates": self.updates.iter().map(Update::to_json).collect::<Vec<_>>(),
            "push": self.outcome,
            "content": self.content,
            "states": self.states,
        })
    }

    /// Did it bring or send anything (the daemon's interval: `sync.idle_interval` when not)?
    pub fn busy(&self) -> bool {
        self.applied.iter().any(|a| a.applied > 0) || self.batch.is_some_and(|b| b.2 > 0) || self.updates.iter().any(|u| !u.reference.contains("/hosts/"))
    }
}

/// One ref update: `old` the remote's value as last seen (None: absent), `new` (None: delete).
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub reference: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

impl Update {
    pub fn to_json(&self) -> Value {
        json!({"ref": self.reference, "old": self.old, "new": self.new})
    }

    /// The refspec that pushes it (never forced: a create, a fast-forward or a delete).
    fn refspec(&self) -> String {
        format!("{}:{}", self.new.as_deref().unwrap_or(""), self.reference)
    }
}

// ---------------------------------------------------------------- the store's identity

/// The store's object database (made if missing).
pub fn objects_dir(data_dir: &Path) -> R<PathBuf> {
    let odb = data_dir.join(OBJECTS_DIR);
    if !odb.join("HEAD").is_file() {
        fs::create_dir_all(data_dir).map_err(|e| format!("{}: {e}", data_dir.display()))?;
        let r = g(data_dir, &["init", "-q", "--bare", OBJECTS_DIR])?;
        if r.code != 0 {
            return Err(format!("making the store's object database {}: {}", odb.display(), r.err).into());
        }
        // Its objects are only what the sync keeps: never collected while a ref may still name them.
        let _ = g(&odb, &["config", "gc.auto", "0"]);
    }
    Ok(odb)
}

/// The URL of `remote` for the repository: a remote's name of it (its `remote.<name>.url`), else `remote` itself when it
/// looks like a URL or a path. None: neither.
pub fn remote_url(ctx: &RepoContext, remote: &str) -> Option<String> {
    let cwd = ctx.repo.common_dir.clone();
    let out = git_run(&cwd, &["config", "--get", &format!("remote.{remote}.url")], &RunOpts::default()).ok().filter(|o| o.code == 0).map(|o| o.out.trim().to_string());
    match out.filter(|u| !u.is_empty()) {
        Some(u) if u.starts_with('/') || u.contains(':') => Some(u),
        // A relative path is the repository's.
        Some(u) => Some(mascc_stig_core::home::resolve(&ctx.repo.workspace_root.join(u)).to_string_lossy().into_owned()),
        None if remote.contains(':') || remote.starts_with('/') => Some(remote.to_string()),
        // A relative path: the caller's (git runs in the store's database).
        None if remote.contains('/') => Some(mascc_stig_core::home::resolve(Path::new(remote)).to_string_lossy().into_owned()),
        None => None,
    }
}

/// A remote's identity from its URL: the same for the forms of one remote (`git@host:o/r.git`, `ssh://git@host/o/r`,
/// `https://host/o/r`): host and path, without the user, the scheme, a trailing `/` or `.git`; a local path, its real
/// path.
pub fn remote_identity(url: &str) -> String {
    let u = url.trim();
    let (host, path) = if let Some(rest) = u.split_once("://").map(|(_, r)| r) {
        let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
        match rest.split_once('/') {
            Some((h, p)) => (h.to_string(), p.to_string()),
            None => (rest.to_string(), String::new()),
        }
    } else if let Some((h, p)) = u.split_once(':').filter(|(h, _)| !h.contains('/')) {
        (h.rsplit_once('@').map_or(h, |(_, h)| h).to_string(), p.to_string())
    } else {
        let real = fs::canonicalize(u).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| u.to_string());
        (String::new(), real)
    };
    let host = host.to_ascii_lowercase();
    let host = host.split_once(':').map_or(host.clone(), |(h, port)| if port == "22" || port == "443" { h.to_string() } else { host.clone() });
    let path = path.trim_end_matches('/').trim_end_matches(".git").trim_start_matches('/').to_string();
    if host.is_empty() {
        format!("/{path}")
    } else {
        format!("{host}/{path}")
    }
}

/// The store's remote identity: `explicit` (`--remote-id`, `MASCC_REMOTE_ID`), else the identity of the remote's URL.
/// Checked against the store's (`store.json`), which it becomes when the store has none. A repository with no remote and
/// no explicit id is an error: mascc never makes one up.
pub fn check_identity(ctx: &RepoContext, explicit: Option<&str>, remote: &str, host: &str) -> R<String> {
    let id = match explicit.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => id.to_string(),
        None => match remote_url(ctx, remote) {
            Some(u) => remote_identity(&u),
            None => {
                return Err(SyncError::Msg(format!(
                    "the store's remote identity is unknown: the repository {} has no remote {remote:?}; give it with --remote-id <id> or MASCC_REMOTE_ID",
                    ctx.repo.common_dir.display()
                )))
            }
        },
    };
    let file = ctx.data_dir.join(STORE_FILE);
    match fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        Some(v) => {
            let had = v.get("remoteId").and_then(Value::as_str).unwrap_or_default();
            if had != id {
                return Err(SyncError::Msg(format!(
                    "this store ({}) syncs with the remote {had:?}, not {id:?}: a store is one remote's (MASCC_STORE or `mascc setup --store` per remote)",
                    ctx.data_dir.display()
                )));
            }
        }
        None => {
            let text = format!("{}\n", mascc_stig_core::json::pretty(&json!({"remoteId": id, "host": host})));
            write_atomic(&file, text.as_bytes()).map_err(|e| format!("{}: {e}", file.display()))?;
        }
    }
    Ok(id)
}

/// The store's host, checked: a valid ref component, and the `$MASCC_MACHINE` of this process when it is set (a store is
/// one host's; `mascc sync rehost` gives it another).
pub fn checked_host(db: &SqliteStore) -> R<String> {
    let host = slog::store_host(db).map_err(|e| e.to_string())?;
    if !slog::valid_host(&host) {
        return Err(SyncError::Msg(format!("the store's host {host:?} is not a host name ([A-Za-z0-9][A-Za-z0-9._-]{{0,63}}, not ending in .lock, no ..)")));
    }
    if let Some(m) = std::env::var("MASCC_MACHINE").ok().map(|m| m.trim().to_string()).filter(|m| !m.is_empty()) {
        if m != host {
            return Err(SyncError::Msg(format!(
                "MASCC_MACHINE={m} but this store is host {host}'s: a store syncs as one host. Run with MASCC_MACHINE={host}, or give the store another host id with `mascc sync rehost --to <id>`"
            )));
        }
    }
    Ok(host)
}

/// The store's id (made once): names the store in the commits it pushes, so that two stores taking one host id are
/// told apart.
pub fn store_id(db: &SqliteStore) -> R<String> {
    if let Some(id) = db.get_meta(STORE_ID).map_err(|e| e.to_string())?.filter(|s| !s.is_empty()) {
        return Ok(id);
    }
    let seed = format!("{}\n{}\n{}\n{:?}", mascc_stig_core::clock::wall_ms(), std::process::id(), db.path().display(), std::time::Instant::now());
    let id = mascc_stig_core::home::sha1_hex(seed.as_bytes())[..16].to_string();
    db.set_meta(STORE_ID, Some(&id)).map_err(|e| e.to_string())?;
    Ok(id)
}

// ---------------------------------------------------------------- one exchange

/// One exchange (module doc).
pub fn exchange(ctx: &RepoContext, db: &SqliteStore, o: &Options) -> R<Report> {
    let lock_path = ctx.data_dir.join(LOCK_FILE);
    let _lock = if o.lock_wait.is_zero() { Flock::try_take(&lock_path) } else { Flock::take(&lock_path, o.lock_wait) }.ok_or(SyncError::Busy)?;
    let host = checked_host(db)?;
    let remote = match &o.transport {
        Transport::Git { remote } | Transport::Command { remote, .. } | Transport::Host { remote, .. } => remote.clone(),
    };
    let remote_id = check_identity(ctx, o.remote_id.as_deref(), &remote, &host)?;
    let odb = objects_dir(&ctx.data_dir)?;
    let sid = store_id(db)?;
    let floor = crate::content::floor(ctx, o.content)?;
    let mut rep = Report { host: host.clone(), remote_id, outcome: "none", content: floor, ..Default::default() };
    if !o.push_only {
        rep.fetched = fetch(ctx, &odb, &o.transport)?;
        check_owner(&odb, &host, &sid)?;
        apply_all(ctx, db, &odb, &host, &mut rep);
    }
    let updates = build_push(ctx, db, &odb, &host, &sid, o.idle_ms, floor, &mut rep)?;
    if updates.is_empty() {
        return Ok(rep);
    }
    match send(ctx, &odb, &o.transport, &updates) {
        Ok(outcome) => {
            rep.outcome = outcome;
        }
        Err(e) if o.push_only && !matches!(o.transport, Transport::Host { .. }) => {
            // The remote has a batch this store's database had not seen (another repository of the store pushed it):
            // fetch, and build on it once more.
            fetch(ctx, &odb, &o.transport)?;
            check_owner(&odb, &host, &sid)?;
            rep.batch = None;
            let again = build_push(ctx, db, &odb, &host, &sid, o.idle_ms, floor, &mut rep)?;
            rep.outcome = send(ctx, &odb, &o.transport, &again).map_err(|e2| SyncError::Msg(format!("{e}; again: {e2}")))?;
            rep.updates = again;
            return Ok(rep);
        }
        Err(e) => return Err(e),
    }
    rep.updates = updates;
    Ok(rep)
}

/// Fetch the remote's refs into the store's object database. False: nothing to fetch from (`--refs-out` alone).
fn fetch(ctx: &RepoContext, odb: &Path, t: &Transport) -> R<bool> {
    match t {
        Transport::Git { remote } => {
            let url = remote_url(ctx, remote).ok_or_else(|| SyncError::Msg(format!("the repository has no remote {remote:?} (sync.remote) to sync with")))?;
            let mut args = vec!["fetch", "--quiet", "--prune", "--no-tags", "--no-write-fetch-head", url.as_str()];
            args.extend(FETCH_REFSPECS);
            let r = g_net(odb, &args, &[])?;
            if r.code != 0 {
                return Err(SyncError::Msg(format!("git fetch from {url}: {}", r.err)));
            }
            Ok(true)
        }
        Transport::Command { command, .. } => {
            run_command(command, "fetch", odb, &FETCH_REFSPECS.iter().map(|s| s.to_string()).collect::<Vec<_>>())?;
            Ok(true)
        }
        Transport::Host { refs_in: Some(p), .. } => {
            refs_in(odb, p)?;
            Ok(true)
        }
        Transport::Host { refs_in: None, .. } => Ok(false),
    }
}

/// Run the host's program for a fetch or a push: `<command> <verb> <objects dir> <refspec>…`, in the objects
/// directory with `GIT_DIR` set to it. Its exit 0 is success; else its stderr is the error.
fn run_command(command: &str, verb: &str, odb: &Path, refspecs: &[String]) -> R<()> {
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c").arg(format!("{command} \"$@\"")).arg("mascc-sync").arg(verb).arg(odb).args(refspecs);
    cmd.current_dir(odb).env("GIT_DIR", odb).env("GIT_TERMINAL_PROMPT", "0").stdin(std::process::Stdio::null());
    let out = cmd.output().map_err(|e| format!("sync.command: running {command:?}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(SyncError::Msg(format!("sync.command {verb} ({command}) exited {}: {err}", out.status.code().unwrap_or(-1))));
    }
    Ok(())
}

/// The remote's refs as the host fetched them: a bundle (its refs are the remote's), or a directory with one
/// (`*.bundle`, maybe none) and `refs.json`, `[{ref, value}]`, the remote's refs. The store's database takes the
/// objects and, for `refs/mascc/hosts/` and `refs/mascc/wip/`, exactly those refs.
fn refs_in(odb: &Path, p: &Path) -> R<()> {
    let (bundle, listed) = if p.is_dir() {
        let bundle = fs::read_dir(p).ok().and_then(|rd| rd.flatten().map(|e| e.path()).find(|f| f.extension().is_some_and(|x| x == "bundle")));
        let file = p.join("refs.json");
        let text = fs::read_to_string(&file).map_err(|e| format!("--refs-in: {}: {e}", file.display()))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("--refs-in: {} is not JSON: {e}", file.display()))?;
        let mut refs = vec![];
        for (i, r) in v.as_array().ok_or_else(|| format!("--refs-in: {} is not an array of {{ref, value}}", file.display()))?.iter().enumerate() {
            let (Some(name), Some(value)) = (r.get("ref").and_then(Value::as_str), r.get("value").and_then(Value::as_str)) else {
                return Err(SyncError::Msg(format!("--refs-in: {} entry {} has no ref or value", file.display(), i + 1)));
            };
            refs.push((name.to_string(), value.to_string()));
        }
        (bundle, Some(refs))
    } else {
        (Some(p.to_path_buf()), None)
    };
    let mut from_bundle = vec![];
    if let Some(b) = &bundle {
        let bs = b.to_string_lossy().into_owned();
        let heads = g(odb, &["bundle", "list-heads", &bs])?;
        if heads.code != 0 {
            return Err(SyncError::Msg(format!("--refs-in: {bs} is not a git bundle: {}", heads.err)));
        }
        let r = g(odb, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &bs, "+refs/*:refs/mascc-in/*"])?;
        if r.code != 0 && !heads.out.trim().is_empty() {
            return Err(SyncError::Msg(format!("--refs-in: reading {bs}: {}", r.err)));
        }
        for l in heads.out.lines() {
            if let Some((oid, name)) = l.split_once(' ') {
                from_bundle.push((name.trim().to_string(), oid.trim().to_string()));
            }
        }
    }
    let refs = listed.unwrap_or(from_bundle);
    let ours = |r: &str| r.starts_with("refs/mascc/hosts/") || r.starts_with("refs/mascc/wip/");
    let mut want: Vec<(String, String)> = refs.into_iter().filter(|(r, _)| ours(r)).collect();
    want.sort();
    let mut stdin = String::new();
    for (r, oid) in &want {
        if !has_object(odb, oid) {
            return Err(SyncError::Msg(format!("--refs-in: {r} is {oid}, which neither the bundle nor the store has")));
        }
        stdin.push_str(&format!("update {r} {oid}\n"));
    }
    for r in list_refs(odb, &["refs/mascc/hosts/", "refs/mascc/wip/"]) {
        if !want.iter().any(|(w, _)| *w == r.0) {
            stdin.push_str(&format!("delete {}\n", r.0));
        }
    }
    for r in list_refs(odb, &["refs/mascc-in/"]) {
        stdin.push_str(&format!("delete {}\n", r.0));
    }
    update_refs(odb, &stdin)
}

/// A host's log ref of this store's host must be this store's (its commits name it): else two stores took one host id.
fn check_owner(odb: &Path, host: &str, sid: &str) -> R<()> {
    let r = format!("refs/mascc/hosts/{host}/log");
    let Some(tip) = rev(odb, &r) else { return Ok(()) };
    let owner = trailer(odb, &tip, "Mascc-Store");
    match owner {
        Some(o) if o != sid => Err(SyncError::Msg(format!(
            "the remote's log of host {host} was written by another store ({o}, this one is {sid}): MASCC_MACHINE must be unique per repository. Give this store another host id (`mascc sync rehost --to <id>`), or use the store that owns {host}"
        ))),
        _ => Ok(()),
    }
}

/// Apply every other host's new batches, each host in its log's order. A host whose batch fails is reported; the others
/// go on.
fn apply_all(ctx: &RepoContext, db: &SqliteStore, odb: &Path, own: &str, rep: &mut Report) {
    for (name, tip) in list_refs(odb, &["refs/mascc/hosts/"]) {
        let Some(h) = name.strip_prefix("refs/mascc/hosts/").and_then(|r| r.strip_suffix("/log")) else { continue };
        if h == own || !slog::valid_host(h) {
            continue;
        }
        match apply_host(ctx, db, odb, h, &tip) {
            Ok(Some(a)) => rep.applied.push(a),
            Ok(None) => {}
            Err(e) => rep.errors.push(format!("host {h}: {e}")),
        }
    }
}

/// The batches of host `h` after the last entry this store applied, oldest first, applied.
fn apply_host(ctx: &RepoContext, db: &SqliteStore, odb: &Path, h: &str, tip: &str) -> Result<Option<Applied>, String> {
    let last = slog::last_seq(db, h).map_err(|e| e.to_string())?;
    let log = g(odb, &["log", "--first-parent", "--format=%H %s", tip]).map_err(|e| e.to_string())?;
    if log.code != 0 {
        return Err(format!("reading its log: {}", log.err));
    }
    let mut todo = vec![];
    for l in log.out.lines() {
        let Some((c, subject)) = l.split_once(' ') else { continue };
        let Some(to) = batch_to(subject) else { continue };
        if to <= last {
            break;
        }
        todo.push(c.to_string());
    }
    if todo.is_empty() {
        return Ok(None);
    }
    let mut total = Applied { host: h.to_string(), ..Default::default() };
    for c in todo.iter().rev() {
        let text = g(odb, &["cat-file", "blob", &format!("{c}:events.jsonl")]).map_err(|e| e.to_string())?;
        if text.code != 0 {
            return Err(format!("batch {c}: {}", text.err));
        }
        let a = crate::log::apply(ctx, db, &text.out).map_err(|e| format!("batch {c}: {e}"))?;
        total.applied += a.applied;
        total.skipped += a.skipped;
        total.last = a.last;
    }
    Ok(Some(total))
}

/// A batch commit's subject: `mascc log <host> to <seq> (<n> entries)`; its `<seq>`.
fn batch_to(subject: &str) -> Option<i64> {
    let rest = subject.strip_prefix("mascc log ")?;
    let (_, after) = rest.split_once(" to ")?;
    after.split_whitespace().next()?.parse().ok()
}

/// The updates of this exchange's push: the new log batch (or the heartbeat), the open works' new states, the ended
/// works' deletions.
#[allow(clippy::too_many_arguments)]
fn build_push(ctx: &RepoContext, db: &SqliteStore, odb: &Path, host: &str, sid: &str, idle_ms: i64, floor: &'static str, rep: &mut Report) -> R<Vec<Update>> {
    let mut out = vec![];
    // The works under `metadata` send their state (paths, blob ids, hunks, symbol lists) in the log instead of a
    // work-in-progress commit.
    rep.states += crate::content::report_states(ctx, db, floor).map_err(SyncError::Msg)?;
    let log_ref = format!("refs/mascc/hosts/{host}/log");
    let tip = rev(odb, &log_ref);
    let since = match &tip {
        Some(t) => subject(odb, t).as_deref().and_then(batch_to).unwrap_or(0),
        None => 0,
    };
    let (text, n) = crate::log::export(ctx, db, None, since, floor).map_err(SyncError::Msg)?;
    let now = mascc_stig_core::clock::wall_ms();
    let stale = match &tip {
        None => true,
        Some(t) => commit_time(odb, t).is_none_or(|at| now - at * 1000 >= idle_ms),
    };
    if n > 0 || stale {
        let to = since + n;
        let hlc = slog::clock(db).map_err(|e| e.to_string())?;
        let blob = write_blob(odb, text.as_bytes())?;
        let tree = mktree(odb, &format!("100644 blob {blob}\tevents.jsonl\n"))?;
        let msg = format!("mascc log {host} to {to} ({n} entries)\n\nMascc-Host: {host}\nMascc-Store: {sid}\nMascc-From: {}\nMascc-To: {to}\nMascc-Hlc: {hlc}\n", since + 1);
        let c = commit(odb, &tree, tip.iter().map(String::as_str).collect::<Vec<_>>().as_slice(), &msg, now)?;
        out.push(Update { reference: log_ref, old: tip.clone(), new: Some(c) });
        rep.batch = Some((since + 1, to, n));
    }
    out.extend(wip_updates(ctx, db, odb, host, sid, now, floor)?);
    Ok(out)
}

/// The work-in-progress updates: each open work of this host in an attached workspace whose published state is not the
/// remote's yet gets a commit on its ref's last one (first parent: the published state; second: the ref's last
/// commit), its objects copied into the store's database; a ref of this host's whose work ended is deleted. A work
/// whose content policy (under `floor`) is `metadata` has none: its ref, if it had one, is deleted too.
fn wip_updates(ctx: &RepoContext, db: &SqliteStore, odb: &Path, host: &str, sid: &str, now: i64, floor: &'static str) -> R<Vec<Update>> {
    let mut out = vec![];
    let mut live: Vec<String> = vec![];
    for a in mascc_stig_git::attached::list(&ctx.data_dir) {
        let open: Vec<i64> = db
            .conn()
            .prepare("SELECT id FROM txn WHERE workspace_id = ? AND status = 'open' AND COALESCE(current_host, host) IS (SELECT value FROM meta WHERE key = 'host')")
            .and_then(|mut st| st.query_map([a.id.as_str()], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>())
            .map_err(|e| e.to_string())?;
        if open.is_empty() || open.iter().any(|t| crate::content::work_policy(db, *t, floor) == mascc_stig_core::policy::CONTENT_METADATA) {
            continue;
        }
        live.push(a.id.clone());
        let Some(p) = mascc_stig_git::attached::published_commit(&a) else { continue };
        let r = format!("refs/mascc/wip/{}", a.id);
        let old = rev(odb, &r);
        if let Some(o) = &old {
            if rev(odb, &format!("{o}^1")).as_deref() == Some(p.as_str()) {
                continue;
            }
        }
        // Its objects, and its base's history, from the repository it was published in (under `$MASCC_STORE` the state
        // itself is in the store's database already, its base in the repository).
        if !has_object(odb, &format!("{p}^{{commit}}")) {
            copy_in(odb, &a.common_dir, &p).map_err(|e| format!("copying work {}'s state {p} from {} into the store: {e}", a.id, a.common_dir))?;
        }
        for parent in parents_of(odb, &p) {
            if !has_object(odb, &format!("{parent}^{{commit}}")) {
                copy_in(odb, &a.common_dir, &parent).map_err(|e| format!("copying work {}'s base {parent} from {} into the store: {e}", a.id, a.common_dir))?;
            }
        }
        let tree = rev(odb, &format!("{p}^{{tree}}")).ok_or_else(|| format!("the state {p} of work {} has no tree", a.id))?;
        let mut parents = vec![p.as_str()];
        if let Some(o) = &old {
            parents.push(o);
        }
        let msg = format!("mascc: work in progress of {} (synced)\n\nMascc-Host: {host}\nMascc-Store: {sid}\n", a.id);
        let c = commit(odb, &tree, &parents, &msg, now)?;
        out.push(Update { reference: r, old, new: Some(c) });
    }
    for (r, oid) in list_refs(odb, &["refs/mascc/wip/"]) {
        let id = r.trim_start_matches("refs/mascc/wip/");
        if live.iter().any(|l| l == id) || trailer(odb, &oid, "Mascc-Host").as_deref() != Some(host) {
            continue;
        }
        // Its work goes on at another host (the task's attach there continued it): that host's ref now.
        let open: Option<i64> = db.one("SELECT 1 FROM txn WHERE workspace_id = ? AND status = 'open' AND COALESCE(current_host, host) IS NOT (SELECT value FROM meta WHERE key = 'host') LIMIT 1", [id]).map_err(|e| e.to_string())?;
        if open.is_some() {
            continue;
        }
        out.push(Update { reference: r, old: Some(oid), new: None });
    }
    Ok(out)
}

/// Copy the commit `oid` and what it reaches from the repository `src` into the store's database.
fn copy_in(odb: &Path, src: &str, oid: &str) -> Result<(), String> {
    let up = "git -c uploadpack.allowAnySHA1InWant=true -c uploadpack.allowReachableSHA1InWant=true upload-pack";
    let r = g(odb, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--upload-pack", up, src, oid]).map_err(|e| e.to_string())?;
    if r.code != 0 || !has_object(odb, &format!("{oid}^{{commit}}")) {
        return Err(r.err);
    }
    Ok(())
}

/// The parents of commit `c`.
fn parents_of(odb: &Path, c: &str) -> Vec<String> {
    g(odb, &["cat-file", "-p", c]).ok().filter(|o| o.code == 0).map(|o| o.out.lines().take_while(|l| !l.is_empty()).filter_map(|l| l.strip_prefix("parent ").map(str::to_string)).collect()).unwrap_or_default()
}

/// Send the updates: `pushed` (git, command: the database's refs then move to them), or `written` (`--refs-out`: they
/// move at the host's acknowledgement).
fn send(ctx: &RepoContext, odb: &Path, t: &Transport, updates: &[Update]) -> R<&'static str> {
    let refspecs: Vec<String> = updates.iter().map(Update::refspec).collect();
    match t {
        Transport::Git { remote } => {
            let url = remote_url(ctx, remote).ok_or_else(|| SyncError::Msg(format!("the repository has no remote {remote:?} (sync.remote) to sync with")))?;
            let mut args: Vec<&str> = vec!["push", "--quiet", "--no-verify", "--porcelain", url.as_str()];
            args.extend(refspecs.iter().map(String::as_str));
            let r = g_net(odb, &args, &[])?;
            if r.code != 0 {
                return Err(SyncError::Msg(format!("git push to {url}: {}{}", r.err, rejected(&r.out))));
            }
        }
        Transport::Command { command, .. } => run_command(command, "push", odb, &refspecs)?,
        Transport::Host { refs_out: Some(dir), .. } => {
            refs_out(odb, dir, updates)?;
            return Ok("written");
        }
        Transport::Host { refs_out: None, .. } => return Ok("none"),
    }
    confirm(odb, updates)?;
    Ok("pushed")
}

/// The refs a push rejected, from `git push --porcelain`'s lines.
fn rejected(porcelain: &str) -> String {
    let r: Vec<&str> = porcelain.lines().filter(|l| l.starts_with('!')).collect();
    if r.is_empty() {
        String::new()
    } else {
        format!(" (rejected: {})", r.join("; "))
    }
}

/// The database's refs take the updates' new values (a push that succeeded, an acknowledged export).
fn confirm(odb: &Path, updates: &[Update]) -> R<()> {
    let mut stdin = String::new();
    for u in updates {
        match &u.new {
            Some(n) => stdin.push_str(&format!("update {} {n}\n", u.reference)),
            None => stdin.push_str(&format!("delete {}\n", u.reference)),
        }
    }
    update_refs(odb, &stdin)
}

/// `--refs-out <dir>`: `push.bundle` (the objects of the new values the remote lacks, the refs under their names) and
/// `refs.json` (`[{ref, old, new}]`), written whole (each to a temporary file, then renamed; `refs.json` last: when it
/// is there, the bundle is complete). Nothing counts as pushed until the host acknowledges it.
fn refs_out(odb: &Path, dir: &Path, updates: &[Update]) -> R<()> {
    fs::create_dir_all(dir).map_err(|e| format!("--refs-out: {}: {e}", dir.display()))?;
    let bundle = dir.join("push.bundle");
    let _ = fs::remove_file(dir.join("refs.json"));
    let news: Vec<&Update> = updates.iter().filter(|u| u.new.is_some()).collect();
    if news.is_empty() {
        let _ = fs::remove_file(&bundle);
    } else {
        // A scratch repository on the database's objects names the new values under their own refs, for the bundle.
        let tmp = tempfile::Builder::new().prefix("mascc-refs-out-").tempdir_in(odb).map_err(|e| e.to_string())?;
        let scratch = tmp.path();
        let r = g(scratch, &["init", "-q", "--bare", "."])?;
        if r.code != 0 {
            return Err(SyncError::Msg(format!("--refs-out: {}", r.err)));
        }
        fs::write(scratch.join("objects/info/alternates"), format!("{}\n", odb.join("objects").display())).map_err(|e| e.to_string())?;
        let mut stdin = String::new();
        for u in &news {
            stdin.push_str(&format!("update {} {}\n", u.reference, u.new.as_deref().unwrap_or_default()));
        }
        update_refs(scratch, &stdin)?;
        let part = dir.join(format!(".push.bundle.{}", std::process::id()));
        let ps = part.to_string_lossy().into_owned();
        let mut args: Vec<String> = vec!["bundle".into(), "create".into(), "-q".into(), ps.clone()];
        args.extend(news.iter().map(|u| u.reference.clone()));
        // What the remote has (as last seen) is not sent again.
        for u in updates {
            if let Some(o) = &u.old {
                args.push(format!("^{o}"));
            }
        }
        let r = g(scratch, &args.iter().map(String::as_str).collect::<Vec<_>>())?;
        if r.code != 0 {
            let _ = fs::remove_file(&part);
            return Err(SyncError::Msg(format!("--refs-out: git bundle create: {}", r.err)));
        }
        fs::rename(&part, &bundle).map_err(|e| format!("--refs-out: {}: {e}", bundle.display()))?;
    }
    let refs: Vec<Value> = updates.iter().map(Update::to_json).collect();
    let text = format!("{}\n", mascc_stig_core::json::pretty(&Value::Array(refs)));
    write_atomic(&dir.join("refs.json"), text.as_bytes()).map_err(|e| format!("--refs-out: refs.json: {e}"))?;
    Ok(())
}

/// What `--ack <dir>` did: the refs that took their new value, and those already there or moved on since.
#[derive(Debug, Clone, Default)]
pub struct Acked {
    pub updated: Vec<String>,
    pub already: Vec<String>,
    pub moved: Vec<String>,
}

impl Acked {
    pub fn to_json(&self) -> Value {
        json!({"updated": self.updated, "already": self.already, "moved": self.moved})
    }
}

/// `--ack <dir>`: the host pushed the `--refs-out` export in `dir`: each ref whose value is still the export's `old`
/// takes its `new` (a ref moved since, by a fetch or another acknowledgement, is left as it is).
pub fn ack(ctx: &RepoContext, db: &SqliteStore, dir: &Path) -> R<Acked> {
    let _lock = Flock::take(&ctx.data_dir.join(LOCK_FILE), Duration::from_secs(5)).ok_or(SyncError::Busy)?;
    checked_host(db)?;
    let odb = objects_dir(&ctx.data_dir)?;
    let file = dir.join("refs.json");
    let text = fs::read_to_string(&file).map_err(|e| format!("--ack: {}: {e}", file.display()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("--ack: {} is not JSON: {e}", file.display()))?;
    let mut out = Acked::default();
    let mut todo = vec![];
    for u in v.as_array().ok_or_else(|| format!("--ack: {} is not an array of {{ref, old, new}}", file.display()))? {
        let reference = u.get("ref").and_then(Value::as_str).ok_or_else(|| format!("--ack: an entry of {} has no ref", file.display()))?.to_string();
        if !(reference.starts_with("refs/mascc/hosts/") || reference.starts_with("refs/mascc/wip/")) {
            return Err(SyncError::Msg(format!("--ack: {reference} is not a ref the sync writes")));
        }
        let old = u.get("old").and_then(Value::as_str).map(str::to_string);
        let new = u.get("new").and_then(Value::as_str).map(str::to_string);
        let now = rev(&odb, &reference);
        if now == new {
            out.already.push(reference);
        } else if now == old {
            if let Some(n) = &new {
                if !has_object(&odb, n) {
                    return Err(SyncError::Msg(format!("--ack: {reference}'s new value {n} is not in the store")));
                }
            }
            todo.push(Update { reference: reference.clone(), old, new });
            out.updated.push(reference);
        } else {
            out.moved.push(reference);
        }
    }
    confirm(&odb, &todo)?;
    Ok(out)
}

/// `mascc sync rehost --to <id>`: the store becomes host `<id>`'s: its own works and its own log entries are renamed.
/// Refused once the store's log was published (the remote has its log under the old id) unless `force`.
pub fn rehost(ctx: &RepoContext, db: &SqliteStore, to: &str, force: bool) -> R<(String, String)> {
    let _lock = Flock::take(&ctx.data_dir.join(LOCK_FILE), Duration::from_secs(5)).ok_or(SyncError::Busy)?;
    if !slog::valid_host(to) {
        return Err(SyncError::Msg(format!("{to:?} is not a host name ([A-Za-z0-9][A-Za-z0-9._-]{{0,63}}, not ending in .lock, no ..)")));
    }
    let from = slog::store_host(db).map_err(|e| e.to_string())?;
    if from == to {
        return Ok((from, to.to_string()));
    }
    let odb = ctx.data_dir.join(OBJECTS_DIR);
    if !force && odb.join("HEAD").is_file() && rev(&odb, &format!("refs/mascc/hosts/{from}/log")).is_some() {
        return Err(SyncError::Msg(format!(
            "host {from}'s log is already on the remote: other hosts know its works as {from}:<id>. Renaming it would make them new works there; run with --force to do it anyway"
        )));
    }
    let taken: i64 = db.one("SELECT COUNT(*) FROM event_log WHERE host = ?", [to]).map_err(|e| e.to_string())?.unwrap_or(0);
    if taken > 0 {
        return Err(SyncError::Msg(format!("this store already has entries of host {to} (applied from its log): {to} is another host")));
    }
    db.with_tx(|db| {
        db.conn().execute("UPDATE txn SET host = ?1 WHERE host = ?2", [to, from.as_str()])?;
        db.conn().execute("UPDATE txn SET current_host = ?1 WHERE current_host = ?2", [to, from.as_str()])?;
        db.conn().execute("UPDATE event_log SET host = ?1 WHERE host = ?2", [to, from.as_str()])?;
        db.set_meta("host", Some(to))?;
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let file = ctx.data_dir.join(STORE_FILE);
    if let Some(mut v) = fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        v["host"] = json!(to);
        let _ = write_atomic(&file, format!("{}\n", mascc_stig_core::json::pretty(&v)).as_bytes());
    }
    Ok((from, to.to_string()))
}

// ---------------------------------------------------------------- at the end of a turn, a prepare, a landing

/// Push this host's news now, when the repository syncs (`sync.transport` `git` or `command`): the end of a turn or
/// session, a prepare and a landing push at once and wait, whatever the interval. Another sync running (its lock held
/// past a short wait) pushes them itself. Errors are logged, never raised: the caller's work is done.
pub fn push_now(ctx: &RepoContext, db: &SqliteStore, why: &str) {
    let policy = mascc_stig_core::load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir).unwrap_or_else(|_| mascc_stig_core::default_policy());
    let transport = match policy.sync.transport {
        "git" => Transport::Git { remote: policy.sync.remote.clone() },
        "command" => match &policy.sync.command {
            Some(c) => Transport::Command { command: c.clone(), remote: policy.sync.remote.clone() },
            None => {
                crate::context::log_error(Some(&ctx.data_dir), "sync.transport is command but sync.command is not set: nothing pushed");
                return;
            }
        },
        _ => return,
    };
    let o = Options { transport, remote_id: env_remote_id(), idle_ms: policy.sync.idle_interval_ms, push_only: true, lock_wait: Duration::from_secs(2), content: mascc_stig_store::log::process_content() };
    match exchange(ctx, db, &o) {
        Ok(_) | Err(SyncError::Busy) => {}
        Err(e) => crate::context::log_error(Some(&ctx.data_dir), &format!("sync at {why}: {e}")),
    }
}

/// `MASCC_REMOTE_ID`, when set.
pub fn env_remote_id() -> Option<String> {
    std::env::var("MASCC_REMOTE_ID").ok().filter(|s| !s.trim().is_empty())
}

// ---------------------------------------------------------------- git in the store's database

fn g(cwd: &Path, args: &[&str]) -> R<mascc_stig_git::git::RunOutput> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    git_run(cwd, &args, &RunOpts { env: vec![], timeout: Some(NET_TIMEOUT), input: None }).map_err(|e| SyncError::Msg(format!("git {}: {e}", args.first().cloned().unwrap_or_default())))
}

fn g_net(cwd: &Path, args: &[&str], env: &[(&str, &OsStr)]) -> R<mascc_stig_git::git::RunOutput> {
    git_run(cwd, args, &RunOpts { env: env.to_vec(), timeout: Some(NET_TIMEOUT), input: None }).map_err(|e| SyncError::Msg(format!("git {}: {e}", args.first().copied().unwrap_or_default())))
}

fn g_in(cwd: &Path, args: &[&str], input: &[u8], env: &[(&str, &OsStr)]) -> R<mascc_stig_git::git::RunOutput> {
    git_run(cwd, args, &RunOpts { env: env.to_vec(), timeout: Some(NET_TIMEOUT), input: Some(input) }).map_err(|e| SyncError::Msg(format!("git {}: {e}", args.first().copied().unwrap_or_default())))
}

fn rev(odb: &Path, r: &str) -> Option<String> {
    g(odb, &["rev-parse", "--verify", "--quiet", r]).ok().filter(|o| o.code == 0).map(|o| o.out.trim().to_string()).filter(|s| !s.is_empty())
}

fn has_object(odb: &Path, oid: &str) -> bool {
    g(odb, &["cat-file", "-e", oid]).is_ok_and(|o| o.code == 0)
}

fn subject(odb: &Path, c: &str) -> Option<String> {
    g(odb, &["log", "-1", "--format=%s", c]).ok().filter(|o| o.code == 0).map(|o| o.out.trim().to_string())
}

fn commit_time(odb: &Path, c: &str) -> Option<i64> {
    g(odb, &["log", "-1", "--format=%ct", c]).ok().filter(|o| o.code == 0).and_then(|o| o.out.trim().parse().ok())
}

fn trailer(odb: &Path, c: &str, key: &str) -> Option<String> {
    let body = g(odb, &["log", "-1", "--format=%B", c]).ok().filter(|o| o.code == 0)?.out;
    body.lines().find_map(|l| l.strip_prefix(&format!("{key}: ")).map(|v| v.trim().to_string()))
}

/// The refs under `prefixes`, with their values.
fn list_refs(odb: &Path, prefixes: &[&str]) -> Vec<(String, String)> {
    let mut args = vec!["for-each-ref", "--format=%(refname) %(objectname)"];
    args.extend(prefixes);
    let Ok(o) = g(odb, &args) else { return vec![] };
    o.out.lines().filter_map(|l| l.split_once(' ').map(|(r, v)| (r.to_string(), v.to_string()))).collect()
}

fn update_refs(odb: &Path, stdin: &str) -> R<()> {
    if stdin.is_empty() {
        return Ok(());
    }
    let r = g_in(odb, &["update-ref", "--stdin"], stdin.as_bytes(), &[])?;
    if r.code != 0 {
        return Err(SyncError::Msg(format!("updating the store's refs: {}", r.err)));
    }
    Ok(())
}

fn write_blob(odb: &Path, bytes: &[u8]) -> R<String> {
    let r = g_in(odb, &["hash-object", "-w", "--stdin"], bytes, &[])?;
    if r.code != 0 {
        return Err(SyncError::Msg(format!("git hash-object: {}", r.err)));
    }
    Ok(r.out.trim().to_string())
}

fn mktree(odb: &Path, listing: &str) -> R<String> {
    let r = g_in(odb, &["mktree"], listing.as_bytes(), &[])?;
    if r.code != 0 {
        return Err(SyncError::Msg(format!("git mktree: {}", r.err)));
    }
    Ok(r.out.trim().to_string())
}

/// A commit by `mascc <mascc@localhost>` at `at_ms` (its date is the heartbeat).
fn commit(odb: &Path, tree: &str, parents: &[&str], msg: &str, at_ms: i64) -> R<String> {
    let date = format!("@{} +0000", at_ms / 1000);
    let env: Vec<(&str, &OsStr)> = vec![
        ("GIT_AUTHOR_NAME", OsStr::new("mascc")),
        ("GIT_AUTHOR_EMAIL", OsStr::new("mascc@localhost")),
        ("GIT_COMMITTER_NAME", OsStr::new("mascc")),
        ("GIT_COMMITTER_EMAIL", OsStr::new("mascc@localhost")),
        ("GIT_AUTHOR_DATE", OsStr::new(&date)),
        ("GIT_COMMITTER_DATE", OsStr::new(&date)),
    ];
    let mut args = vec!["commit-tree", tree];
    for p in parents {
        args.push("-p");
        args.push(p);
    }
    let r = g_in(odb, &args, msg.as_bytes(), &env)?;
    if r.code != 0 {
        return Err(SyncError::Msg(format!("git commit-tree: {}", r.err)));
    }
    Ok(r.out.trim().to_string())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_identities_of_one_remote_agree() {
        let id = "github.com/o/r";
        for u in ["git@github.com:o/r.git", "ssh://git@github.com/o/r", "https://github.com/o/r.git", "https://user@GitHub.com/o/r/", "ssh://git@github.com:22/o/r.git"] {
            assert_eq!(remote_identity(u), id, "{u}");
        }
        assert_eq!(remote_identity("https://host:8443/x.git"), "host:8443/x");
        assert_eq!(remote_identity("/nonexistent/remote.git"), "/nonexistent/remote");
    }

    #[test]
    fn batch_subjects() {
        assert_eq!(batch_to("mascc log ha to 7 (3 entries)"), Some(7));
        assert_eq!(batch_to("mascc log ha.b to 0 (0 entries)"), Some(0));
        assert_eq!(batch_to("something else"), None);
    }
}
