//! A clone's work in progress: what the clone publishes and what the coordinator
//! reads.
//!
//! **Publishing** (in the clone, by its own processes): the working tree as `git add -A` would stage it (a copy of
//! the index, so the clone's own index is untouched) becomes a commit whose parent is HEAD and whose message carries
//! what a tree can't: the branch, the commits a merge in progress brings in, a rebase in progress, an operation in
//! progress, and the short status. That commit is pushed (forced) to `refs/mascc/wip/<workspace id>` on the shared
//! remote. It is on no branch. Its dates and author are fixed, so the same state is the same commit.
//!
//! **When** ([`publish`]): after each recorded write (the hook's PostToolUse), at most once per
//! `workspaces.publish_interval` (default 1 s), by the clone's background process ([`super::background`]): the hook
//! only asks for it, so it never waits for a push. The first write after a quiet interval is pushed at once; a write
//! inside the interval is pushed when the interval ends, so no write waits longer than the interval plus one push.
//! What must see the current state before it goes on publishes now and waits for it ([`publish_now`]): the end of a
//! turn, a landing and the commands that read the workspace. An interval of 0 (a test setting) publishes at every
//! write, in the hook. Why batched: a push costs a few tens of ms on one machine and more to a hosted remote, and
//! hosts limit how often refs change; why 1 s: news a few seconds old loses nothing for tasks of minutes, and 1 s keeps a clone's news within the 2 s that cost nothing measurable there.
//!
//! **Reading** ([`current`], in the coordinator's repository): the coordinator's copy of the ref
//! (`refs/mascc/wip/<id>` there, which each push updates: [`take_in`]) names the commit; files, diffs, the status and
//! the snapshot are read from it, with no network. The clone's branch is mirrored into the coordinator's
//! `refs/heads/<branch>` (its HEAD, as published), so a landing finds the work's commits there as it finds a
//! worktree's; never backwards over commits someone else brought there ([`mirror_branch`]).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use mascc_stig_core::workspace::{Content, ContentError, Hunk, Published, Workspace};

use crate::git::{analysis_commit, diff_hunks, git, git_maybe, is_ancestor, merge_base, run as git_run, sort_js, whole_diff, RunOpts};
use crate::gitinfo::{find_repo, read_head, read_ref};
use crate::git_worktree::{files, list_worktrees, sync::in_progress_op, worktree_op};

use super::background::{self, Flock, Job};
use super::remote::fetch_ref;
use super::{config_of, data_dir_of, index};

/// The ref namespace of the work-in-progress refs.
pub const WIP_REFS: &str = "refs/mascc/wip/";

/// The work-in-progress ref of a workspace.
pub fn wip_ref(id: &str) -> String {
    format!("{WIP_REFS}{id}")
}

/// What a work-in-progress commit says besides its tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meta {
    /// The clone's HEAD (the commit's parent).
    pub head: Option<String>,
    pub branch: Option<String>,
    /// The branch its work lands on (never mirrored into the coordinator).
    pub target: Option<String>,
    /// The commits a merge in progress brings in (MERGE_HEAD).
    pub merging: Vec<String>,
    pub rebasing: bool,
    /// An operation in progress that a sync must not run into (`a merge`).
    pub busy: Option<String>,
    /// The uncommitted changes in git's short status format (without the agents' local hook files).
    pub status: String,
    /// The branch's reflog in the clone (its newest entries; see mascc-stig-core `Content::branch_reflog`).
    pub reflog: String,
}

const SUBJECT: &str = "mascc: work in progress of ";

impl Meta {
    pub fn message(&self, id: &str) -> String {
        let mut m = format!("{SUBJECT}{id}\n\n");
        let opt = |v: &Option<String>| v.clone().unwrap_or_default();
        m.push_str(&format!("Mascc-Head: {}\n", opt(&self.head)));
        m.push_str(&format!("Mascc-Branch: {}\n", opt(&self.branch)));
        m.push_str(&format!("Mascc-Target: {}\n", opt(&self.target)));
        m.push_str(&format!("Mascc-Merging: {}\n", self.merging.join(" ")));
        m.push_str(&format!("Mascc-Rebasing: {}\n", if self.rebasing { "yes" } else { "no" }));
        m.push_str(&format!("Mascc-Busy: {}\n", opt(&self.busy)));
        m.push_str("Mascc-Status:\n");
        for l in self.status.lines() {
            m.push_str(&format!("| {l}\n"));
        }
        m.push_str("Mascc-Reflog:\n");
        for l in self.reflog.lines() {
            m.push_str(&format!("~ {l}\n"));
        }
        m
    }

    /// The fields of a message [`Meta::message`] wrote (None: not a work-in-progress commit).
    pub fn parse(msg: &str) -> Option<Meta> {
        if !msg.starts_with(SUBJECT) {
            return None;
        }
        let mut m = Meta::default();
        let some = |v: &str| (!v.trim().is_empty()).then(|| v.trim().to_string());
        let mut status: Vec<&str> = vec![];
        let mut reflog: Vec<&str> = vec![];
        for l in msg.lines() {
            if let Some(v) = l.strip_prefix("Mascc-Head:") {
                m.head = some(v);
            } else if let Some(v) = l.strip_prefix("Mascc-Branch:") {
                m.branch = some(v);
            } else if let Some(v) = l.strip_prefix("Mascc-Target:") {
                m.target = some(v);
            } else if let Some(v) = l.strip_prefix("Mascc-Merging:") {
                m.merging = v.split_whitespace().map(str::to_string).collect();
            } else if let Some(v) = l.strip_prefix("Mascc-Rebasing:") {
                m.rebasing = v.trim() == "yes";
            } else if let Some(v) = l.strip_prefix("Mascc-Busy:") {
                m.busy = some(v);
            } else if let Some(v) = l.strip_prefix("| ") {
                status.push(v);
            } else if let Some(v) = l.strip_prefix("~ ") {
                reflog.push(v);
            }
        }
        m.status = status.join("\n");
        m.reflog = reflog.join("\n");
        Some(m)
    }
}

// ---------------------------------------------------------------- reading (the coordinator)

/// The commit of the clone's work-in-progress ref as the coordinator last took it in (None: it has none, or the
/// repository has no coordinator on this machine). A file read: no git process, no network.
pub fn published_oid(ws: &Workspace) -> Option<String> {
    let coord = index(&data_dir_of(ws)).coordinator?;
    read_ref(&find_repo(&coord)?, &wip_ref(&ws.id))
}

/// Take a pushed state into the coordinator's repository: its copy of the clone's ref names `oid` (fetched from the
/// remote when the coordinator lacks the commit). Then readers see it without the network.
pub fn take_in(ws: &Workspace, oid: &str) -> bool {
    let ix = index(&data_dir_of(ws));
    let (Some(remote), Some(coord)) = (ix.remote, ix.coordinator) else { return false };
    let coord = PathBuf::from(coord);
    let r = wip_ref(&ws.id);
    if crate::git::has_object(&coord, &format!("{oid}^{{commit}}")) {
        return git_maybe(&coord, &["update-ref", &r, oid]).is_some();
    }
    fetch_ref(&coord, &remote, &r, oid) && find_repo(&coord).and_then(|c| read_ref(&c, &r)).as_deref() == Some(oid)
}

/// Take a clone's latest pushed state into the coordinator's repository, from the shared remote (one fetch of its
/// work-in-progress ref): what the coordinator does for a clone on another machine, whose publishing process can't
/// reach the coordinator's repository. The commit it now names (None: the remote has none, or the fetch failed; the
/// state taken in before stays).
pub fn take_in_latest(ws: &Workspace) -> Option<String> {
    let ix = index(&data_dir_of(ws));
    let (remote, coord) = (ix.remote?, PathBuf::from(ix.coordinator?));
    let r = wip_ref(&ws.id);
    let spec = format!("+{r}:{r}");
    let o = RunOpts { env: vec![], timeout: Some(Duration::from_secs(30)), input: None };
    let fetched = git_run(&coord, &["fetch", "-q", "--no-tags", "--no-write-fetch-head", &remote, &spec], &o).ok().is_some_and(|x| x.code == 0);
    let oid = read_ref(&find_repo(&coord)?, &r)?;
    if fetched {
        warm_cache(&coord, &oid);
    }
    Some(oid)
}

fn metas() -> &'static Mutex<HashMap<String, Meta>> {
    static M: OnceLock<Mutex<HashMap<String, Meta>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

// ---- the read cache: what a commit holds never changes, so a read is kept in a file

/// The read cache of the coordinator's repository at `coord` (`<git common dir>/mascc-cache`): a file per (commit,
/// path) read, holding what it read. A hook reads a peer clone's files from there, without starting git; the clone's
/// background process fills it when it publishes (its changed files and its meta), and the first reader of another
/// file fills that. Entries not used for a day are removed by the background process ([`prune_cache`]).
fn cache_dir(coord: &Path) -> Option<PathBuf> {
    Some(find_repo(coord)?.common_dir.join("mascc-cache"))
}

fn cache_file(dir: &Path, commit: &str, path: &str) -> PathBuf {
    dir.join(mascc_stig_core::home::sha1_hex(format!("{commit}\0{path}").as_bytes()))
}

/// The cached read of `path` in `commit` (`""`: the commit object itself): Some(Some(bytes)), Some(None) (it has no
/// such file), or None (not cached).
fn cached(dir: &Path, commit: &str, path: &str) -> Option<Option<Vec<u8>>> {
    let b = fs::read(cache_file(dir, commit, path)).ok()?;
    match b.first() {
        Some(b'F') => Some(Some(b[1..].to_vec())),
        Some(b'N') => Some(None),
        _ => None,
    }
}

fn cache_put(dir: &Path, commit: &str, path: &str, v: Option<&[u8]>) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let f = cache_file(dir, commit, path);
    let tmp = f.with_extension(format!("{}.tmp", std::process::id()));
    let mut b = Vec::with_capacity(v.map_or(1, |x| x.len() + 1));
    match v {
        Some(x) => {
            b.push(b'F');
            b.extend_from_slice(x);
        }
        None => b.push(b'N'),
    }
    if fs::write(&tmp, &b).is_ok() && fs::rename(&tmp, &f).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// `path` in `commit` (`""`: the commit object), from the cache, else through the process's one `git cat-file
/// --batch` (then cached). None: no such object, or a tree.
fn read_object(coord: &Path, dir: Option<&Path>, commit: &str, path: &str) -> Option<Vec<u8>> {
    if let Some(hit) = dir.and_then(|d| cached(d, commit, path)) {
        return hit;
    }
    let spec = if path.is_empty() { commit.to_string() } else { format!("{commit}:{path}") };
    let want = if path.is_empty() { "commit" } else { "blob" };
    let got = crate::batch::object(coord, &spec);
    let v = match &got {
        Some((ty, b)) if ty == want => Some(b.clone()),
        _ => None,
    };
    // A missing answer is cached only when git could be asked (an object that isn't there; not a failure to start git).
    if let (Some(d), true) = (dir, v.is_some() || crate::batch::object(coord, commit).is_some()) {
        cache_put(d, commit, path, v.as_deref());
    }
    v
}

/// The paths a short status names (both sides of a rename): the files of a clone's state that differ from its HEAD.
fn changed_paths(status: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    for l in status.lines().filter(|l| l.len() > 3) {
        let rest = &l[3..];
        match rest.split_once(" -> ") {
            Some((a, b)) => {
                out.insert(a.to_string());
                out.insert(b.to_string());
            }
            None => {
                out.insert(rest.to_string());
            }
        }
    }
    out
}

/// Remove the cache entries not used for a day (by modification time; a read does not refresh it, so this also bounds
/// how long an entry lives).
pub fn prune_cache(coord: &Path) {
    let Some(dir) = cache_dir(coord) else { return };
    let Ok(rd) = fs::read_dir(&dir) else { return };
    for e in rd.flatten() {
        if e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(24 * 3600)) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Fill the cache with what readers of a newly taken in state will ask for: its meta and its changed files.
fn warm_cache(coord: &Path, oid: &str) {
    let Some(dir) = cache_dir(coord) else { return };
    let Some(m) = meta_of(coord, oid) else { return };
    for p in changed_paths(&m.status) {
        read_object(coord, Some(&dir), oid, &p);
    }
}

/// The meta of a work-in-progress commit (commits don't change: kept by id, in the process and in the read cache).
fn meta_of(cwd: &Path, oid: &str) -> Option<Meta> {
    if let Some(m) = metas().lock().unwrap_or_else(|e| e.into_inner()).get(oid) {
        return Some(m.clone());
    }
    let raw = read_object(cwd, cache_dir(cwd).as_deref(), oid, "")?;
    let msg = String::from_utf8_lossy(&raw);
    let body = msg.split_once("\n\n").map(|(_, b)| b).unwrap_or("");
    let m = Meta::parse(body)?;
    metas().lock().unwrap_or_else(|e| e.into_inner()).insert(oid.to_string(), m.clone());
    Some(m)
}

/// The clone's last published state, in the coordinator's repository (as the last push took it in). None: it has
/// published nothing, or the repository has no coordinator on this machine.
pub fn current(ws: &Workspace) -> Option<WipContent> {
    let coord = PathBuf::from(index(&data_dir_of(ws)).coordinator?);
    let oid = read_ref(&find_repo(&coord)?, &wip_ref(&ws.id))?;
    let meta = meta_of(&coord, &oid)?;
    mirror_branch(&coord, ws, &meta);
    let changed = changed_paths(&meta.status);
    Some(WipContent { cache: cache_dir(&coord), cwd: coord, wip: oid, meta, at: format!("clone {}", ws.locator), changed })
}

/// A published state whose commit `oid` the coordinator's repository at `coord` has (a workspace of another kind that
/// publishes the same way: `crate::attached`). `at` names the workspace in messages. None: not such a commit.
pub fn content_at(coord: &Path, oid: &str, at: &str) -> Option<WipContent> {
    let meta = meta_of(coord, oid)?;
    let changed = changed_paths(&meta.status);
    Some(WipContent { cache: cache_dir(coord), cwd: coord.to_path_buf(), wip: oid.to_string(), meta, at: at.to_string(), changed })
}

/// The clone's branch, as published, into the coordinator's `refs/heads/<branch>`: where a landing finds a work's
/// commits. Not the target, and not a branch a checkout of the coordinator has checked out.
///
/// Never backwards over commits that came from elsewhere: the branch is moved only when its commit is in the
/// published HEAD's history (a fast-forward), or is one the clone's own branch has been at (its published reflog: the
/// clone amended, rebased or reset its branch, so nothing it lacks is anyone else's). Else (someone fetched or pushed
/// there a commit the published state lacks: the clone's newer commit before it published it, or another one) the
/// branch is left, and `errors.log` says so, once per (branch commit, published HEAD).
fn mirror_branch(coord: &Path, ws: &Workspace, meta: &Meta) {
    let (Some(b), Some(h)) = (&meta.branch, &meta.head) else { return };
    if meta.target.as_deref() == Some(b.as_str()) {
        return;
    }
    let Some(repo) = find_repo(coord) else { return };
    let refname = format!("refs/heads/{b}");
    let now = read_ref(&repo, &refname);
    if now.as_deref() == Some(h.as_str()) {
        return;
    }
    let checked_out = list_worktrees(&repo.common_dir).iter().any(|root| find_repo(root).is_some_and(|r| read_head(&r).branch.as_deref() == Some(b.as_str())));
    if checked_out {
        return;
    }
    if let Some(at) = &now {
        // Decided before (a branch left behind stays so until one of the two moves): no git process for it.
        let marker = cache_dir(coord).map(|d| cache_file(&d, &format!("mirror\0{b}\0{at}"), h));
        if marker.as_ref().is_some_and(|m| m.exists()) {
            return;
        }
        let own = meta.reflog.lines().filter_map(|l| l.split('\t').next()).any(|o| o == at);
        if !own && !is_ancestor(coord, at, h) {
            if let Some(m) = marker {
                let _ = fs::create_dir_all(m.parent().unwrap_or(Path::new(".")));
                let _ = fs::write(&m, b"N");
            }
            let short = |o: &str| o[..o.len().min(10)].to_string();
            mascc_stig_core::home::log_error(
                Some(&data_dir_of(ws)),
                &format!(
                    "the main checkout's {b} is at {0}, which the clone {1}'s published state (HEAD {2}) does not contain: it is left there, not moved back to {2} (mascc mirrors a clone's branch there only forward, so commits fetched or pushed there are kept); a landing of the clone's work lands {b} as it is there. To take the clone's branch as published instead: git update-ref {refname} {h} {at}",
                    short(at),
                    ws.locator,
                    short(h)
                ),
            );
            return;
        }
    }
    // With the clone's reflog message for it ("commit: …"): the coordinator's reflog of the branch then says, as a
    // worktree's would, which commits were the work's own. Compare-and-swap from the commit read: a fetch into the
    // branch meanwhile is not overwritten.
    let subject = meta.reflog.lines().next().and_then(|l| l.splitn(3, '\t').nth(2)).filter(|s| !s.is_empty()).unwrap_or("mascc: the clone's branch, as published");
    let _ = git_maybe(coord, &["update-ref", "-m", subject, &refname, h, now.as_deref().unwrap_or("")]);
}

/// A clone's published state, read in the coordinator's repository.
#[derive(Debug, Clone)]
pub struct WipContent {
    /// The coordinator's checkout (git runs there).
    pub cwd: PathBuf,
    /// The work-in-progress commit.
    pub wip: String,
    pub meta: Meta,
    /// The workspace, for messages (`clone <locator>`).
    pub at: String,
    /// The coordinator's read cache.
    cache: Option<PathBuf>,
    /// The files that differ from its HEAD (from its status).
    changed: std::collections::HashSet<String>,
}

impl Content for WipContent {
    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, ContentError> {
        // A file it didn't change is its HEAD's: read (and cached) there, so it is read once per HEAD, not once per
        // published state. Without git when the cache has it.
        let commit = match &self.meta.head {
            Some(h) if !self.changed.contains(path) => h.as_str(),
            _ => self.wip.as_str(),
        };
        Ok(read_object(&self.cwd, self.cache.as_deref(), commit, path))
    }

    fn describe(&self) -> String {
        format!("{} (published as {})", self.at, &self.wip[..self.wip.len().min(10)])
    }

    fn head(&self) -> Option<String> {
        self.meta.head.clone()
    }

    fn branch(&self) -> Option<String> {
        self.meta.branch.clone()
    }

    fn branch_reflog(&self) -> Option<String> {
        Some(self.meta.reflog.clone())
    }

    fn base(&self, target_tip: &str, head: Option<&str>) -> Option<String> {
        let m = &self.meta;
        let at = if m.rebasing || !m.merging.is_empty() { m.head.clone() } else { None }.or_else(|| head.map(str::to_string)).or_else(|| m.head.clone())?;
        if !m.merging.is_empty() {
            let mut args = vec!["merge-base".to_string(), target_tip.to_string(), at.clone()];
            args.extend(m.merging.iter().cloned());
            return git_maybe(&self.cwd, &args).or_else(|| merge_base(&self.cwd, target_tip, &at));
        }
        merge_base(&self.cwd, target_tip, &at)
    }

    fn changed_since(&self, commit: &str) -> Vec<String> {
        let mut out: Vec<String> = git_maybe(&self.cwd, &["diff", "--no-renames", "--name-only", commit, &self.wip])
            .map(|o| o.lines().filter(|l| !l.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        sort_js(&mut out);
        out.dedup();
        out
    }

    fn hunks_since(&self, commit: &str, path: &str) -> Vec<Hunk> {
        diff_hunks(&self.cwd, commit, &self.wip, path)
    }

    fn all_hunks_since(&self, commit: &str) -> Option<HashMap<String, Vec<Hunk>>> {
        whole_diff(&self.cwd, &[commit, &self.wip])
    }

    fn list_files(&self, under: &str) -> Option<Vec<String>> {
        let mut args = vec!["ls-tree", "-r", "--name-only", "--full-tree", self.wip.as_str()];
        if !under.is_empty() {
            args.push("--");
            args.push(under);
        }
        Some(git_maybe(&self.cwd, &args)?.lines().filter(|f| !f.is_empty()).map(str::to_string).collect())
    }

    fn grep(&self, pattern: &str, ignore_case: bool, pathspecs: &[String]) -> Option<Vec<String>> {
        let mut args: Vec<String> = vec!["grep".into(), "-l".into(), "-I".into(), "--no-color".into()];
        if ignore_case {
            args.push("-i".into());
        }
        args.extend(["-P".into(), "-e".into(), pattern.into(), self.wip.clone(), "--".into()]);
        args.extend(pathspecs.iter().cloned());
        let prefix = format!("{}:", self.wip);
        match git(&self.cwd, &args) {
            Ok(out) => Some(out.lines().filter(|l| !l.is_empty()).map(|l| l.strip_prefix(&prefix).unwrap_or(l).to_string()).collect()),
            Err(e) if e.code == Some(1) => Some(vec![]),
            Err(_) => None,
        }
    }

    fn snapshot(&self) -> Option<String> {
        if self.meta.status.is_empty() {
            return self.meta.head.clone();
        }
        Some(self.wip.clone())
    }

    fn status(&self) -> Option<String> {
        Some(self.meta.status.clone())
    }
}

// ---------------------------------------------------------------- publishing (the clone)

/// What the clone published last (`<git dir>/mascc-wip`): when its last push started, the commit, a fingerprint of
/// the state, and when the last publish that found the state unchanged started (a request made before that is served).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Last {
    at_ms: i64,
    oid: String,
    fingerprint: String,
    checked_ms: i64,
}

fn read_last(git_dir: &Path) -> Last {
    let t = fs::read_to_string(git_dir.join("mascc-wip")).unwrap_or_default();
    let mut it = t.split_whitespace();
    let at_ms = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    Last {
        at_ms,
        oid: it.next().unwrap_or_default().to_string(),
        fingerprint: it.next().unwrap_or_default().to_string(),
        checked_ms: it.next().and_then(|v| v.parse().ok()).unwrap_or(at_ms),
    }
}

fn write_last(git_dir: &Path, l: &Last) {
    let tmp = git_dir.join(format!("mascc-wip.{}.tmp", std::process::id()));
    if fs::write(&tmp, format!("{} {} {} {}\n", l.at_ms, l.oid, l.fingerprint, l.checked_ms)).is_ok() {
        let _ = fs::rename(&tmp, git_dir.join("mascc-wip"));
    }
}

/// When the last publish of the clone whose git dir is `git_dir` started (pushed or found unchanged).
pub fn last_checked(git_dir: &Path) -> i64 {
    read_last(git_dir).checked_ms
}

/// The commit the clone pushed last (None: never).
pub fn last_oid(git_dir: &Path) -> Option<String> {
    Some(read_last(git_dir).oid).filter(|o| !o.is_empty())
}

/// When the last push started (0: never), and so when the next may.
pub fn last_pushed(git_dir: &Path) -> i64 {
    read_last(git_dir).at_ms
}

/// How long publishing may take to read the working tree (each of its git steps), unless the process says otherwise
/// ([`set_timeout`]).
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(30);

static TIMEOUT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long this process's publishing may take to read the working tree: a hook sets a few seconds, so that a clean
/// filter that never ends, or a huge tree, does not hold the agent (past it, the state is not published at this
/// event; the next one tries again).
pub fn set_timeout(t: Duration) {
    TIMEOUT_MS.store(t.as_millis().max(1) as u64, std::sync::atomic::Ordering::Relaxed);
}

/// How long each git step of a publish may take ([`set_timeout`]).
pub(crate) fn publish_timeout() -> Duration {
    timeout()
}

fn timeout() -> Duration {
    match TIMEOUT_MS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => PUBLISH_TIMEOUT,
        ms => Duration::from_millis(ms),
    }
}

/// The working tree as `git add -A` would stage it, from a copy of the index (the clone's own index is untouched).
pub(crate) fn working_tree(root: &str, git_dir: &Path) -> Option<String> {
    let tmp = tempfile::Builder::new().prefix("mascc-wip-").tempdir().ok()?;
    let index = tmp.path().join("index");
    let real = git_dir.join("index");
    if real.exists() {
        crate::git::copy_index_keeping_time(&real, &index).ok()?;
    }
    let o = RunOpts { env: vec![("GIT_INDEX_FILE", index.as_os_str())], timeout: Some(timeout()), input: None };
    let ok = |args: &[&str]| git_run(root, args, &o).ok().filter(|r| r.code == 0);
    ok(&["add", "-A", "--", "."])?;
    let tree = ok(&["write-tree"])?.out.trim().to_string();
    (!tree.is_empty()).then_some(tree)
}

/// How long a publish waits for another process's publish of the same clone (one push at a time).
const PUBLISH_LOCK_WAIT: Duration = Duration::from_secs(60);

/// Publish the clone's current state (see the module's notes): by the clone's own processes, on its machine.
/// `interval_ms` 0: now, waiting for it. Otherwise (the hook after a write) the clone's background process is asked to
/// publish within the interval, and this returns at once (`Later`); a process that can't start one (not the mascc
/// binary) publishes now if the interval is over, else at its next write.
pub fn publish(ws: &Workspace, interval_ms: i64) -> Published {
    let (root, repo) = match clone_here(ws) {
        Ok(x) => x,
        Err(e) => return Published::Failed(e),
    };
    if interval_ms <= 0 {
        return publish_now(ws);
    }
    let now = mascc_stig_core::clock::wall_ms();
    let in_ms = (last_pushed(&repo.git_dir) + interval_ms - now).max(0);
    background::request(&repo.git_dir, Job::Publish, "");
    if background::ensure(&root, &repo.git_dir) {
        return Published::Later { in_ms };
    }
    if in_ms > 0 {
        return Published::Later { in_ms };
    }
    publish_now(ws)
}

/// The clone's directory and repository, when `ws` is a clone on this machine.
fn clone_here(ws: &Workspace) -> Result<(String, crate::gitinfo::RepoInfo), String> {
    // A clone joined to a coordinator on another machine is on the machine its config names: its own processes (its
    // hook, its forwarding process, an SDK program) publish it, whatever `MASCC_MACHINE` says.
    let joined = super::joined::joined_at(Path::new(&ws.locator)).is_some_and(|j| j.workspace.id == ws.id);
    if !ws.is_here() && !joined {
        return Err(format!("the clone is on machine {}, not on this one", ws.machine));
    }
    let root = ws.locator.as_str();
    let Some(repo) = find_repo(root) else { return Err(format!("{root} is not a git checkout")) };
    if config_of(&repo).is_none_or(|c| c.workspace != ws.id) {
        return Err(format!("{root} is not the clone {}", ws.id));
    }
    Ok((root.to_string(), repo))
}

/// Publish the clone's current state now (one publish of the clone at a time: this waits for another's), and take
/// it into the coordinator.
pub fn publish_now(ws: &Workspace) -> Published {
    let (_, repo) = match clone_here(ws) {
        Ok(x) => x,
        Err(e) => return Published::Failed(e),
    };
    let Some(_one) = Flock::take(&repo.git_dir.join("mascc-publish.lock"), PUBLISH_LOCK_WAIT) else {
        return Published::Failed("another process held the clone's publish lock for too long".into());
    };
    push_state(ws)
}

/// Read the state, and push it unless it is the one pushed last (the caller holds the publish lock).
fn push_state(ws: &Workspace) -> Published {
    let (root, repo) = match clone_here(ws) {
        Ok(x) => x,
        Err(e) => return Published::Failed(e),
    };
    let root = root.as_str();
    let Some(cfg) = config_of(&repo) else { return Published::Failed(format!("{root} is not a clone")) };
    // Requests made from here on are not served by this publish: it may not see their writes.
    let started = mascc_stig_core::clock::wall_ms();
    let head = read_head(&repo);
    let op = worktree_op(root);
    let Some(status) = files::worktree_changes(root) else { return Published::Failed("git status failed".into()) };
    let Some(tree) = working_tree(root, &repo.git_dir) else { return Published::Failed("could not write the working tree".into()) };
    let meta = Meta {
        head: head.commit.clone(),
        branch: head.branch.clone(),
        target: cfg.target.clone(),
        merging: op.merging.clone(),
        rebasing: op.rebasing,
        busy: in_progress_op(&repo.git_dir).map(str::to_string),
        status,
        reflog: head.branch.as_deref().and_then(|b| git_maybe(root, &["reflog", "show", "-n", "200", "--date=unix", "--format=%H%x09%gd%x09%gs", &format!("refs/heads/{b}")])).unwrap_or_default(),
    };
    let message = meta.message(&ws.id);
    let fingerprint = mascc_stig_core::home::sha1_hex(format!("{tree}\n{message}").as_bytes());
    let last = read_last(&repo.git_dir);
    if last.fingerprint == fingerprint && !last.oid.is_empty() {
        // The coordinator may lack it (a push whose taking in failed): take it in again.
        if published_oid(ws).as_deref() != Some(last.oid.as_str()) {
            take_in(ws, &last.oid);
        }
        write_last(&repo.git_dir, &Last { checked_ms: started, ..last });
        return Published::Unchanged;
    }
    let parents: Vec<&str> = head.commit.as_deref().into_iter().collect();
    let Some(oid) = analysis_commit(root, &tree, &parents, &message) else { return Published::Failed("git commit-tree failed".into()) };
    let o = RunOpts { env: vec![], timeout: Some(Duration::from_secs(60)), input: None };
    let spec = format!("+{oid}:{}", wip_ref(&ws.id));
    match git_run(root, &["push", "-q", "--no-verify", "origin", &spec], &o) {
        Ok(r) if r.code == 0 => {}
        Ok(r) => return Published::Failed(format!("git push: {}", r.err)),
        Err(e) => return Published::Failed(format!("git push: {e}")),
    }
    write_last(&repo.git_dir, &Last { at_ms: started, oid: oid.clone(), fingerprint, checked_ms: started });
    // On one machine the coordinator is here: it takes the state in now, so readers see it without the network (nor
    // git: its meta and changed files are in the read cache).
    if take_in(ws, &oid) {
        if let Some(coord) = index(&data_dir_of(ws)).coordinator {
            warm_cache(Path::new(&coord), &oid);
        }
    }
    Published::Pushed { id: oid }
}

// ---------------------------------------------------------------- publishing from sent content (the coordinator)

/// A clone's state as a client sends it (the gRPC `Publish`; spec/grpc.md "Publishing without the mascc binary"): a
/// machine with git and an SDK, and no mascc binary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SentState {
    pub head: String,
    pub branch: Option<String>,
    /// A git bundle of the commits the coordinator may lack.
    pub bundle: Option<Vec<u8>>,
    /// Every file that differs from HEAD; `content` None: deleted.
    pub files: Vec<SentFile>,
    pub merging: Vec<String>,
    pub rebasing: bool,
    pub busy: Option<String>,
    pub reflog: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SentFile {
    pub path: String,
    pub content: Option<Vec<u8>>,
    pub executable: bool,
}

/// A path a client may name: relative, with `/`, nothing outside the tree, nothing of git's.
fn sent_path_ok(p: &str) -> bool {
    !p.is_empty() && !p.starts_with('/') && !p.contains('\0') && !p.contains('\\') && p.split('/').all(|c| !c.is_empty() && c != "." && c != ".." && !c.eq_ignore_ascii_case(".git"))
}

/// Publish a clone's state from what its client sent, on the coordinator: take the bundle's commits in, build the
/// work-in-progress commit as the clone's own publishing would (HEAD's tree with the sent files, the same message and
/// fixed dates: the same state is the same commit), point the coordinator's ref at it, and push it to the shared remote
/// (where the coordinator reads the clone's latest state from). The commit, or why not.
pub fn publish_sent(ws: &Workspace, target: Option<&str>, s: &SentState) -> Result<String, String> {
    let ix = index(&data_dir_of(ws));
    let (Some(remote), Some(coord)) = (ix.remote, ix.coordinator) else { return Err("the repository has no shared remote here".into()) };
    let coord = PathBuf::from(coord);
    let at = coord.to_string_lossy().into_owned();
    let long = RunOpts { env: vec![], timeout: Some(Duration::from_secs(60)), input: None };
    if !s.head.chars().all(|c| c.is_ascii_hexdigit()) || s.head.len() < 40 {
        return Err(format!("`head` is not a commit id: {}", s.head));
    }
    if let Some(b) = s.bundle.as_ref().filter(|b| !b.is_empty()) {
        let tmp = tempfile::Builder::new().prefix("mascc-bundle-").tempdir().map_err(|e| e.to_string())?;
        let file = tmp.path().join("state.bundle");
        fs::write(&file, b).map_err(|e| e.to_string())?;
        let r = git_run(&at, &["bundle", "unbundle", &file.to_string_lossy()], &long).map_err(|e| e.to_string())?;
        if r.code != 0 {
            return Err(format!("the bundle: {}", r.err.trim()));
        }
    }
    if !crate::git::has_object(&coord, &format!("{}^{{commit}}", s.head)) {
        return Err(format!("the coordinator lacks the commit {}: send the commits it lacks (`bundle`)", s.head));
    }
    let tmp = tempfile::Builder::new().prefix("mascc-wip-").tempdir().map_err(|e| e.to_string())?;
    let index_file = tmp.path().join("index");
    let mut o = RunOpts { env: vec![("GIT_INDEX_FILE", index_file.as_os_str())], timeout: Some(Duration::from_secs(60)), input: None };
    let ok = |args: &[&str], o: &RunOpts| -> Result<String, String> {
        match git_run(&at, args, o) {
            Ok(r) if r.code == 0 => Ok(r.out),
            Ok(r) => Err(format!("git {}: {}", args.first().copied().unwrap_or(""), r.err.trim())),
            Err(e) => Err(format!("git {}: {e}", args.first().copied().unwrap_or(""))),
        }
    };
    ok(&["read-tree", &s.head], &o)?;
    let mut status: Vec<String> = Vec::new();
    for f in &s.files {
        if !sent_path_ok(&f.path) {
            return Err(format!("not a path of the clone: {}", f.path));
        }
        let in_head = crate::git::has_object(&coord, &format!("{}:{}", s.head, f.path));
        match &f.content {
            Some(bytes) => {
                o.input = Some(bytes);
                let blob = ok(&["hash-object", "-w", "--stdin"], &o)?.trim().to_string();
                o.input = None;
                let mode = if f.executable { "100755" } else { "100644" };
                ok(&["update-index", "--add", "--cacheinfo", &format!("{mode},{blob},{}", f.path)], &o)?;
                status.push(format!("{} {}", if in_head { " M" } else { "??" }, f.path));
            }
            None => {
                ok(&["update-index", "--force-remove", "--", &f.path], &o)?;
                status.push(format!(" D {}", f.path));
            }
        }
    }
    let tree = ok(&["write-tree"], &o)?.trim().to_string();
    let meta = Meta {
        head: Some(s.head.clone()),
        branch: s.branch.clone(),
        target: target.map(str::to_string),
        merging: s.merging.clone(),
        rebasing: s.rebasing,
        busy: s.busy.clone(),
        status: status.join("\n"),
        reflog: s.reflog.clone(),
    };
    let oid = analysis_commit(&at, &tree, &[s.head.as_str()], &meta.message(&ws.id)).ok_or("git commit-tree failed")?;
    let r = wip_ref(&ws.id);
    ok(&["update-ref", &r, &oid], &long)?;
    ok(&["push", "-q", "--no-verify", &remote, &format!("+{oid}:{r}")], &long)?;
    warm_cache(&coord, &oid);
    Ok(oid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sent_path_stays_in_the_tree() {
        for p in ["a.py", "src/a.py", ".mascc/policy.json"] {
            assert!(sent_path_ok(p), "{p}");
        }
        for p in ["", "/etc/passwd", "../x", "a/../b", ".git/config", "a//b", "a/./b", "x/.GIT/y"] {
            assert!(!sent_path_ok(p), "{p}");
        }
    }

    #[test]
    fn the_changed_paths_of_a_status_and_the_read_cache() {
        let c = changed_paths(" M src/app.py\n?? new.py\nR  old.py -> moved.py\n D gone.py");
        for p in ["src/app.py", "new.py", "old.py", "moved.py", "gone.py"] {
            assert!(c.contains(p), "{p}");
        }
        assert_eq!(c.len(), 5);
        let d = tempfile::tempdir().unwrap();
        assert_eq!(cached(d.path(), "c1", "a.py"), None, "not cached");
        cache_put(d.path(), "c1", "a.py", Some(b"x = 1\n"));
        cache_put(d.path(), "c1", "b.py", None);
        assert_eq!(cached(d.path(), "c1", "a.py"), Some(Some(b"x = 1\n".to_vec())));
        assert_eq!(cached(d.path(), "c1", "b.py"), Some(None), "it has no such file");
        assert_eq!(cached(d.path(), "c2", "a.py"), None, "another commit");
    }

    #[test]
    fn the_meta_survives_its_message() {
        let m = Meta {
            head: Some("a".repeat(40)),
            branch: Some("feature".into()),
            target: Some("main".into()),
            merging: vec!["b".repeat(40)],
            rebasing: false,
            busy: Some("a merge".into()),
            status: " M src/app.py\n?? new.py".into(),
            reflog: format!("{}\trefs/heads/feature@{{1700000000}}\tcommit: one", "c".repeat(40)),
        };
        assert_eq!(Meta::parse(&m.message("ws-1")), Some(m.clone()));
        let empty = Meta::default();
        assert_eq!(Meta::parse(&empty.message("ws-1")), Some(empty));
        assert_eq!(Meta::parse("a commit"), None);
    }
}
