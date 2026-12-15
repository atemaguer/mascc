//! The `attached` kind of workspace: a directory another program manages (an orchestrator's own checkout, rebuilt at
//! each attempt, with its own `.git` that is not the repository's), whose files are the repository at a **base**
//! commit plus the agent's edits. mascc writes nothing in it: no hooks, no refs, no files, never its `.git`.
//!
//! - **Identity**: one workspace per task: `ws-` and 16 hex digits of the SHA-1 of `attached\n<machine>\n<task key>`
//!   ([`id_for`]). Attaching the task again (the next attempt, in a new directory, maybe from a new base) is the same
//!   workspace with its locator moved: its open work, its recorded reads and writes (workspace-relative paths) and the
//!   id the host passes to the hook (`MASCC_WORKSPACE`) stay valid.
//! - **Its git**: a private git dir in the state directory (`<state dir>/attached/<id>/`: `HEAD` the base, its own
//!   `index`, `commondir` the repository's common dir, and `mascc-attached.json`). mascc runs git for the directory with
//!   that git dir and the directory as its work tree ([`crate::gitinfo::register_overlay`]), so it reads as a worktree of
//!   the repository at the base, sharing its objects and refs.
//! - **Content**: the directory's files while it is there; after the agent's writes the hook publishes its state as a
//!   commit (as a clone does, [`crate::clone::wip`]: [`publish`]), and when the directory is gone (the host parked or
//!   deleted it) that commit is the work's content. What names it is in the private git dir ([`PUBLISHED_FILE`]), never
//!   a ref of the repository: the operator's `git log --all`, `for-each-ref` and `push --mirror` don't see it. Its
//!   objects are in the repository's object store, in a pack of their own kept by a `.keep` file, which `git gc` and
//!   `git repack` never delete or repack, whatever their prune expiry; it is replaced at each publish and removed with
//!   the attachment.
//! - **Sync**: never: the host manages the files. **Land**: only the host lands; it tells mascc (`land --record`).
//! - **Liveness**: the attachment (its private git dir), not the directory: a removed directory does not end the work.
//!   It ends with `land --record`, `abort`, or idle expiry (`lease.abandon_attached_after`).
//! - **No directory** (`--no-dir`, [`Attachment::no_dir`]): the agent works in a sandbox this machine can't read. The
//!   root is a path no git runs in (the sandbox's own, `--root`, or one under the private git dir), the private git
//!   dir has only `HEAD` (the base) and `commondir`, nothing is published, and the work's content is the state its host
//!   reports with its hook events ([`crate::hoststate`]).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use mascc_stig_core::workspace::{derive_id, this_machine, Content, Hold, Published, SkipReason, SyncOutcome, Target, Workspace, WorkspaceKind, ATTACHED};
use serde::{Deserialize, Serialize};

use crate::clone::wip::{self, wip_ref, Meta};
use crate::git::{analysis_commit, git_maybe, rev_parse, run as git_run, RunOpts};
use crate::gitinfo::{find_repo, read_ref, real_path_loose, register_overlay, unregister_overlay};

/// The directory of the state directory that holds the attachments' private git dirs.
pub const DIR: &str = "attached";

/// The root of an attachment with no directory and no `--root`: a path under its private git dir, never made.
pub const NO_DIR_ROOT: &str = "checkout";

/// The file in an attachment's private git dir that says what it is.
const META_FILE: &str = "mascc-attached.json";

/// The file in an attachment's private git dir that names its last published state ([`Publication`]).
pub const PUBLISHED_FILE: &str = "mascc-published";

/// The file in an attachment's private git dir that says a tool call may have written since its last publish: the hook
/// publishes at the session's next `PostToolBatch`, or at the next event of the workspace ([`mark_unpublished`]).
const UNPUBLISHED_FILE: &str = "mascc-unpublished";

/// One attachment: a task's host-managed directory, as `mascc workspace attach` recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    /// The workspace id ([`id_for`]).
    pub id: String,
    pub task: String,
    /// The directory, as a real path.
    pub root: String,
    /// The commit its files started from (the private HEAD).
    pub base: String,
    pub target: Option<String>,
    pub agent: Option<String>,
    /// What the work is (`--title`) and whom it works for (`--for`): how other agents' warnings name it.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, rename = "for")]
    pub for_whom: Option<String>,
    /// The key of the repository's state directory, its common dir, and a checkout of it (where mascc runs git for it).
    pub repository: String,
    pub common_dir: String,
    pub coordinator: String,
    pub machine: String,
    /// When it was (last) attached, epoch ms.
    pub attached_at: i64,
    /// Attached with no directory (`--no-dir`): its files are in a sandbox; `root` is where its agent sees them, a
    /// path mascc never reads, and its content is the state its host reports ([`crate::hoststate`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_dir: bool,
}

impl Attachment {
    /// The workspace it is.
    pub fn workspace(&self) -> Workspace {
        Workspace { id: self.id.clone(), repository: self.repository.clone(), kind: ATTACHED.into(), machine: self.machine.clone(), locator: self.root.clone() }
    }
}

/// The id of the attached workspace of `task` on `machine`.
pub fn id_for(machine: &str, task: &str) -> String {
    derive_id(ATTACHED, machine, task)
}

/// The private git dir of the attachment `id`.
pub fn git_dir(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join(DIR).join(id)
}

/// The state directory of a workspace's repository.
fn data_dir_of(ws: &Workspace) -> PathBuf {
    mascc_stig_core::home::repository_dir(&ws.repository)
}

/// The attachment `id` of the repository whose state directory is `data_dir` (None: not attached), its overlay
/// registered for this process when it is on this machine.
pub fn get(data_dir: &Path, id: &str) -> Option<Attachment> {
    let gd = git_dir(data_dir, id);
    let a: Attachment = serde_json::from_str(&fs::read_to_string(gd.join(META_FILE)).ok()?).ok()?;
    if a.machine == this_machine() {
        register_overlay(Path::new(&a.root), &gd, Path::new(&a.common_dir));
    }
    Some(a)
}

/// Every attachment of the repository whose state directory is `data_dir`, by id, their overlays registered.
pub fn list(data_dir: &Path) -> Vec<Attachment> {
    let Ok(rd) = fs::read_dir(data_dir.join(DIR)) else { return vec![] };
    let mut ids: Vec<String> = rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    ids.sort();
    ids.iter().filter_map(|id| get(data_dir, id)).collect()
}

/// The attachment of `ws` (None: not attached any more).
pub fn of(ws: &Workspace) -> Option<Attachment> {
    (ws.kind == ATTACHED).then(|| get(&data_dir_of(ws), &ws.id)).flatten()
}

/// What [`attach`] is asked to do.
#[derive(Debug, Clone)]
pub struct AttachRequest<'a> {
    /// The repository's state directory, its common dir, and a checkout of it (`RepoContext`).
    pub data_dir: &'a Path,
    pub common_dir: &'a Path,
    pub coordinator: &'a Path,
    /// The roots of the repository's own workspaces on this machine: a directory among them is not a host's.
    pub workspaces: &'a [PathBuf],
    pub dir: &'a Path,
    /// `dir` is not on this machine (`--no-dir`): the work's checkout in a sandbox, as its agent sees it.
    pub no_dir: bool,
    pub base: &'a str,
    pub task: &'a str,
    pub target: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub title: Option<&'a str>,
    pub for_whom: Option<&'a str>,
    pub now: i64,
    /// The workspace id (None: [`id_for`] this machine and the task): the id of the task's work another host began,
    /// which this attach continues (spec/distributed.md "A work's current host").
    pub id: Option<&'a str>,
}

/// The longest task key, in bytes.
pub const MAX_TASK_BYTES: usize = 1024;

/// Why `task` can't be a task key (None: it can): empty, longer than [`MAX_TASK_BYTES`], or with a control character.
pub fn task_problem(task: &str) -> Option<String> {
    if task.trim().is_empty() {
        return Some("--task must name the task (a non-empty key)".into());
    }
    if task.len() > MAX_TASK_BYTES {
        return Some(format!("--task is longer than {MAX_TASK_BYTES} bytes"));
    }
    task.chars().any(char::is_control).then(|| "--task has a control character".into())
}

/// A display label as given (`--title`, `--for`): one line, without control characters, at most 200 characters; None
/// when empty.
pub fn label(given: Option<&str>) -> Option<String> {
    let one: String = given?.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let one = one.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = one.chars().take(200).collect();
    (!cut.is_empty()).then(|| if one.chars().count() > 200 { format!("{cut}…") } else { cut })
}

/// How other agents' warnings name the attached work at `locator` besides its agent: `for Alice; "Move billing"`, `for
/// Alice`, `"Move billing"`, or None (no labels, or not an attached directory this process knows).
pub fn labels_at(locator: &str) -> Option<String> {
    let o = crate::gitinfo::overlay_of(locator)?;
    let a: Attachment = serde_json::from_str(&fs::read_to_string(o.git_dir.join(META_FILE)).ok()?).ok()?;
    a.labels()
}

/// How messages name the attached work at `locator` where they would name a workspace and branch (never by its id or its
/// directory, which are the host's business): its labels, or `an attached work` when it has none. None: `locator` is not
/// an attached directory this process knows.
pub fn name_at(locator: &str) -> Option<String> {
    // Another host's workspace has no locator here: "" is no directory (not the current one).
    if locator.is_empty() {
        return None;
    }
    let o = crate::gitinfo::overlay_of(locator)?;
    let a: Attachment = serde_json::from_str(&fs::read_to_string(o.git_dir.join(META_FILE)).ok()?).ok()?;
    Some(a.labels().unwrap_or_else(|| "an attached work".into()))
}

/// The agent the attach of the attached work at `locator` gave (`--agent`). None: none was given, or `locator` is not an
/// attached directory this process knows.
pub fn agent_at(locator: &str) -> Option<String> {
    if locator.is_empty() {
        return None;
    }
    let o = crate::gitinfo::overlay_of(locator)?;
    let a: Attachment = serde_json::from_str(&fs::read_to_string(o.git_dir.join(META_FILE)).ok()?).ok()?;
    a.agent.filter(|a| !a.trim().is_empty())
}

/// How text for the people who run mascc (status, check, land, log) names the attached work at `locator`, where it
/// would name a workspace and branch: [`Attachment::display_name`]. None: `locator` is not an attached directory this
/// process knows.
pub fn display_at(locator: &str) -> Option<String> {
    let o = crate::gitinfo::overlay_of(locator)?;
    let a: Attachment = serde_json::from_str(&fs::read_to_string(o.git_dir.join(META_FILE)).ok()?).ok()?;
    Some(a.display_name())
}

/// [`Attachment::display_name`] from the labels themselves (`--agent`, `--title`, `--for`), as the store keeps them
/// under [`labels_key`] after the attachment closed.
pub fn display_name(agent: Option<&str>, title: Option<&str>, for_whom: Option<&str>) -> String {
    let labels = labels_of(title, for_whom);
    match (agent.filter(|a| !a.is_empty()), labels) {
        (Some(a), Some(l)) => format!("{a} ({l})"),
        (Some(a), None) => format!("{a} (an attached work)"),
        (None, Some(l)) => l,
        (None, None) => "an attached work".into(),
    }
}

/// The labels' words: `for Alice; "Move billing"`, `for Alice`, `"Move billing"`, or None.
pub fn labels_of(title: Option<&str>, for_whom: Option<&str>) -> Option<String> {
    match (for_whom, title) {
        (Some(f), Some(t)) => Some(format!("for {f}; \"{t}\"")),
        (Some(f), None) => Some(format!("for {f}")),
        (None, Some(t)) => Some(format!("\"{t}\"")),
        (None, None) => None,
    }
}

/// The `meta` key the store keeps an attached workspace's labels under (`{"agent", "title", "for"}`), for the messages
/// the store writes itself (mascc-stig-store `lease::work_name`).
pub fn labels_key(id: &str) -> String {
    format!("attached-labels:{id}")
}

impl Attachment {
    /// See [`labels_at`].
    pub fn labels(&self) -> Option<String> {
        labels_of(self.title.as_deref(), self.for_whom.as_deref())
    }

    /// How text for people names the work: its agent and labels as warnings name it (`Builder (for Ada; "Add a
    /// glossary")`), never its directory, workspace id or branch, which are the host's business and change at each
    /// attempt.
    pub fn display_name(&self) -> String {
        display_name(self.agent.as_deref(), self.title.as_deref(), self.for_whom.as_deref())
    }
}

/// What [`attach`] did: the attachment, and the one it replaced (the task's previous directory and base), if any.
#[derive(Debug, Clone)]
pub struct Attached {
    pub attachment: Attachment,
    pub previous: Option<Attachment>,
    /// Another task's attachment of the same directory, which this attach closed.
    pub replaced: Option<Attachment>,
}

/// Attach `dir` to the task: write (or move) its private git dir at the base, and its index from the base's tree. Writes
/// nothing in `dir`. Err: why not, for a person.
pub fn attach(r: &AttachRequest) -> Result<Attached, String> {
    if let Some(why) = task_problem(r.task) {
        return Err(why);
    }
    let task = r.task;
    if r.no_dir && !r.dir.is_absolute() {
        return Err(format!("--root {} is not an absolute path", r.dir.display()));
    }
    if !r.no_dir && !r.dir.is_dir() {
        return Err(format!("{} is not a directory", r.dir.display()));
    }
    let root = real_path_loose(r.dir);
    let ours = r.workspaces.iter().any(|w| root.starts_with(w) || w.starts_with(&root));
    if ours || root.starts_with(r.common_dir) {
        return Err(format!("{} is in (or holds) a workspace of the repository itself: attach a directory its host manages, outside the repository", root.display()));
    }
    let coord = r.coordinator.to_string_lossy().into_owned();
    let Some(base) = rev_parse(&coord, &format!("{}^{{commit}}", r.base)) else {
        return Err(format!("{} is not a commit of the repository (the base must be in its objects)", r.base));
    };
    let id = r.id.map(str::to_string).unwrap_or_else(|| id_for(this_machine(), task));
    let gd = git_dir(r.data_dir, &id);
    let previous = get(r.data_dir, &id);
    // Another task's attachment of the same directory gives it up: a directory is one workspace's.
    let mut replaced = None;
    for other in list(r.data_dir) {
        if other.id != id && Path::new(&other.root) == root {
            detach(r.data_dir, &other.id);
            replaced = Some(other);
        }
    }
    fs::create_dir_all(&gd).map_err(|e| format!("{}: {e}", gd.display()))?;
    let common = real_path_loose(r.common_dir);
    let write = |name: &str, text: &str| fs::write(gd.join(name), text).map_err(|e| format!("{}: {e}", gd.join(name).display()));
    write("commondir", &format!("{}\n", common.display()))?;
    write("HEAD", &format!("{base}\n"))?;
    if let Some(p) = &previous {
        unregister_overlay(&gd);
        if p.root != root.to_string_lossy() || p.base != base || p.no_dir != r.no_dir {
            let _ = fs::remove_file(gd.join("index"));
        }
        // A report of the earlier attempt is against its base: the next attempt reports again.
        if p.base != base || !r.no_dir {
            let _ = fs::remove_file(gd.join(crate::hoststate::STATE_FILE));
        }
    }
    register_overlay(&root, &gd, &common);
    let root_s = root.to_string_lossy().into_owned();
    let o = RunOpts { env: vec![], timeout: Some(std::time::Duration::from_secs(120)), input: None };
    if r.no_dir {
        // No index, no published state: what its host reports is its content.
        let _ = fs::remove_file(gd.join("index"));
        let _ = fs::remove_file(gd.join(PUBLISHED_FILE));
        for name in kept_packs_of_id(&common, &id) {
            remove_pack(&common, &name);
        }
    } else if !gd.join("index").exists() {
        match git_run(&root_s, &["read-tree", &base], &o) {
            Ok(x) if x.code == 0 => {}
            Ok(x) => return Err(format!("git read-tree {base}: {}", x.err)),
            Err(e) => return Err(format!("git read-tree {base}: {e}")),
        }
    }
    // Stat information for the files, so that reading the directory's changes hashes only the changed ones (exit 1
    // when some differ from the base: that is the work).
    if !r.no_dir {
        let _ = git_run(&root_s, &["update-index", "-q", "--refresh"], &o);
    }
    let a = Attachment {
        id: id.clone(),
        task: task.to_string(),
        root: root_s,
        base,
        target: r.target.map(str::to_string).or_else(|| previous.as_ref().and_then(|p| p.target.clone())),
        agent: r.agent.map(str::to_string).or_else(|| previous.as_ref().and_then(|p| p.agent.clone())),
        title: label(r.title).or_else(|| previous.as_ref().and_then(|p| p.title.clone())),
        for_whom: label(r.for_whom).or_else(|| previous.as_ref().and_then(|p| p.for_whom.clone())),
        repository: mascc_stig_core::home::repo_key(r.common_dir),
        common_dir: common.to_string_lossy().into_owned(),
        coordinator: coord,
        machine: this_machine().to_string(),
        attached_at: r.now,
        no_dir: r.no_dir,
    };
    let text = serde_json::to_string_pretty(&a).map_err(|e| e.to_string())?;
    write(META_FILE, &format!("{text}\n"))?;
    Ok(Attached { attachment: a, previous, replaced })
}

/// Close the attachment `id`: its private git dir and its published state are removed (its directory is the host's,
/// and untouched). Returns whether there was one.
pub fn detach(data_dir: &Path, id: &str) -> bool {
    let gd = git_dir(data_dir, id);
    let Some(a) = get(data_dir, id) else {
        let _ = fs::remove_dir_all(&gd);
        return false;
    };
    drop_legacy_ref(&a);
    for name in kept_packs_of(&a, None) {
        remove_pack(Path::new(&a.common_dir), &name);
    }
    unregister_overlay(&gd);
    let _ = fs::remove_dir_all(&gd);
    true
}

/// An attachment's last published state ([`PUBLISHED_FILE`], one line): the commit, what it was made of (its tree,
/// base and target: an equal state is not published again), and the kept pack that holds its objects.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Publication {
    commit: String,
    tree: String,
    base: String,
    target: String,
    pack: String,
}

/// The commit of the attachment's last published state (None: none published), for the sync to push.
pub fn published_commit(a: &Attachment) -> Option<String> {
    publication(&git_dir(&data_dir_of(&a.workspace()), &a.id)).map(|p| p.commit)
}

fn publication(gd: &Path) -> Option<Publication> {
    let text = fs::read_to_string(gd.join(PUBLISHED_FILE)).ok()?;
    let f: Vec<&str> = text.trim_end_matches('\n').split('\t').collect();
    match f.as_slice() {
        [commit, tree, base, target, pack] if !commit.is_empty() => Some(Publication {
            commit: commit.to_string(),
            tree: tree.to_string(),
            base: base.to_string(),
            target: target.to_string(),
            pack: pack.to_string(),
        }),
        _ => None,
    }
}

fn write_publication(gd: &Path, p: &Publication) -> std::io::Result<()> {
    let tmp = gd.join(format!("{PUBLISHED_FILE}.{}.tmp", std::process::id()));
    fs::write(&tmp, format!("{}\t{}\t{}\t{}\t{}\n", p.commit, p.tree, p.base, p.target, p.pack))?;
    fs::rename(&tmp, gd.join(PUBLISHED_FILE))
}

/// The state directory of the repository of `ws` (for [`crate::hoststate`]).
pub(crate) fn repository_dir_of(ws: &Workspace) -> PathBuf {
    data_dir_of(ws)
}

/// Say that a tool call may have written in the attachment's directory since its last publish (no git: a file).
pub fn mark_unpublished(a: &Attachment) {
    let _ = fs::write(git_dir(&data_dir_of(&a.workspace()), &a.id).join(UNPUBLISHED_FILE), "");
}

/// Has a tool call written since the attachment's last publish ([`mark_unpublished`])?
pub fn unpublished(a: &Attachment) -> bool {
    git_dir(&data_dir_of(&a.workspace()), &a.id).join(UNPUBLISHED_FILE).exists()
}

/// The ref an earlier mascc published attached work to, in the repository itself: removed (once) when the attachment
/// publishes or closes.
fn drop_legacy_ref(a: &Attachment) {
    let r = wip_ref(&a.id);
    if find_repo(&a.coordinator).and_then(|c| read_ref(&c, &r)).is_some() {
        let _ = git_maybe(&a.coordinator, &["update-ref", "-d", &r]);
    }
}

/// The objects of `commit` that `base` lacks, in a new pack of the repository's object store with a `.keep` file (git's
/// gc and repack leave a kept pack alone). Returns its name (`pack-<hash>`).
fn keep_pack(a: &Attachment, commit: &str) -> Option<String> {
    let dir = crate::git::object_dir(Path::new(&a.common_dir)).join("pack");
    let prefix = dir.join("pack");
    let input = format!("{commit}\n^{}\n", a.base);
    let o = RunOpts { env: vec![], timeout: Some(wip::publish_timeout()), input: Some(input.as_bytes()) };
    let out = git_run(&a.coordinator, &["pack-objects", "--revs", "-q", &prefix.to_string_lossy()], &o).ok().filter(|x| x.code == 0)?;
    let hash = out.out.trim();
    if hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let name = format!("pack-{hash}");
    fs::write(dir.join(format!("{name}.keep")), keep_text(a)).ok()?;
    Some(name)
}

/// What the `.keep` file of an attachment's pack says (git ignores it; mascc finds its packs by it).
fn keep_text(a: &Attachment) -> String {
    keep_text_of(&a.id)
}

fn keep_text_of(id: &str) -> String {
    format!("mascc: the published state of attached work {id}\n")
}

/// The kept packs of the attachment (by their `.keep` file's text), but `except`: what a publish that was cut short
/// (or raced) left, and what closing it removes.
fn kept_packs_of(a: &Attachment, except: Option<&str>) -> Vec<String> {
    kept_packs_in(Path::new(&a.common_dir), &keep_text(a), except)
}

/// The kept packs of the attachment `id` in the repository whose common dir is `common`.
fn kept_packs_of_id(common: &Path, id: &str) -> Vec<String> {
    kept_packs_in(common, &keep_text_of(id), None)
}

fn kept_packs_in(common: &Path, want: &str, except: Option<&str>) -> Vec<String> {
    let dir = crate::git::object_dir(common).join("pack");
    let Ok(rd) = fs::read_dir(&dir) else { return vec![] };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".keep")).map(str::to_string))
        .filter(|n| Some(n.as_str()) != except && fs::read_to_string(dir.join(format!("{n}.keep"))).is_ok_and(|t| t == want))
        .collect()
}

/// Remove the kept pack `name` (every file of it) from the repository whose common dir is `common_dir`.
fn remove_pack(common_dir: &Path, name: &str) {
    if !name.starts_with("pack-") || name.contains('/') {
        return;
    }
    let dir = crate::git::object_dir(common_dir).join("pack");
    // The .keep last: a pack without it is an ordinary pack (gc may take its objects), never a kept one without its pack.
    for ext in ["pack", "idx", "rev", "bitmap", "mtimes", "keep"] {
        let _ = fs::remove_file(dir.join(format!("{name}.{ext}")));
    }
}

/// Publish the attachment's current state (its directory's files over the base, as `git add -A` would stage them) as a
/// commit, so that it can be read when the directory is gone: named in the private git dir ([`PUBLISHED_FILE`]), its
/// objects in a kept pack of the repository. Now, in the caller's process: one machine, no network. An unchanged state
/// takes two git processes (stage, write the tree); a new one five.
pub fn publish(a: &Attachment) -> Published {
    if a.no_dir {
        return Published::Unchanged; // its host reports its state
    }
    if !Path::new(&a.root).is_dir() {
        return Published::Failed(format!("{} is gone", a.root));
    }
    let gd = git_dir(&data_dir_of(&a.workspace()), &a.id);
    // One publish of the attachment at a time (parallel calls' hooks): each replaces the last one's pack.
    let wait = wip::publish_timeout() * 2;
    crate::lock::with_file_lock(&gd.join("mascc-publish.lock"), wait, || publish_locked(a, &gd)).unwrap_or_else(|e| Published::Failed(format!("waiting for another publish: {e}")))
}

fn publish_locked(a: &Attachment, gd: &Path) -> Published {
    register_overlay(Path::new(&a.root), gd, Path::new(&a.common_dir));
    // Cleared first: a write after this point is published by the next publish.
    let _ = fs::remove_file(gd.join(UNPUBLISHED_FILE));
    drop_legacy_ref(a);
    let Some(tree) = wip::working_tree(&a.root, gd) else { return Published::Failed("could not write the directory's tree".into()) };
    let last = publication(gd);
    let target = a.target.clone().unwrap_or_default();
    if let Some(l) = last.filter(|l| l.tree == tree && l.base == a.base && l.target == target) {
        if crate::git::object_dir(Path::new(&a.common_dir)).join("pack").join(format!("{}.keep", l.pack)).exists() {
            return Published::Unchanged;
        }
    }
    let Some(status) = crate::git_worktree::files::worktree_changes(&a.root) else { return Published::Failed("git status failed".into()) };
    let meta = Meta { head: Some(a.base.clone()), branch: None, target: a.target.clone(), status, ..Default::default() };
    let Some(oid) = analysis_commit(&a.coordinator, &tree, &[&a.base], &meta.message(&a.id)) else { return Published::Failed("git commit-tree failed".into()) };
    let Some(pack) = keep_pack(a, &oid) else { return Published::Failed("git pack-objects failed".into()) };
    if let Err(e) = write_publication(gd, &Publication { commit: oid.clone(), tree, base: a.base.clone(), target, pack: pack.clone() }) {
        remove_pack(Path::new(&a.common_dir), &pack);
        return Published::Failed(format!("{}: {e}", gd.join(PUBLISHED_FILE).display()));
    }
    for old in kept_packs_of(a, Some(&pack)) {
        remove_pack(Path::new(&a.common_dir), &old);
    }
    Published::Pushed { id: oid }
}

/// What the work had in the directory before a tool call, as far as mascc knows: the tree of its last published state
/// of this base, else the base's tree. A write the hook saw no pre-image of is diffed against it.
pub fn known_tree(a: &Attachment) -> Option<String> {
    let gd = git_dir(&data_dir_of(&a.workspace()), &a.id);
    match publication(&gd).filter(|p| p.base == a.base) {
        Some(p) => Some(p.tree),
        None => git_maybe(&a.coordinator, &["rev-parse", "--verify", "--quiet", &format!("{}^{{tree}}", a.base)]).map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
    }
}

/// The directory's files (relative to it) whose content differs from `tree` ([`known_tree`]): changed, added or
/// removed, as a publish would stage them. None when git fails.
pub fn changed_since(a: &Attachment, tree: &str) -> Option<Vec<String>> {
    let gd = git_dir(&data_dir_of(&a.workspace()), &a.id);
    register_overlay(Path::new(&a.root), &gd, Path::new(&a.common_dir));
    let now = wip::working_tree(&a.root, &gd)?;
    if now == tree {
        return Some(vec![]);
    }
    let out = git_maybe(&a.coordinator, &["diff-tree", "-r", "-z", "--no-renames", "--name-only", tree, &now])?;
    Some(out.split('\0').filter(|p| !p.is_empty()).map(str::to_string).collect())
}

/// The attachment's last published state (None: none published, or it is closed): the one its private git dir names,
/// else (published by an earlier mascc) the repository's `refs/mascc/wip/<id>`.
fn published(a: &Attachment) -> Option<wip::WipContent> {
    let gd = git_dir(&data_dir_of(&a.workspace()), &a.id);
    let oid = match publication(&gd) {
        Some(p) => p.commit,
        None => read_ref(&find_repo(&a.coordinator)?, &wip_ref(&a.id))?,
    };
    wip::content_at(Path::new(&a.coordinator), &oid, &format!("attached {}", a.root))
}

/// The state of an attached work of another host, as its host's sync pushed it (spec/distributed.md §5): the first
/// parent of `refs/mascc/wip/<id>` in the store's object database (`objects.git` in its state directory).
fn synced(ws: &Workspace) -> Option<wip::WipContent> {
    let odb = data_dir_of(ws).join("objects.git");
    let tip = read_ref(&find_repo(&odb)?, &wip_ref(&ws.id))?;
    let state = git_maybe(&odb, &["rev-parse", "--verify", "--quiet", &format!("{tip}^1")])?.trim().to_string();
    wip::content_at(&odb, &state, &format!("attached {} of {}", ws.id, ws.machine))
}

/// The `attached` kind.
#[derive(Debug, Clone, Copy, Default)]
pub struct AttachedKind;

/// The kind, registered in the process's registry the first time it is asked for.
pub fn kind() -> Arc<dyn WorkspaceKind> {
    static KIND: OnceLock<Arc<dyn WorkspaceKind>> = OnceLock::new();
    KIND.get_or_init(|| {
        let k: Arc<dyn WorkspaceKind> = Arc::new(AttachedKind);
        mascc_stig_core::workspace::register(k.clone());
        k
    })
    .clone()
}

impl WorkspaceKind for AttachedKind {
    fn name(&self) -> &str {
        ATTACHED
    }

    /// The attachment whose directory contains `pointer`, among those this process knows (`RepoContext::resolve`
    /// registers a repository's).
    fn resolve(&self, pointer: &str) -> Option<Workspace> {
        let o = crate::gitinfo::overlay_of(pointer)?;
        let a: Attachment = serde_json::from_str(&fs::read_to_string(o.git_dir.join(META_FILE)).ok()?).ok()?;
        Some(a.workspace())
    }

    /// Its directory's files while the directory is there (read through its private git dir); else its last published
    /// state.
    /// With no directory (here, or another host's work applied from its log): the state its host reported.
    fn content(&self, ws: &Workspace) -> Option<Box<dyn Content>> {
        let Some(a) = of(ws) else {
            // Another host's work: the state its host's sync pushed, else the state its host reported.
            if let Some(c) = synced(ws) {
                return Some(Box::new(c));
            }
            return crate::hoststate::load(ws).map(|s| Box::new(crate::hoststate::StateContent::new(s)) as Box<dyn Content>);
        };
        if a.no_dir {
            return crate::hoststate::load(ws).map(|s| Box::new(crate::hoststate::StateContent::new(s)) as Box<dyn Content>);
        }
        if ws.is_here() && Path::new(&a.root).is_dir() {
            return Some(Box::new(crate::git_worktree::Files::new(&a.root)));
        }
        published(&a).map(|c| Box::new(c) as Box<dyn Content>)
    }

    /// Never: the host manages the directory's files.
    fn sync(&self, _ws: &Workspace, _tip: &str, _target: &str, _deadline: i64, _hold: Hold) -> SyncOutcome {
        SyncOutcome::Skipped { reason: SkipReason::Policy, files: vec![], detail: "an attached workspace: its host manages its files".into() }
    }

    fn busy(&self, _ws: &Workspace) -> Option<String> {
        None
    }

    fn target(&self, repo: &Path, name: &str) -> Box<dyn Target> {
        crate::clone::remote::target_for(repo, name)
    }

    /// The attachment is open (whether or not its directory is still there).
    fn exists(&self, ws: &Workspace) -> bool {
        ws.kind == ATTACHED && git_dir(&data_dir_of(ws), &ws.id).join(META_FILE).is_file()
    }

    fn publish(&self, ws: &Workspace, _interval_ms: i64) -> Published {
        match of(ws) {
            Some(a) if ws.is_here() => publish(&a),
            Some(_) => Published::Failed(format!("the attachment is on machine {}, not on this one", ws.machine)),
            None => Published::Failed(format!("{} is not attached", ws.id)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mascc_stig_core::workspace::Content;

    fn git(dir: &Path, args: &[&str]) -> String {
        let o = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            // No background maintenance after a commit: its lock file comes and goes while a test compares files.
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// Every file under `dir` with its bytes.
    fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = vec![];
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.push((p.strip_prefix(dir).unwrap().to_string_lossy().into_owned(), fs::read(&p).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn an_attached_directory_reads_as_the_repository_at_its_base_and_is_never_written() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().canonicalize().unwrap();
        let (repo, host, data) = (t.join("repo"), t.join("host"), t.join("state"));
        for d in [&repo, &host, &data] {
            fs::create_dir_all(d).unwrap();
        }
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        // The host's checkout: the files, in a repository of its own, then an edit and a new file.
        fs::write(host.join("a.txt"), "one\ntwo\n").unwrap();
        git(&host, &["init", "-q", "-b", "work"]);
        git(&host, &["add", "-A"]);
        git(&host, &["commit", "-q", "-m", "host"]);
        fs::write(host.join("a.txt"), "one\nTWO\n").unwrap();
        fs::write(host.join("b.txt"), "new\n").unwrap();
        let before = files(&host);
        let req = AttachRequest {
            data_dir: &data,
            common_dir: &repo.join(".git"),
            coordinator: &repo,
            workspaces: std::slice::from_ref(&repo),
            dir: &host,
            no_dir: false,
            base: &base,
            task: "task-1",
            target: Some("main"),
            agent: Some("agent-1"),
            title: Some("Move\nbilling"),
            for_whom: None,
            now: 1,
            id: None,
        };
        let a = attach(&req).unwrap().attachment;
        assert_eq!(files(&host), before, "nothing written in the directory, nor in its .git");
        assert_eq!(a.id, id_for(this_machine(), "task-1"));
        assert_eq!(labels_at(&host.to_string_lossy()).as_deref(), Some("\"Move billing\""));
        assert_eq!(display_at(&host.to_string_lossy()).as_deref(), Some("agent-1 (\"Move billing\")"));
        assert_eq!(display_name(None, None, Some("Ada")), "for Ada");
        assert_eq!(display_name(Some("Builder"), None, None), "Builder (an attached work)");
        assert_eq!(list(&data).len(), 1);
        // mascc's git there is the repository's, at the base.
        let found = find_repo(host.join("sub/dir")).unwrap();
        assert_eq!((found.git_dir.clone(), found.workspace_root.clone()), (git_dir(&data, &a.id), host.clone()));
        let c = crate::git_worktree::Files::new(&host);
        assert_eq!(c.head().as_deref(), Some(base.as_str()));
        assert_eq!(c.changed_since(&base), vec!["a.txt".to_string(), "b.txt".to_string()]);
        assert_eq!(c.status().as_deref(), Some(" M a.txt\n?? b.txt"));
        assert_eq!(c.hunks_since(&base, "a.txt").len(), 1);
        assert_eq!(crate::git::merge_base(&host, "main", "HEAD").as_deref(), Some(base.as_str()), "the repository's refs");
        assert_eq!(files(&host), before, "reading it wrote nothing either");
        // Refused: a directory of the repository, a base it lacks, no task.
        assert!(attach(&AttachRequest { dir: &repo, ..req.clone() }).is_err());
        assert!(attach(&AttachRequest { base: "0123456789012345678901234567890123456789", ..req.clone() }).is_err());
        assert!(attach(&AttachRequest { task: " ", ..req.clone() }).is_err());
        assert!(attach(&AttachRequest { task: "a\tb", ..req.clone() }).is_err());
        assert_eq!(task_problem("tag-7c1e/work/5b0f é"), None, "slashes and any printable text");
        assert!(task_problem(&"k".repeat(MAX_TASK_BYTES + 1)).is_some());
        // Detached: mascc's git dir goes; the directory's own git is found again.
        assert!(detach(&data, &a.id));
        assert!(!git_dir(&data, &a.id).exists() && list(&data).is_empty());
        assert_eq!(find_repo(&host).unwrap().git_dir, host.join(".git"));
        assert_eq!(files(&host), before);
    }
}
