//! What the automatic sync of a worktree must not write under, and what must not start under its writes, kept as
//! files in the worktree's own git directory (spec/hooks.md §4). Two things the store's pending calls can't show:
//!
//! - the sync's **write phase** (`mascc-sync-writing`, while its read-tree / update-ref / read-tree run): a tool call
//!   that may write, whose PreToolUse arrives meanwhile, waits for it to end ([`wait_for_writes`]), so that it starts
//!   only after the writes;
//! - **background shells** (`mascc-shells/`): a shell the harness runs in the background got its PostToolUse at once
//!   but still runs (it may run git there). The hook records it ([`shell_started`]) and drops it when the harness says
//!   it ended ([`shell_ended`], [`session_ended`], or its transcript: [`running_shell`]); a record not renewed for
//!   [`SHELL_BOUND_MS`] no longer counts, so that a forgotten shell can't hold the syncs back forever.
//!
//! Every function here fails open: a file it can't read or write is as if there were none.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The marker of a sync's write phase, in the worktree's git directory.
pub const WRITING: &str = "mascc-sync-writing";
/// A marker older than this is a crashed sync's: ignored (the writes take about 100 ms).
const WRITING_STALE: Duration = Duration::from_secs(10);
/// How long a PreToolUse waits at most for a sync's writes (they take about 100 ms; the hook's timeout is 10 s).
pub const WAIT_MAX: Duration = Duration::from_millis(3000);
/// The records of background shells, in the worktree's git directory.
pub const SHELLS: &str = "mascc-shells";
/// A background shell nothing was heard of for this long no longer holds the syncs back (as a pending call of a long
/// tool: 10 minutes).
pub const SHELL_BOUND_MS: i64 = 10 * 60 * 1000;
/// The detail of a sync's skip while a background shell runs in the workspace.
pub const BACKGROUND_SHELL: &str = "a background shell is running in this workspace";

fn wall() -> i64 {
    mascc_stig_core::clock::wall_ms()
}

/// The sync's write phase: the marker exists until this is dropped.
pub struct Writing(Option<PathBuf>);

impl Drop for Writing {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// The sync is about to write in the worktree whose git directory is `git_dir`: put the marker there first, then
/// look (one last time) at what holds the writes back. A PreToolUse records its call before it looks for the marker,
/// so a call either is seen by that look or waits for the marker to go.
pub fn begin_writes(git_dir: &Path) -> Writing {
    let p = git_dir.join(WRITING);
    match fs::write(&p, std::process::id().to_string()) {
        Ok(()) => Writing(Some(p)),
        Err(_) => Writing(None),
    }
}

/// A sync is writing in this worktree now (a marker that is not stale).
pub fn writing(git_dir: &Path) -> bool {
    match fs::metadata(git_dir.join(WRITING)).and_then(|m| m.modified()) {
        Ok(t) => t.elapsed().map(|e| e < WRITING_STALE).unwrap_or(true),
        Err(_) => false,
    }
}

/// A tool call that may write is about to start (its PreToolUse, its call already recorded): if a sync is writing in
/// this worktree, wait until it is done, at most `max`. Returns how long it waited (zero: no sync was writing, which
/// costs one `stat`).
pub fn wait_for_writes(git_dir: &Path, max: Duration) -> Duration {
    let t0 = Instant::now();
    while writing(git_dir) && t0.elapsed() < max {
        std::thread::sleep(Duration::from_millis(5));
    }
    t0.elapsed()
}

/// A background shell, as the hook recorded it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shell {
    /// The session that started it (`<session>/<agent>` for a subagent's).
    pub session: String,
    /// The harness's id of the shell (Claude Code: `backgroundTaskId`; Codex: `codex-<session id>`).
    pub id: String,
    /// Its command, cut.
    #[serde(default)]
    pub command: String,
    /// When it started, and when the harness last showed it running (wall-clock ms).
    pub started: i64,
    pub seen: i64,
    /// The session's transcript (Claude Code), and how far it was read: the harness writes there when the shell ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    #[serde(default)]
    pub offset: u64,
}

/// A shell's record, by its id and the top-level session (a subagent's shell may be stopped by its parent).
fn shell_file(git_dir: &Path, session: &str, id: &str) -> PathBuf {
    let base = session.split('/').next().unwrap_or(session);
    git_dir.join(SHELLS).join(crate::hash::sha1_hex(&format!("{base}\n{id}")))
}

fn write_shell(git_dir: &Path, s: &Shell) {
    let dir = git_dir.join(SHELLS);
    let _ = fs::create_dir_all(&dir);
    let p = shell_file(git_dir, &s.session, &s.id);
    let tmp = dir.join(format!(".{}.tmp", std::process::id()));
    if fs::write(&tmp, serde_json::to_string(s).unwrap_or_default()).is_ok() && fs::rename(&tmp, &p).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

fn shells(git_dir: &Path) -> Vec<(PathBuf, Shell)> {
    let Ok(rd) = fs::read_dir(git_dir.join(SHELLS)) else { return vec![] };
    rd.flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| {
            let s: Shell = serde_json::from_str(&fs::read_to_string(e.path()).ok()?).ok()?;
            Some((e.path(), s))
        })
        .collect()
}

/// A background shell started (the PostToolUse of the call that started it, before that call is recorded as ended).
/// `transcript`: the session's transcript, read from its current end when the shell's end is looked for.
pub fn shell_started(git_dir: &Path, session: &str, id: &str, command: &str, transcript: Option<&str>) {
    let now = wall();
    let offset = transcript.and_then(|t| fs::metadata(t).ok()).map(|m| m.len()).unwrap_or(0);
    let command: String = command.chars().take(200).collect();
    write_shell(git_dir, &Shell { session: session.into(), id: id.into(), command, started: now, seen: now, transcript: transcript.map(str::to_string), offset });
}

/// The harness showed the shell still running (a poll of its output): its bound starts again. `session`: the session
/// that polled, or one of its subagents or its parent (as for [`shell_ended`]).
pub fn shell_alive(git_dir: &Path, session: &str, id: &str) {
    let p = shell_file(git_dir, session, id);
    if let Some(mut s) = fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str::<Shell>(&t).ok()) {
        s.seen = wall();
        write_shell(git_dir, &s);
    }
}

/// The shell ended (it was stopped, or a poll showed it done), as `session` (the session that started it, a subagent of
/// it or its parent) learned.
pub fn shell_ended(git_dir: &Path, session: &str, id: &str) {
    let _ = fs::remove_file(shell_file(git_dir, session, id));
}

/// The session ended (the harness stops its shells): its shells, and with `subagents` its subagents' too.
pub fn session_ended(git_dir: &Path, session: &str, subagents: bool) {
    for (p, s) in shells(git_dir) {
        if s.session == session || (subagents && s.session.strip_prefix(session).is_some_and(|r| r.starts_with('/'))) {
            let _ = fs::remove_file(p);
        }
    }
}

/// How much of a transcript is read per look at most (from where the last look stopped).
const TRANSCRIPT_CHUNK: u64 = 8 << 20;

/// Claude Code says in the session's transcript that a background shell ended: a `<task-notification>` with its
/// `<task-id>` and a `<status>` (completed, failed, killed). Looks at what was written since `from`; returns whether
/// it ended and where to look next time.
fn ended_in_transcript(path: &str, id: &str, from: u64) -> (bool, u64) {
    let Ok(mut f) = fs::File::open(path) else { return (false, from) };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = from.min(len);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return (false, from);
    }
    let mut buf = Vec::new();
    if f.take(TRANSCRIPT_CHUNK).read_to_end(&mut buf).is_err() {
        return (false, from);
    }
    let text = String::from_utf8_lossy(&buf);
    let tag = format!("<task-id>{id}</task-id>");
    let mut at = 0;
    while let Some(i) = text[at..].find(&tag) {
        let rest = &text[at + i + tag.len()..];
        let end = rest.find("</task-notification>").unwrap_or(rest.len());
        if rest[..end].contains("<status>") {
            return (true, start + buf.len() as u64);
        }
        at += i + tag.len();
    }
    // Next time from a little before the end: a notification may be cut in two.
    (false, (start + buf.len() as u64).saturating_sub(4096).max(start))
}

/// A background shell of any session still runs in this worktree, as far as mascc knows: the first such, if any.
/// Shells whose end the transcript shows, or not heard of for [`SHELL_BOUND_MS`] (at `now`, wall-clock ms), are
/// dropped.
pub fn running_shell(git_dir: &Path, now: i64) -> Option<Shell> {
    let mut found = None;
    for (p, mut s) in shells(git_dir) {
        if now - s.seen >= SHELL_BOUND_MS {
            let _ = fs::remove_file(&p);
            continue;
        }
        if let Some(t) = s.transcript.clone() {
            let (ended, next) = ended_in_transcript(&t, &s.id, s.offset);
            if ended {
                let _ = fs::remove_file(&p);
                continue;
            }
            if next != s.offset {
                s.offset = next;
                write_shell(git_dir, &s);
            }
        }
        if found.is_none() {
            found = Some(s);
        }
    }
    found
}

/// [`running_shell`] of the checkout that contains `root` (none outside a checkout).
pub fn running_shell_at(root: &str, now: i64) -> Option<Shell> {
    running_shell(&crate::gitinfo::find_repo(root)?.git_dir, now)
}

/// What the agent is told about a running background shell: "a background shell (`<command>`) is still running in it".
pub fn shell_text(s: &Shell) -> String {
    if s.command.is_empty() {
        "a background shell is still running in it".into()
    } else {
        format!("a background shell (`{}`) is still running in it", s.command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sync_writing_makes_a_call_wait_until_it_is_done() {
        let d = tempfile::tempdir().unwrap();
        assert!(wait_for_writes(d.path(), WAIT_MAX).as_millis() < 5);
        let w = begin_writes(d.path());
        assert!(writing(d.path()));
        let g = d.path().to_path_buf();
        let t = std::thread::spawn(move || wait_for_writes(&g, WAIT_MAX));
        std::thread::sleep(Duration::from_millis(100));
        drop(w);
        let waited = t.join().unwrap();
        assert!(waited >= Duration::from_millis(90) && waited < WAIT_MAX, "{waited:?}");
        assert!(!writing(d.path()));
        // Bounded: a marker that stays (a sync that hangs) is waited for at most `max`.
        let _w = begin_writes(d.path());
        let waited = wait_for_writes(d.path(), Duration::from_millis(50));
        assert!(waited >= Duration::from_millis(50) && waited < Duration::from_millis(500), "{waited:?}");
    }

    #[test]
    fn a_background_shell_runs_until_its_end_is_seen_or_its_bound_passes() {
        let d = tempfile::tempdir().unwrap();
        let g = d.path();
        let tr = g.join("t.jsonl");
        fs::write(&tr, "{\"before\":\"<task-id>b1</task-id><status>completed</status>\"}\n").unwrap();
        assert_eq!(running_shell(g, wall()), None);
        shell_started(g, "s", "b1", "sleep 100", Some(tr.to_str().unwrap()));
        shell_started(g, "s/sub", "b2", "npm run dev", None);
        // What the transcript said before the shell started does not end it.
        assert_eq!(running_shell(g, wall()).map(|s| s.session.is_empty()), Some(false));
        // A notification of another kind (a monitor's event) does not end it.
        let mut t = fs::read_to_string(&tr).unwrap();
        t.push_str("{\"content\":\"<task-notification>\\n<task-id>b1</task-id>\\n<summary>Monitor event</summary>\\n<event>x</event>\\n</task-notification>\"}\n");
        fs::write(&tr, &t).unwrap();
        assert_eq!(shells(g).len(), 2);
        running_shell(g, wall());
        assert_eq!(shells(g).len(), 2);
        t.push_str("{\"content\":\"<task-notification>\\n<task-id>b1</task-id>\\n<status>killed</status>\\n</task-notification>\"}\n");
        fs::write(&tr, &t).unwrap();
        let left = running_shell(g, wall()).unwrap();
        assert_eq!(left.id, "b2");
        // Seen running again: the bound starts again; past the bound, it no longer counts.
        shell_alive(g, "s/sub", "b2");
        assert!(running_shell(g, wall() + SHELL_BOUND_MS - 1000).is_some());
        assert!(running_shell(g, wall() + SHELL_BOUND_MS + 1000).is_none());
        assert!(shells(g).is_empty());
        // Ends: by id, and by its session's end (a subagent's too).
        shell_started(g, "s", "b3", "x", None);
        shell_ended(g, "s", "b3");
        assert!(running_shell(g, wall()).is_none());
        shell_started(g, "s/sub", "b4", "x", None);
        shell_started(g, "other", "b5", "x", None);
        session_ended(g, "s", false);
        assert_eq!(shells(g).len(), 2);
        session_ended(g, "s", true);
        assert_eq!(running_shell(g, wall()).unwrap().session, "other");
    }
}
