//! Arrival notes (spec/hooks.md "Arrival notes"): stigmergy proper, an agent seeing the traces others left in a place
//! before it commits to a path there. At a work's first read or search in a directory, one note says which other open
//! works changed files there and which works landed changes there since this one began: who, which files, how many
//! lines, how long ago. Observed facts only: what mascc recorded of their calls, never what anyone declared.
//!
//! The area is a directory, not recursive: the files directly in it. A directory is what an agent enters (it lists
//! it, reads a file and its siblings, searches it); it needs no parser, so it is the same for every language; and a
//! module is a directory, or a file in one, in most of them. A recursive area would make a read near the top of the
//! repository tell everyone about everything.
//!
//! Once per work and area, whether or not there was something to say (a later arrival of others in a directory the
//! work already knows is what the warnings are for). Silent when there is nothing to say: no other work changed a file
//! there, and nothing landed there since this work began. Queued as a notice of kind `arrival` at the call that made
//! the read; its delivery level is `digest`, and that call's own answer counts as its break
//! ([`crate::live::select_with`]): it comes with the read, after every other warning of that answer and only while it
//! fits the delivery's limits, else at the next natural break like any digest. It never interrupts.

use mascc_stig_check::RepoContext;
use mascc_stig_core::types::{AccessMode, AccessRecord, NewNotification};
use mascc_stig_core::Policy;
use mascc_stig_store::rusqlite::params;
use mascc_stig_store::lease::Liveness;
use mascc_stig_store::{SqliteStore, Store, StoreResult, TxnRow};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The notice kind.
pub const KIND: &str = "arrival";

/// The `meta` key of the areas a work arrived in (one per line).
fn seen_key(txn: i64) -> String {
    format!("arrival:{txn}")
}

/// How many other works one note names, and how many files of each.
const MAX_WORKS: usize = 3;
const MAX_FILES: usize = 2;
/// How many areas one call arrives in at most (a shell call may read files in many directories).
const MAX_AREAS: usize = 4;

/// The directory a workspace-relative path is in, as an area: `ledger/`, or `` for the top directory.
pub fn dir_of(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..=i].to_string(),
        None => String::new(),
    }
}

/// An area as a note shows it: `ledger/`, or `./` for the top directory.
pub fn shown(area: &str) -> &str {
    if area.is_empty() {
        "./"
    } else {
        area
    }
}

/// The areas a call's accesses arrive in, in order: the directory of each file it read in its own workspace (not the
/// lines a search showed: the search is the arrival, at its directory), and the directory each search looked in (a
/// search of one file: that file's directory). `root`: the workspace's directory, to tell a searched file from a
/// directory.
pub fn areas(accesses: &[AccessRecord], workspace_id: &str, root: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |a: String| {
        if !out.contains(&a) {
            out.push(a);
        }
    };
    for a in accesses {
        let Some(r) = &a.resource else { continue };
        if r.scope != "repo" || a.workspace_id.as_deref() != Some(workspace_id) {
            continue;
        }
        match a.mode {
            AccessMode::Read if r.kind == "file" => {
                let via = a.detail.as_ref().and_then(|d| d.get("via")).and_then(Value::as_str);
                if !matches!(via, Some("Grep" | "shell-search")) {
                    add(dir_of(&r.path));
                }
            }
            AccessMode::Predicate if r.kind == "predicate" => {
                let p: Value = serde_json::from_str(&r.predicate).unwrap_or(Value::Null);
                let Some(path) = p.get("path").and_then(Value::as_str) else { continue };
                let path = path.trim_end_matches('/');
                if path.is_empty() || path == "." {
                    add(String::new());
                } else if std::path::Path::new(root).join(path).is_file() {
                    add(dir_of(path));
                } else {
                    add(format!("{path}/"));
                }
            }
            _ => {}
        }
    }
    out
}

/// One file of another work in the area.
#[derive(Debug, Clone, PartialEq)]
pub struct File {
    pub path: String,
    /// How many lines its writes there span (the union of their ranges), when they have ranges.
    pub lines: Option<i64>,
}

/// Another work that changed files in the area.
#[derive(Debug, Clone, PartialEq)]
pub struct Other {
    pub txn: i64,
    /// As the note names it: `reviewer (for Alice; "Billing")`, `bob (workspace wt-b, branch b)`, or the reader's own
    /// other work.
    pub who: String,
    /// It landed (else it is open: uncommitted, committed or prepared).
    pub landed: bool,
    pub files: Vec<File>,
    /// Its last write there (open), or its landing (landed), epoch ms.
    pub at: i64,
    /// An open work nothing was heard of for `warn.idle_after` (spec/store.md §5.4): since when.
    pub idle_since: Option<i64>,
    /// For a host: `{task, agent, title, for, state}` (spec/schemas/warning.json `other`).
    pub data: Value,
}

/// A file's recorded writes: their line ranges, and the time of the last one.
type Writes = (Vec<(i64, i64)>, i64);

/// The number of lines a set of 1-based inclusive ranges covers.
fn covered(mut ranges: Vec<(i64, i64)>) -> i64 {
    ranges.sort_unstable();
    let mut n = 0;
    let mut end = i64::MIN;
    for (a, b) in ranges {
        let a = a.max(end.saturating_add(1));
        if b >= a {
            n += b - a + 1;
        }
        end = end.max(b);
    }
    n
}

/// The other works whose recorded writes touched files directly in `area`, for the reader's work `txn` in workspace
/// `ws` (which began at `since`): the open ones, and those that landed since. Not the reader's own work, nor another
/// work in its workspace (its sessions share it), nor an aborted one; `hidden`: the reader's user when another user's
/// open work may not be named to it (`warn.other_users: none`). Nor a dormant work (spec/store.md §5.4: nothing was
/// heard of it for `warn.dormant_after`); an idle one is marked so. `liveness`: a work's, now.
pub fn others_in(db: &SqliteStore, txn: i64, ws: &str, since: i64, area: &str, hidden: Option<&str>, liveness: &dyn Fn(&TxnRow) -> StoreResult<Liveness>) -> StoreResult<Vec<Other>> {
    // The candidates first: with no other open work and nothing landed since, the reader is alone (one indexed query).
    let mut st = db.conn().prepare_cached(
        "SELECT id FROM txn WHERE id <> ?1 AND workspace_id IS NOT ?2 AND (status = 'open' OR (status = 'committed' AND ended_at >= ?3))",
    )?;
    let candidates: Vec<i64> = st.query_map(params![txn, ws, since], |r| r.get(0))?.collect::<Result<_, _>>()?;
    if candidates.is_empty() {
        return Ok(vec![]);
    }
    let ids = candidates.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    // The files directly in the area: a range of paths for a directory (the unique index on resource), every path
    // without a `/` for the top one.
    let (cond, hi) = if area.is_empty() { ("instr(r.path, '/') = 0", String::new()) } else { ("r.path > ?1 AND r.path < ?2", format!("{}0", &area[..area.len() - 1])) };
    let sql = format!(
        "SELECT c.txn_id, r.path, a.line_start, a.line_end, COALESCE(c.ts_post, c.ts_pre)
           FROM resource r JOIN access a ON a.resource_id = r.id AND a.mode = 'write' JOIN call c ON c.id = a.call_id
          WHERE r.kind = 'file' AND r.scope = 'repo' AND {cond} AND c.txn_id IN ({ids})
          ORDER BY c.txn_id, r.path"
    );
    let mut st = db.conn().prepare(&sql)?;
    type Row = (i64, String, Option<i64>, Option<i64>, Option<i64>);
    let map = |r: &mascc_stig_store::rusqlite::Row| -> mascc_stig_store::rusqlite::Result<Row> { Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)) };
    let rows: Vec<Row> = if area.is_empty() { st.query_map([], map)?.collect::<Result<_, _>>()? } else { st.query_map(params![area, hi], map)?.collect::<Result<_, _>>()? };
    // By work, then file: the ranges written, and the last write.
    let mut by: BTreeMap<i64, BTreeMap<String, Writes>> = BTreeMap::new();
    for (t, path, a, b, at) in rows {
        if path[area.len()..].contains('/') {
            continue;
        }
        let e = by.entry(t).or_default().entry(path).or_insert((vec![], 0));
        if let (Some(a), Some(b)) = (a, b) {
            if b >= a {
                e.0.push((a, b));
            }
        }
        e.1 = e.1.max(at.unwrap_or(0));
    }
    let mut out = Vec::new();
    for (t, files) in by {
        let Some(row) = db.get_txn(t)? else { continue };
        if let Some(reader) = hidden {
            if crate::privacy::private_to_another(db, Some(t), reader)? {
                continue;
            }
        }
        let landed = row.status == "committed";
        let liveness = liveness(&row)?;
        if liveness.is_dormant() {
            continue;
        }
        let last_write = files.values().map(|f| f.1).max().unwrap_or(0);
        let mut files: Vec<(String, Writes)> = files.into_iter().collect();
        // The most recently changed first.
        files.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(&b.0)));
        let files = files.into_iter().map(|(path, (ranges, _))| File { path, lines: (!ranges.is_empty()).then(|| covered(ranges)) }).collect();
        let other = crate::host::other_of(db, t, None, None)?;
        let mut data = other.map(|o| o.json).unwrap_or(Value::Null);
        if let (Some(i), Value::Object(m)) = (liveness.since(), &mut data) {
            m.insert("idleSince".into(), json!(i));
        }
        out.push(Other { txn: t, who: String::new(), landed, files, at: if landed { row.ended_at.unwrap_or(last_write) } else { last_write }, data, idle_since: liveness.since() });
    }
    // Open works first, then landed ones; the most recent first.
    out.sort_by(|a, b| a.landed.cmp(&b.landed).then(b.at.cmp(&a.at)).then(a.txn.cmp(&b.txn)));
    Ok(out)
}

/// How the note names another work `txn` for the reader's work `reader_txn` (of session `reader_session`): an attached
/// work by its agent and labels, another by its agent, workspace and branch, as warnings name them; the reader's own
/// other work (the same agent label) as such.
pub fn who_of(db: &SqliteStore, txn: i64, reader_session: &str, reader_txn: i64) -> StoreResult<String> {
    let session: Option<String> =
        db.one::<Option<String>>("SELECT session_id FROM call WHERE txn_id = ? AND session_id IS NOT NULL ORDER BY id DESC LIMIT 1", [txn])?.flatten();
    let agent = match &session {
        Some(s) => crate::own::agent_of(db, s, Some(txn))?,
        None => None,
    };
    if let (Some(a), Some(mine)) = (&agent, crate::own::agent_of(db, reader_session, Some(reader_txn))?) {
        if *a == mine {
            let theirs = crate::own::title_of(db, txn)?;
            let own_title = crate::own::title_of(db, reader_txn)?;
            let title = theirs.filter(|t| own_title.as_deref().is_none_or(|m| m.trim() != t.trim()));
            return Ok(crate::own::own_words(title.as_deref()));
        }
    }
    let Some(t) = db.get_txn(txn)? else { return Ok(format!("txn #{txn}")) };
    if t.workspace.kind == mascc_stig_core::workspace::ATTACHED {
        let labels = crate::host::attached_labels(db, &t.workspace.id)?;
        let s = |k: &str| labels.get(k).and_then(Value::as_str).filter(|v| !v.trim().is_empty()).map(str::to_string);
        let agent = agent.or_else(|| s("agent"));
        return Ok(mascc_stig_git::attached::display_name(agent.as_deref(), s("title").as_deref(), s("for").as_deref()));
    }
    mascc_stig_store::lease::work_name(db, txn)
}

/// `a.py (12 lines)`.
fn file_words(f: &File) -> String {
    match f.lines {
        Some(1) => format!("{} (1 line)", f.path),
        Some(n) => format!("{} ({n} lines)", f.path),
        None => f.path.clone(),
    }
}

/// The note's text: `ledger/: Others here: reviewer (for Alice) is changing ledger/post.py (12 lines), 4 min ago;
/// atlas (workspace wt-a, branch a) landed changes to ledger/fees.py (3 lines) 20 min ago.` None when there is nobody.
pub fn sentence(area: &str, others: &[Other], now: i64) -> Option<String> {
    if others.is_empty() {
        return None;
    }
    let each: Vec<String> = others
        .iter()
        .take(MAX_WORKS)
        .map(|o| {
            let mut files: Vec<String> = o.files.iter().take(MAX_FILES).map(file_words).collect();
            let more = o.files.len().saturating_sub(MAX_FILES);
            if more > 0 {
                files.push(format!("{more} more {}", if more == 1 { "file" } else { "files" }));
            }
            let files = match files.len() {
                1 => files.remove(0),
                _ => {
                    let last = files.pop().unwrap_or_default();
                    format!("{} and {last}", files.join(", "))
                }
            };
            let ago = crate::peek::ago(Some(o.at as f64), now);
            if o.landed {
                format!("{} landed changes to {files}, {ago}", o.who)
            } else if o.idle_since.is_some() {
                format!("{} changed {files}, {ago}, and is idle", o.who)
            } else {
                format!("{} is changing {files}, {ago}", o.who)
            }
        })
        .collect();
    let more = others.len().saturating_sub(MAX_WORKS);
    let tail = if more > 0 { format!("; and {more} more {}", if more == 1 { "work" } else { "works" }) } else { String::new() };
    Some(format!("{}: Others here: {}{tail}.", shown(area), each.join("; ")))
}

/// The detail a queued note keeps, for a host (`MASCC_ANSWER=full`: the warning object's `arrival`).
fn detail(area: &str, others: &[Other]) -> Value {
    let mut paths: Vec<&str> = others.iter().flat_map(|o| o.files.iter().map(|f| f.path.as_str())).collect();
    paths.sort_unstable();
    paths.dedup();
    json!({
        "area": shown(area),
        "paths": paths,
        "others": others.iter().map(|o| {
            let mut d = o.data.clone();
            if let Value::Object(m) = &mut d {
                m.insert("files".into(), Value::Array(o.files.iter().map(|f| json!({ "path": f.path, "lines": f.lines })).collect()));
                m.insert("at".into(), json!(o.at));
            }
            d
        }).collect::<Vec<_>>(),
    })
}

/// The reader of a call: its session, the session's top-level session (whose queue it is), its work and workspace.
pub struct Reader<'a> {
    pub session: &'a str,
    pub root: &'a str,
    pub txn: i64,
    pub workspace_id: &'a str,
    /// Its workspace's directory.
    pub dir: &'a str,
}

/// At a call's accesses (`call_id`, recorded): for each area it arrives in for the first time in its work, mark the
/// area as known, and queue the note when there is something to say. Inside the caller's store transaction. Off with
/// `signals.arrival: false` or `warn.enabled: false`. Returns how many notes it queued.
pub fn arrive(db: &SqliteStore, ctx: &RepoContext, policy: &Policy, r: &Reader, call_id: i64, accesses: &[AccessRecord], now: i64) -> StoreResult<usize> {
    if !policy.signals.arrival || !policy.warn.enabled || mascc_stig_core::policy::arrival_off() {
        return Ok(0);
    }
    let mut new = areas(accesses, r.workspace_id, r.dir);
    if new.is_empty() {
        return Ok(0);
    }
    let key = seen_key(r.txn);
    let known = db.get_meta(&key)?.unwrap_or_default();
    new.retain(|a| !known.split('\n').any(|k| k == shown(a)));
    if new.is_empty() {
        return Ok(0);
    }
    new.truncate(MAX_AREAS);
    let mut all = known;
    for a in &new {
        if !all.is_empty() {
            all.push('\n');
        }
        all.push_str(shown(a));
    }
    db.set_meta(&key, Some(&all))?;
    let since = db.get_txn(r.txn)?.and_then(|t| t.began_at).unwrap_or(now);
    let hidden = crate::privacy::sees_nothing_of_others(db, ctx, r.workspace_id)?;
    let mut queued = 0;
    for area in new {
        let live = |t: &TxnRow| mascc_stig_store::lease::liveness(db, t, now, policy.warn.idle_after_ms, policy.warn.dormant_after_ms);
        let mut others = others_in(db, r.txn, r.workspace_id, since, &area, hidden.as_deref(), &live)?;
        if others.is_empty() {
            continue;
        }
        for o in others.iter_mut().take(MAX_WORKS) {
            o.who = who_of(db, o.txn, r.session, r.txn)?;
        }
        let Some(message) = sentence(&area, &others, now) else { continue };
        let fresh = db.enqueue_notification(&NewNotification {
            recipient_session: r.root.to_string(),
            recipient_txn: Some(r.txn),
            source_session: None,
            source_txn: None,
            source_call: Some(call_id),
            kind: KIND.into(),
            severity: "low".into(),
            path: Some(shown(&area).to_string()),
            message,
            detail_json: Some(mascc_stig_core::json::stringify(&detail(&area, &others))),
            dedupe_key: format!("arrival:{}:{}", r.txn, shown(&area)),
            coalesce_key: None,
            created_at: now,
        })?;
        queued += usize::from(fresh);
    }
    Ok(queued)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mascc_stig_core::types::ResourceKey;

    fn file(path: &str, mode: AccessMode, via: Option<&str>) -> AccessRecord {
        let mut a = AccessRecord::new(mode);
        a.resource = Some(ResourceKey { kind: "file".into(), scope: "repo".into(), path: path.into(), symbol: String::new(), facet: String::new(), predicate: String::new() });
        a.workspace_id = Some("w".into());
        if let Some(v) = via {
            let mut m = serde_json::Map::new();
            m.insert("via".into(), json!(v));
            a.detail = Some(m);
        }
        a
    }

    fn search(path: &str) -> AccessRecord {
        let mut a = AccessRecord::new(AccessMode::Predicate);
        a.resource = Some(ResourceKey { kind: "predicate".into(), scope: "repo".into(), path: String::new(), symbol: String::new(), facet: String::new(), predicate: json!({"tool": "Grep", "path": path}).to_string() });
        a.workspace_id = Some("w".into());
        a
    }

    #[test]
    fn the_area_is_the_directory_of_a_read_and_of_a_search() {
        let got = areas(
            &[
                file("ledger/post.py", AccessMode::Read, None),
                file("ledger/fees.py", AccessMode::Read, None),
                file("src/x.py", AccessMode::Write, None),
                file("deep/a/b.py", AccessMode::Read, Some("Grep")),
                search("."),
                search("api"),
                file("README.md", AccessMode::Read, Some("shell")),
            ],
            "w",
            "/nonexistent",
        );
        assert_eq!(got, vec!["ledger/", "", "api/"]);
        let mut other = file("ledger/post.py", AccessMode::Read, None);
        other.workspace_id = Some("v".into());
        assert!(areas(&[other], "w", "/nonexistent").is_empty(), "a read of another workspace's copy is not an arrival here");
        assert_eq!((dir_of("a.py"), shown("")), (String::new(), "./"));
    }

    #[test]
    fn lines_count_once_where_writes_overlap() {
        assert_eq!(covered(vec![(1, 5), (3, 8), (20, 20)]), 9);
        assert_eq!(covered(vec![(4, 4), (4, 4)]), 1);
        assert_eq!(covered(vec![]), 0);
    }

    fn other(who: &str, landed: bool, files: &[(&str, Option<i64>)], at: i64) -> Other {
        Other { txn: 1, who: who.into(), landed, files: files.iter().map(|(p, l)| File { path: p.to_string(), lines: *l }).collect(), at, data: Value::Null, idle_since: None }
    }

    #[test]
    fn the_note_names_who_which_files_how_much_and_when() {
        let now = 30 * 60_000;
        assert_eq!(sentence("ledger/", &[], now), None);
        assert_eq!(
            sentence("ledger/", &[other("reviewer", false, &[("ledger/post.py", Some(12))], now - 4 * 60_000), other("atlas", true, &[("ledger/fees.py", None)], now - 20 * 60_000)], now).unwrap(),
            "ledger/: Others here: reviewer is changing ledger/post.py (12 lines), 4 min ago; atlas landed changes to ledger/fees.py, 20 min ago."
        );
        let many = [("a/1.py", Some(1)), ("a/2.py", Some(2)), ("a/3.py", None), ("a/4.py", None)];
        let four: Vec<Other> = (0..4).map(|i| other(&format!("w{i}"), false, &many[..i + 1], now)).collect();
        assert_eq!(
            sentence("", &four, now).unwrap(),
            "./: Others here: w0 is changing a/1.py (1 line), just now; w1 is changing a/1.py (1 line) and a/2.py (2 lines), just now; w2 is changing a/1.py (1 line), a/2.py (2 lines) and 1 more file, just now; and 1 more work."
        );
        // An idle work (spec/store.md §5.4) is named as such, not as changing the file now.
        let idle = Other { idle_since: Some(0), ..other("bob", false, &[("docs/a.md", Some(3))], 0) };
        assert_eq!(sentence("docs/", &[idle], 5 * 3_600_000).unwrap(), "docs/: Others here: bob changed docs/a.md (3 lines), 5 h ago, and is idle.");
    }
}
