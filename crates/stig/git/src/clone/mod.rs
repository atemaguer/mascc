//! The `clone` kind of workspace: its own git clone of a shared remote (a bare repository; on one
//! machine, a local path). It shares no disk with the other workspaces as far as mascc is concerned: the coordinator
//! learns about a clone only from what the clone publishes to the remote, never by reading its directory.
//!
//! - identity: repository + clone id + machine. The clone's own `.git/config` says which workspace it is (section
//!   `[mascc]`); a path resolves to the clone only on the machine that has it ([`CloneKind::resolve`]). The
//!   repository's state directory keeps an index of its clones on this machine (`clones.json`, [`index`]), so that a
//!   path an agent names can be mapped to its workspace without opening another workspace's directory.
//! - snapshot and content: the clone pushes its uncommitted state as a work-in-progress ref
//!   (`refs/mascc/wip/<workspace id>`: a commit of the working tree, parent HEAD, on no branch); the coordinator fetches
//!   it and reads files, diffs and status from that commit ([`wip`]).
//! - sync: fetch the target from the remote, then merge it in place, keeping uncommitted changes (as `git-worktree`).
//! - land: `git push --atomic --force-with-lease=<target>:<validated tip>` to the remote ([`remote::RemoteTarget`]).
//! - liveness: the store's lease, as for `git-worktree`; the kind adds whether the coordinator still has the clone's
//!   work-in-progress ref (removing a clone deletes it).
//!
//! The hook never pushes or fetches: it asks the clone's background process to
//! ([`background`]), and reads what that process last brought.

pub mod background;
pub mod create;
pub mod joined;
pub mod remote;
pub mod wip;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use mascc_stig_core::workspace::{this_machine, Content, Hold, Published, SkipReason, SyncOutcome, Target, Workspace, WorkspaceKind, CLONE};

use crate::git::{git_maybe, has_object, run as git_run, RunOpts};
use crate::gitinfo::{find_repo, read_head, RepoInfo};
use crate::lock::{with_file_lock, STORE_BUSY};

/// The `clone` kind.
#[derive(Debug, Clone, Copy, Default)]
pub struct CloneKind;

/// The kind, registered in the process's registry (mascc-stig-core `workspace::register`) the first time it is asked for.
pub fn kind() -> Arc<dyn WorkspaceKind> {
    static KIND: OnceLock<Arc<dyn WorkspaceKind>> = OnceLock::new();
    KIND.get_or_init(|| {
        let k: Arc<dyn WorkspaceKind> = Arc::new(CloneKind);
        mascc_stig_core::workspace::register(k.clone());
        k
    })
    .clone()
}

/// What a clone's own `.git/config` says about it (section `[mascc]`), written when mascc creates or registers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneConfig {
    /// Its workspace id.
    pub workspace: String,
    /// The repository it is a clone of (the key of the coordinator's state directory).
    pub repository: String,
    /// The coordinator's checkout on this machine (where the store and the landing's git objects are). None: the
    /// coordinator is on another machine (`server`).
    pub coordinator: Option<PathBuf>,
    /// The machine the clone is on.
    pub machine: String,
    /// The branch its work lands on.
    pub target: Option<String>,
    /// The coordinator on another machine (`<host>:<port>`), for a clone joined to it (`mascc workspace join`).
    pub server: Option<String>,
    /// The clone id (its workspace id is derived from it and the machine).
    pub clone_id: Option<String>,
    /// Its kind: `clone`, or `sandbox` for a clone inside a sandbox, joined through its gateway (`mascc.kind`; none:
    /// `clone`).
    pub kind: String,
}

/// The `[mascc]` section of a repository's config, if it is a clone mascc made or registered. Read from the file (no
/// git process: hooks run on every tool call).
pub fn config_of(repo: &RepoInfo) -> Option<CloneConfig> {
    let text = fs::read_to_string(repo.common_dir.join("config")).ok()?;
    if !text.contains("[mascc]") {
        return None;
    }
    let get = |key: &str| config_value(&text, "mascc", key);
    // A clone has a coordinator: a checkout on this machine, or a server on another.
    get("coordinator").or_else(|| get("server"))?;
    Some(CloneConfig {
        workspace: get("workspace")?,
        repository: get("repository")?,
        coordinator: get("coordinator").map(PathBuf::from),
        machine: get("machine").unwrap_or_else(|| this_machine().to_string()),
        target: get("target"),
        server: get("server").filter(|s| !s.trim().is_empty()),
        clone_id: get("cloneid"),
        kind: get("kind").filter(|k| mascc_stig_core::workspace::is_clone_kind(k)).unwrap_or_else(|| CLONE.to_string()),
    })
}

/// The value of `<section>.<key>` in git config text (the last one wins, as git reads it). Keys are compared without
/// case; a quoted value is unquoted.
fn config_value(text: &str, section: &str, key: &str) -> Option<String> {
    let mut inside = false;
    let mut found = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            let name = line.trim_start_matches('[').split(']').next().unwrap_or("").trim();
            inside = name.eq_ignore_ascii_case(section);
            continue;
        }
        if !inside || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        if k.trim().eq_ignore_ascii_case(key) {
            found = Some(unquote(v.trim()));
        }
    }
    found
}

fn unquote(v: &str) -> String {
    let mut out = String::new();
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {}
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(o) => out.push(o),
                None => {}
            },
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------- the index of a repository's clones

/// One clone in the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub id: String,
    /// Its directory on its machine.
    pub path: String,
    pub machine: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    /// Its kind (none: `clone`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// The repository's clones, as its state directory records them (`<state dir>/clones.json`): the shared remote, the
/// coordinator's checkout, and the clones mascc made or registered. It maps a path on this machine to a clone's
/// workspace and a workspace to the remote its news comes from; it holds no content.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    /// The shared remote every clone of the repository fetches from and pushes to (a path or a URL).
    #[serde(default)]
    pub remote: Option<String>,
    /// The coordinator's checkout (its main worktree's root).
    #[serde(default)]
    pub coordinator: Option<String>,
    #[serde(default)]
    pub clones: Vec<IndexEntry>,
}

impl Index {
    /// The clones on this machine.
    pub fn here(&self) -> impl Iterator<Item = &IndexEntry> {
        self.clones.iter().filter(|c| c.machine == this_machine())
    }

    pub fn entry(&self, id: &str) -> Option<&IndexEntry> {
        self.clones.iter().find(|c| c.id == id)
    }
}

const INDEX_FILE: &str = "clones.json";

/// Whether `locator` is the directory of a clone on another machine (by the index of the repository whose state
/// directory is `data_dir`): a path that means nothing here, never to be read.
pub fn elsewhere(data_dir: &Path, locator: &str) -> bool {
    index(data_dir).clones.iter().any(|c| c.path == locator && c.machine != this_machine())
}

/// The repository's index (empty when it has no clones).
pub fn index(data_dir: &Path) -> Index {
    fs::read(data_dir.join(INDEX_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Change the index under its lock, and write it (atomically: a new file renamed over the old).
pub fn update_index<T>(data_dir: &Path, f: impl FnOnce(&mut Index) -> T) -> io::Result<T> {
    fs::create_dir_all(data_dir)?;
    let locked = with_file_lock(&data_dir.join("clones.lock"), STORE_BUSY, || -> io::Result<T> {
        let mut ix = index(data_dir);
        let r = f(&mut ix);
        let tmp = data_dir.join(format!("{INDEX_FILE}.{}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec_pretty(&ix).map_err(io::Error::other)?)?;
        fs::rename(&tmp, data_dir.join(INDEX_FILE))?;
        Ok(r)
    });
    match locked {
        Ok(r) => r,
        Err(e) => Err(io::Error::other(e.to_string())),
    }
}

/// The state directory of the repository a workspace belongs to (its `repository` is the directory's key).
pub fn data_dir_of(ws: &Workspace) -> PathBuf {
    mascc_stig_core::home::repository_dir(&ws.repository)
}

/// The state directory of the repository whose checkout (or a worktree of it) is `repo`.
pub fn data_dir_at(repo: &Path) -> Option<PathBuf> {
    Some(mascc_stig_core::home::state_dir_for(&find_repo(repo)?.common_dir))
}

/// The workspace of an index entry.
pub fn workspace_of(repository: &str, e: &IndexEntry) -> Workspace {
    Workspace { id: e.id.clone(), repository: repository.to_string(), kind: e.kind.clone().unwrap_or_else(|| CLONE.into()), machine: e.machine.clone(), locator: e.path.clone() }
}

impl CloneKind {
    /// The clone whose root is `root`, from its own config, on this machine.
    pub fn resolve_root(&self, root: &Path) -> Option<Workspace> {
        self.resolve(&root.to_string_lossy())
    }
}

impl WorkspaceKind for CloneKind {
    fn name(&self) -> &str {
        CLONE
    }

    /// The clone that contains the directory `pointer`, on this machine: its own config says which workspace it is.
    fn resolve(&self, pointer: &str) -> Option<Workspace> {
        let repo = find_repo(pointer)?;
        let cfg = config_of(&repo)?;
        (cfg.machine == this_machine()).then(|| Workspace {
            id: cfg.workspace,
            repository: cfg.repository,
            kind: cfg.kind,
            machine: cfg.machine,
            locator: repo.workspace_root.to_string_lossy().into_owned(),
        })
    }

    /// Its last published state, fetched from the remote into the coordinator's repository.
    fn content(&self, ws: &Workspace) -> Option<Box<dyn Content>> {
        wip::current(ws).map(|c| Box::new(c) as Box<dyn Content>)
    }

    /// Fetch the target from the remote into the clone, then merge it in place (on the clone's machine, by its own
    /// processes).
    fn sync(&self, ws: &Workspace, tip: &str, target: &str, deadline: i64, hold: Hold) -> SyncOutcome {
        let failed = |d: String| SyncOutcome::Skipped { reason: SkipReason::Failed, files: vec![], detail: d };
        if !ws.is_here() {
            return failed(format!("the clone is on machine {}, not on this one", ws.machine));
        }
        let root = ws.locator.as_str();
        if !Path::new(root).join(".git").exists() {
            return failed("the clone's directory is gone".into());
        }
        if let Err(e) = self.fetch(ws, tip, target, deadline) {
            return failed(e);
        }
        let r = crate::git_worktree::sync::bring_in(root, tip, target, deadline, hold, None);
        if matches!(r, SyncOutcome::Merged { .. }) {
            // The work's HEAD moved: the coordinator should know at once.
            let _ = wip::publish(ws, 0);
        }
        r
    }

    /// Fetch the target from the remote into the clone (unless it already has `tip`). mascc's fetches into one clone
    /// (the clone's background process, the sync of a hook or a command) take turns ([`fetch_target`]); one that
    /// waited for another finds the tip that one brought and fetches no more.
    fn fetch(&self, ws: &Workspace, tip: &str, target: &str, deadline: i64) -> Result<(), String> {
        let root = ws.locator.as_str();
        let has_tip = || has_object(root, &format!("{tip}^{{commit}}"));
        if has_tip() {
            follow_local_target(root, target);
            return Ok(());
        }
        let _turn = fetch_turn(root, deadline)?;
        if has_tip() {
            follow_local_target(root, target);
            return Ok(());
        }
        fetch_target(root, target, deadline)?;
        if !has_object(root, &format!("{tip}^{{commit}}")) {
            return Err(format!("the fetch from the remote did not bring {target}'s tip {}", &tip[..tip.len().min(10)]));
        }
        Ok(())
    }

    fn busy(&self, ws: &Workspace) -> Option<String> {
        if ws.is_here() {
            if let Some(repo) = find_repo(&ws.locator).filter(|r| config_of(r).is_some_and(|c| c.workspace == ws.id)) {
                return crate::git_worktree::sync::in_progress_op(&repo.git_dir).map(str::to_string);
            }
        }
        wip::current(ws).and_then(|c| c.meta.busy.clone())
    }

    fn target(&self, repo: &Path, name: &str) -> Box<dyn Target> {
        remote::target_for(repo, name)
    }

    /// The coordinator has its work-in-progress ref (taken in at each publish; removing the clone deletes it).
    fn exists(&self, ws: &Workspace) -> bool {
        wip::current(ws).is_some()
    }

    fn publish(&self, ws: &Workspace, interval_ms: i64) -> Published {
        wip::publish(ws, interval_ms)
    }
}

/// The lock mascc's fetches into one clone take turns on (`<git dir>/mascc-fetch.lock`).
pub const FETCH_LOCK: &str = "mascc-fetch.lock";

/// Wait (until `deadline`, wall-clock ms, at least 1 s) for the clone at `root`'s turn to fetch: two fetches of the
/// same ref at once make one fail on git's ref lock ("cannot lock ref 'refs/remotes/origin/main': is at … but expected
/// …").
pub fn fetch_turn(root: &str, deadline: i64) -> Result<background::Flock, String> {
    let repo = find_repo(root).ok_or_else(|| format!("{root} is not a git repository"))?;
    let left = (deadline - mascc_stig_core::clock::wall_ms()).clamp(1000, 30_000);
    background::Flock::take(&repo.git_dir.join(FETCH_LOCK), std::time::Duration::from_millis(left as u64))
        .ok_or_else(|| "another fetch into the clone did not end in time".to_string())
}

/// Whether a failed `git fetch` failed only on a ref's lock, because another git process (not mascc's: those take
/// turns, see [`fetch_turn`]; the agent's own `git fetch` or `git pull`) updated the same ref at once.
pub(crate) fn lost_ref_race(err: &str) -> bool {
    err.contains("cannot lock ref") || crate::git_worktree::target::held_lock(err).is_some()
}

/// `git fetch` the target into the clone at `root` (its remote-tracking ref, and its local branch of that name when
/// that only moves forward and is not checked out), within `deadline` (wall-clock ms). A fetch that lost a race for
/// the ref's lock to another git process is made again (with a growing pause, until the deadline): the other process
/// has moved the ref meanwhile, so the next one reads it anew.
pub fn fetch_target(root: &str, target: &str, deadline: i64) -> Result<(), String> {
    let spec = format!("+refs/heads/{target}:refs/remotes/origin/{target}");
    let mut pause = std::time::Duration::from_millis(20);
    loop {
        let left = deadline - mascc_stig_core::clock::wall_ms();
        let o = RunOpts { env: vec![], timeout: Some(std::time::Duration::from_millis(left.clamp(1000, 30_000) as u64)), input: None };
        let r = git_run(root, &["fetch", "-q", "--no-tags", "--no-write-fetch-head", "origin", &spec], &o).map_err(|e| format!("git fetch: {e:?}"))?;
        if r.code == 0 {
            break;
        }
        if !lost_ref_race(&r.err) || deadline - mascc_stig_core::clock::wall_ms() <= pause.as_millis() as i64 {
            return Err(format!("git fetch: {}", r.err));
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(std::time::Duration::from_millis(250));
    }
    follow_local_target(root, target);
    Ok(())
}

/// Move the clone's local branch `target` to its remote-tracking ref when that is a fast-forward (or the branch does
/// not exist) and it is not the branch checked out: so `git merge main` in the clone means the remote's main.
pub fn follow_local_target(root: &str, target: &str) {
    let Some(repo) = find_repo(root) else { return };
    if read_head(&repo).branch.as_deref() == Some(target) {
        return;
    }
    let Some(theirs) = git_maybe(root, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{target}^{{commit}}")]) else { return };
    let local = format!("refs/heads/{target}");
    match git_maybe(root, &["rev-parse", "--verify", "--quiet", &format!("{local}^{{commit}}")]) {
        Some(mine) if mine == theirs => {}
        Some(mine) => {
            if crate::git::is_ancestor(root, &mine, &theirs) {
                let _ = git_maybe(root, &["update-ref", &local, &theirs, &mine]);
            }
        }
        None => {
            let _ = git_maybe(root, &["update-ref", &local, &theirs]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mascc_section_of_a_git_config() {
        let text = "[core]\n\tbare = false\n[mascc]\n\tworkspace = ws-1\n\tRepository = r-1\n\tcoordinator = \"/a b/main\"\n[remote \"origin\"]\n\turl = /r.git\n";
        assert_eq!(config_value(text, "mascc", "workspace").as_deref(), Some("ws-1"));
        assert_eq!(config_value(text, "mascc", "repository").as_deref(), Some("r-1"));
        assert_eq!(config_value(text, "mascc", "coordinator").as_deref(), Some("/a b/main"));
        assert_eq!(config_value(text, "mascc", "url"), None);
        assert_eq!(config_value(text, "remote \"origin\"", "url").as_deref(), Some("/r.git"));
    }

    #[test]
    fn the_index_is_written_whole_and_read_back() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(index(d.path()), Index::default());
        update_index(d.path(), |ix| {
            ix.remote = Some("/r.git".into());
            ix.clones.push(IndexEntry { id: "ws-1".into(), path: "/c".into(), machine: this_machine().into(), branch: Some("a".into()), target: Some("main".into()), kind: None });
        })
        .unwrap();
        let ix = index(d.path());
        assert_eq!(ix.remote.as_deref(), Some("/r.git"));
        assert_eq!(ix.here().count(), 1);
        assert_eq!(ix.entry("ws-1").unwrap().path, "/c");
    }

    #[test]
    fn a_fetch_that_lost_the_race_for_a_ref_lock() {
        let moved = "error: cannot lock ref 'refs/remotes/origin/main': is at 03e2de5 but expected 6cc1257";
        assert!(lost_ref_race(moved));
        assert!(lost_ref_race("error: cannot lock ref 'refs/remotes/origin/main': Unable to create '/c/.git/refs/remotes/origin/main.lock': File exists."));
        assert!(!lost_ref_race("fatal: could not read from remote repository."));
    }
}
