//! The envelope of a warning (spec/hooks.md "Warning delivery"): what a diff cannot tell, made when
//! the warning is delivered (the other work's state and where it stands change after it is queued). Who did it (agent,
//! user, workspace, branch), why (its task and newest commit message), its state (uncommitted, committed, landed,
//! dropped; still being worked on), why it concerns this agent (its reads and written lines it touches), the order
//! (before or after this agent's read and write, by store revision), where it stands for this agent (merged into its
//! workspace; whether a landing of its would be rejected for it), and what to do.
//!
//! A warning about the agent's own work (a sync, a checkpoint, a landing's result) has no envelope.

use std::collections::HashMap;

use mascc_stig_check::RepoContext;
use mascc_stig_core::NotificationRow;
use mascc_stig_store::rusqlite::{params, OptionalExtension};
use mascc_stig_store::{SqliteStore, Store, StoreResult};
use serde_json::{json, Map, Value};

/// A session seen within this long is still working.
const ACTIVE_MS: i64 = 10 * 60 * 1000;
/// A commit message is cut to this many characters.
const MAX_SUBJECT: usize = 72;

/// One of the agent's reads or written lines that a change touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touch {
    pub path: String,
    pub lines: Option<(i64, i64)>,
    /// `read`, `wrote`, `uses` (a line it wrote refers to a name of the change), `read-uses` (a line it read and then
    /// built on refers to one), `removes` (its change removes a name the other change adds a reference to), `calls`
    /// (its code calls a changed function).
    pub how: String,
    /// The word or symbol it uses.
    pub word: Option<String>,
}

/// Before or after the agent's read and write, by store revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    /// The revision of the change (the writer's call; a landing's warning: when it was queued).
    pub change: Option<i64>,
    /// The agent's last read and last write of what the change touches.
    pub read: Option<i64>,
    pub write: Option<i64>,
    /// `after-write`, `before-write`, `after-read`, `before-read`, or `none` (it neither read nor wrote it). What that
    /// means for the agent depends on whether the change landed ([`text`]).
    pub relation: &'static str,
}

/// What a warning carries besides its text and diff.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Envelope {
    pub agent: Option<String>,
    pub user: Option<String>,
    pub workspace: Option<String>,
    pub branch: Option<String>,
    /// Data only, never in the text (spec/distributed.md §2 "Another host's work in a warning"): the host that continues
    /// the other work, and its global id (`<host>:<id>`), the same on every host whose store has it.
    pub host: Option<String>,
    pub work: Option<String>,
    pub task: Option<String>,
    pub commit_message: Option<String>,
    /// `uncommitted`, `committed`, `landed` or `dropped`.
    pub state: Option<&'static str>,
    /// The other agent is still working on it (its work is open and its session was seen in the last 10 minutes).
    pub active: Option<bool>,
    /// The other work is idle (spec/store.md §5.4): nothing was heard of it since then (epoch ms), for
    /// `warn.idle_after` at least. The text says so instead of whether it is worked on.
    pub idle_since: Option<i64>,
    /// When the envelope was made (epoch ms), for how long it has been idle.
    pub at: Option<i64>,
    pub why_you: Vec<Touch>,
    pub order: Option<Order>,
    /// The change is already in this agent's workspace (merged by the automatic sync or by the agent).
    pub merged: Option<bool>,
    /// A landing of this agent's work now would be rejected for it.
    pub blocks_landing: Option<bool>,
    /// How to see more, or clear it.
    pub todo: Option<String>,
    /// Committed work of another branch (the outer level): the branch it is not on yet (`main`).
    pub not_on: Option<String>,
    /// The other work is held by its host (`mascc workspace hold`, spec/store.md §5.2 "Held"): the sentence that says
    /// so (`Builder ("Add a glossary") is paused: waiting on Alice`), and the hold.
    pub paused: Option<(String, mascc_stig_store::lease::Hold)>,
}

impl Envelope {
    /// An envelope from its JSON ([`Envelope::to_json`]).
    pub fn from_json(v: &Value) -> Option<Envelope> {
        let s = |o: Option<&Value>, k: &str| o.and_then(|o| o.get(k)).and_then(Value::as_str).map(str::to_string);
        let who = v.get("who");
        let why = v.get("why");
        let state = v.get("state").and_then(Value::as_str).and_then(|x| ["uncommitted", "committed", "landed", "dropped"].into_iter().find(|k| *k == x));
        Some(Envelope {
            agent: s(who, "agent"),
            user: s(who, "user"),
            workspace: s(who, "workspace"),
            branch: s(who, "branch"),
            host: s(who, "host"),
            work: s(who, "work"),
            task: s(why, "task"),
            commit_message: s(why, "commitMessage"),
            state,
            active: v.get("active").and_then(Value::as_bool),
            idle_since: v.get("idleSince").and_then(Value::as_i64),
            at: v.get("at").and_then(Value::as_i64),
            why_you: v
                .get("whyYou")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|t| Touch {
                            path: s(Some(t), "path").unwrap_or_default(),
                            lines: range_of(t.get("lines")),
                            how: s(Some(t), "how").unwrap_or_default(),
                            word: s(Some(t), "word"),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            order: v.get("order").filter(|o| o.is_object()).map(|o| Order {
                change: o.get("change").and_then(Value::as_i64),
                read: o.get("read").and_then(Value::as_i64),
                write: o.get("write").and_then(Value::as_i64),
                relation: o.get("relation").and_then(Value::as_str).and_then(|x| RELATIONS.iter().copied().find(|k| *k == x)).unwrap_or("none"),
            }),
            merged: v.get("merged").and_then(Value::as_bool),
            blocks_landing: v.get("blocksLanding").and_then(Value::as_bool),
            todo: s(Some(v), "todo"),
            not_on: s(Some(v), "notOn"),
            paused: v.get("paused").filter(|p| p.is_object()).map(|p| {
                (
                    s(Some(p), "text").unwrap_or_default(),
                    mascc_stig_store::lease::Hold { since: p.get("since").and_then(Value::as_i64).unwrap_or(0), reason: s(Some(p), "reason"), until: p.get("until").and_then(Value::as_i64) },
                )
            }),
        })
    }

    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        let mut who = json!({ "agent": self.agent, "user": self.user, "workspace": self.workspace, "branch": self.branch });
        if let Some(w) = &self.work {
            who["host"] = json!(self.host);
            who["work"] = json!(w);
        }
        o.insert("who".into(), who);
        o.insert("why".into(), json!({ "task": self.task, "commitMessage": self.commit_message }));
        o.insert("state".into(), json!(self.state));
        o.insert("active".into(), json!(self.active));
        if let Some(i) = self.idle_since {
            o.insert("idleSince".into(), json!(i));
            o.insert("at".into(), json!(self.at));
        }
        o.insert(
            "whyYou".into(),
            Value::Array(self.why_you.iter().map(|t| json!({ "path": t.path, "lines": t.lines.map(|(a, b)| json!([a, b])), "how": t.how, "word": t.word })).collect()),
        );
        o.insert(
            "order".into(),
            match &self.order {
                Some(r) => json!({ "change": r.change, "read": r.read, "write": r.write, "relation": r.relation }),
                None => Value::Null,
            },
        );
        o.insert("merged".into(), json!(self.merged));
        o.insert("blocksLanding".into(), json!(self.blocks_landing));
        o.insert("todo".into(), json!(self.todo));
        if let Some(n) = &self.not_on {
            o.insert("notOn".into(), json!(n));
        }
        if let Some((text, h)) = &self.paused {
            let mut p = h.to_json();
            p["text"] = json!(text);
            o.insert("paused".into(), p);
        }
        Value::Object(o)
    }
}

/// What a warning's text says when both works changed the same lines (or definition) and neither landed
/// (crate::live's `WW_TODO`): the envelope then does not say the two changes will be combined.
const SAME_LINES_VERDICT: &str = "will have to resolve a conflict";

/// How a touch matched by name only (`uses`, `read-uses`, `removes`): the envelope says it may concern the agent.
pub const NAME_HOWS: &[&str] = &["uses", "read-uses", "removes"];

/// The values of [`Order::relation`].
pub const RELATIONS: &[&str] = &["after-write", "before-write", "after-read", "before-read", "none"];

/// Kinds about the agent's own work, and arrival notes (several other works, named in the note itself): no envelope.
pub const OWN_KINDS: &[&str] = &["refresh", "checkpoint", "landing", "arrival"];

fn lines_text(path: &str, r: Option<(i64, i64)>) -> String {
    match r {
        Some((a, b)) if a == b => format!("{path} line {a}"),
        Some((a, b)) if b > a => format!("{path} lines {a}–{b}"),
        _ => path.to_string(),
    }
}

/// The envelope's text: one or two short lines under the warning's first line, each starting with two spaces.
/// `message`: the warning's text (what it already says is not said again).
pub fn text(e: &Envelope, message: &str) -> Vec<String> {
    let mut work: Vec<String> = Vec::new();
    if let Some(u) = &e.user {
        work.push(format!("user {u}"));
    }
    if let Some(t) = &e.task {
        work.push(format!("task \"{t}\""));
    }
    if let Some(m) = &e.commit_message {
        work.push(format!("last commit \"{m}\""));
    }
    let mut state = match (e.state, &e.branch, &e.not_on) {
        (Some("committed"), Some(b), Some(n)) => format!("committed on {b}, not on {n}"),
        (Some(s), _, _) => s.to_string(),
        (None, _, _) => String::new(),
    };
    if e.paused.is_some() {
        // Held by its host: it says why, instead of whether its agent is working now.
    } else if let (Some(since), Some(true)) = (e.idle_since, e.state.map(|s| s == "uncommitted" || s == "committed")) {
        // Nothing was heard of it for a while (spec/store.md §5.4): how long, not "not worked on now".
        state.push_str(&format!(", idle for {}", crate::peek::idle_for(e.at.unwrap_or(since) - since)));
    } else if e.state.is_some_and(|s| s == "uncommitted" || s == "committed") {
        match e.active {
            Some(true) => state.push_str(", still being worked on"),
            Some(false) => state.push_str(", not worked on now"),
            None => {}
        }
    }
    if !state.is_empty() {
        work.push(state);
    }
    if let Some((text, _)) = &e.paused {
        work.push(text.clone());
    }
    let mut out = Vec::new();
    if !work.is_empty() {
        out.push(format!("  Their work: {}.", work.join("; ")));
    }
    let mut you: Vec<String> = Vec::new();
    // A match by name says only that the change may concern the agent (the warning's text says why); the stronger
    // words are for what mascc knows: overlapping lines, and parsed code.
    let by_name = !e.why_you.is_empty() && e.why_you.iter().all(|t| NAME_HOWS.contains(&t.how.as_str()));
    if by_name {
        you.push(match e.why_you.first().map(|t| t.how.as_str()) {
            Some("removes") => "When both land, their new reference breaks unless one of you adapts (matched by name).".to_string(),
            _ => "It may concern you: a name matches, mascc did not check more.".to_string(),
        });
    } else if let Some(o) = &e.order {
        you.extend(order_text(e, o, message.contains(SAME_LINES_VERDICT)));
    }
    match (e.merged, e.state) {
        // Not landed: in another workspace, not in the reader's files. Said only when nothing above says it.
        (_, Some("uncommitted" | "committed")) if you.is_empty() => you.push("Nothing is decided until one of you lands.".into()),
        (_, Some("uncommitted" | "committed")) => {}
        (Some(true), _) => you.push("Your workspace has it.".into()),
        (Some(false), Some("landed")) => you.push("Your workspace does not have it yet.".into()),
        _ => {}
    }
    match (e.blocks_landing, e.state) {
        (_, Some("uncommitted" | "committed")) => {}
        (Some(true), _) => you.push("Your landing would be rejected for it now.".into()),
        (Some(false), Some("landed")) => you.push("It doesn't block your landing.".into()),
        _ => {}
    }
    if !you.is_empty() {
        out.push(format!("  For you: {}", you.join(" ")));
    }
    if let Some(t) = &e.todo {
        // A text that names a command says what to do already (its own sentence, then how to look or merge).
        let already = message.contains("mascc diff") || message.contains("mascc check") || message.contains("git merge");
        if !already {
            out.push(format!("  Do: {t}"));
        }
    }
    out
}

/// The order of the change and the agent's read or write, in words that claim only what is true for the reader. What
/// it built (or read) is stale only when the change is visible to it: landed on its target. Another work's change that
/// has not landed is in another workspace, never in the reader's files (two sessions in one checkout share one work):
/// nothing it built on changed, and the two changes meet when both land. `same_lines`: the warning says both changed
/// the same lines (or definition), a conflict for whoever integrates second: they will not simply combine.
fn order_text(e: &Envelope, o: &Order, same_lines: bool) -> Option<String> {
    let touch_of = |hows: &[&str]| e.why_you.iter().find(|t| hows.contains(&t.how.as_str())).map(|t| lines_text(&t.path, t.lines));
    let wrote = touch_of(&["wrote", "calls"]).unwrap_or_else(|| "this file".into());
    let read = touch_of(&["read"]).unwrap_or_else(|| "this file".into());
    match (e.state, o.relation) {
        (Some("uncommitted" | "committed"), "after-write" | "before-write") if same_lines => Some(format!("Your change to {wrote} and theirs overlap: they conflict when the second of you lands.")),
        (Some("uncommitted" | "committed"), "after-write" | "before-write") => Some(format!("Your change to {wrote} and theirs will be combined when both land; check they fit together.")),
        (Some("uncommitted" | "committed"), "after-read" | "before-read") => Some(format!("What you read in {read} does not have their change: they have not landed it.")),
        // Landed, and the reader's workspace has it now: whether it had it when it read or wrote after the landing is
        // not known.
        (Some("landed"), "before-write") if e.merged == Some(true) => Some(format!("Your write of {wrote} came after it.")),
        (Some("landed"), "before-read") if e.merged == Some(true) => Some(format!("Your read of {read} came after it.")),
        (Some("landed"), "after-write") => Some(format!("It came after your write of {wrote}: what you built is stale.")),
        (Some("landed"), "before-write") => Some(format!("Your write of {wrote} came after it, without it: what you built is stale.")),
        (Some("landed"), "after-read") => Some(format!("It came after your read of {read}: what you looked at changed.")),
        (Some("landed"), "before-read") => Some(format!("Your read of {read} came after it, without it: what you looked at is out of date.")),
        // Its state not known: only the order.
        (None, "after-write") => Some(format!("It came after your write of {wrote}.")),
        (None, "before-write") => Some(format!("Your write of {wrote} came after it.")),
        (None, "after-read") => Some(format!("It came after your read of {read}.")),
        (None, "before-read") => Some(format!("Your read of {read} came after it.")),
        _ => None,
    }
}

/// The sentence a `Do:` ends with that names a mascc command (an optional look, spec/hooks.md "Commands in
/// agent-facing text").
const HINTS: [&str; 2] = [" See their change: `mascc ", " `mascc check` says"];

/// A `Do:` without its command: the plain action.
pub fn without_hint(todo: &str) -> &str {
    HINTS.iter().filter_map(|h| todo.find(h)).min().map_or(todo, |i| &todo[..i])
}

/// What one delivery remembers between warnings (git answers per commit and work).
#[derive(Default)]
pub struct Memo {
    subjects: HashMap<String, Option<String>>,
    ancestors: HashMap<(String, String), Option<bool>>,
    idle: Option<(Option<i64>, Option<i64>)>,
}

impl Memo {
    /// `warn.idle_after` and `warn.dormant_after` of the repository's policy (the defaults without one).
    fn idle_after(&mut self, ctx: Option<&RepoContext>) -> (Option<i64>, Option<i64>) {
        *self.idle.get_or_insert_with(|| {
            let p = ctx.and_then(|c| mascc_stig_core::load_policy(Some(&c.repo.workspace_root), &c.repo.common_dir).ok()).unwrap_or_else(mascc_stig_core::policy::default_policy);
            (p.warn.idle_after_ms, p.warn.dormant_after_ms)
        })
    }

    fn subject(&mut self, ctx: Option<&RepoContext>, range: &str) -> Option<String> {
        let ctx = ctx?;
        if let Some(s) = self.subjects.get(range) {
            return s.clone();
        }
        let args: Vec<&str> = ["log", "-1", "--no-merges", "--format=%s"].into_iter().chain(range.split(' ')).collect();
        let s = mascc_stig_git::git::git_maybe(&ctx.repo.workspace_root, &args).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).map(|s| {
            if s.chars().count() > MAX_SUBJECT {
                format!("{}…", s.chars().take(MAX_SUBJECT).collect::<String>())
            } else {
                s
            }
        });
        self.subjects.insert(range.to_string(), s.clone());
        s
    }

    fn is_ancestor(&mut self, ctx: Option<&RepoContext>, commit: &str, head: &str) -> Option<bool> {
        let ctx = ctx?;
        let key = (commit.to_string(), head.to_string());
        if let Some(a) = self.ancestors.get(&key) {
            return *a;
        }
        let root = &ctx.repo.workspace_root;
        let known = mascc_stig_git::git::git_maybe(root, &["cat-file", "-t", head]).is_some() && mascc_stig_git::git::git_maybe(root, &["cat-file", "-t", commit]).is_some();
        let a = known.then(|| mascc_stig_git::git::git_bytes(root, &["merge-base", "--is-ancestor", commit, head], &[]).is_ok());
        self.ancestors.insert(key, a);
        a
    }
}

fn range_of(v: Option<&Value>) -> Option<(i64, i64)> {
    let a = v?.as_array()?;
    Some((a.first()?.as_i64()?, a.get(1)?.as_i64()?))
}

/// A work's newest recorded HEAD (its calls').
fn head_of(db: &SqliteStore, txn_id: i64) -> StoreResult<Option<String>> {
    Ok(db.one::<Option<String>>("SELECT head_commit FROM call WHERE txn_id = ? AND head_commit IS NOT NULL ORDER BY id DESC LIMIT 1", [txn_id])?.flatten())
}

/// The agent's last read and last write (store revisions) of a file in its work.
fn revs(db: &SqliteStore, txn_id: i64, path: &str) -> StoreResult<(Option<i64>, Option<i64>)> {
    let mut st = db.conn().prepare_cached(
        "SELECT MAX(CASE WHEN a.mode = 'read' THEN a.rev END), MAX(CASE WHEN a.mode = 'write' THEN a.rev END)
           FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
          WHERE c.txn_id = ? AND r.kind = 'file' AND r.path = ?",
    )?;
    Ok(st.query_row(params![txn_id, path], |r| Ok((r.get(0)?, r.get(1)?))).optional()?.unwrap_or((None, None)))
}

/// The envelope of a queued warning, for its recipient (None for a warning about the agent's own work).
pub fn of(db: &SqliteStore, ctx: Option<&RepoContext>, n: &NotificationRow, memo: &mut Memo, now: i64) -> StoreResult<Option<Envelope>> {
    if OWN_KINDS.contains(&n.kind.as_str()) {
        return Ok(None);
    }
    let d: Value = n.detail_json.as_deref().and_then(|d| serde_json::from_str(d).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}));
    // News of another branch (`mascc branch fetch`): its work is in no store here, so its envelope was made when it
    // was queued, from the branch's summary and git.
    if n.kind == "branch" {
        if let Some(e) = d.get("envelope").filter(|e| e.is_object()).and_then(Envelope::from_json) {
            return Ok(Some(e));
        }
    }
    let mut e = Envelope::default();
    // Who.
    if let Some(src) = &n.source_session {
        let label: Option<String> = db
            .one::<Option<String>>("SELECT COALESCE(s.label, ps.label) FROM session s LEFT JOIN session ps ON ps.id = s.parent_id WHERE s.id = ?", [src])?
            .flatten();
        e.agent = Some(mascc_stig_core::agent::agent_label(label.as_deref(), src));
    }
    let txn = match n.source_txn {
        Some(t) => db.get_txn(t)?,
        None => None,
    };
    let landed_commit = d.get("commit").and_then(Value::as_str).or_else(|| d.get("other").and_then(|o| o.get("commits")).and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str)).map(str::to_string);
    if let Some(t) = &txn {
        e.workspace = Some(mascc_stig_lang::js::posix::basename(t.locator()));
        e.branch = t.branch.clone();
        e.host = crate::host::host_of(t);
        e.work = Some(t.global_id());
        // An attached work's task key is its host's (spec/store.md §7.4): its agent and labels name it, never the key.
        // A key that is an opaque id (a ULID) names nothing for the agent: left out (`--json`'s envelope too).
        e.task = t.task_key.clone().filter(|k| t.workspace.kind != mascc_stig_core::workspace::ATTACHED && !crate::peek::opaque_id(k));
        let theirs = crate::privacy::user_of_workspace(db, &t.workspace.id)?;
        let mine = match n.recipient_txn.and_then(|r| db.get_txn(r).ok().flatten()) {
            Some(r) => Some(crate::privacy::user_of_workspace(db, &r.workspace.id)?),
            None => None,
        };
        if mine.as_deref() != Some(theirs.as_str()) {
            e.user = Some(theirs);
        }
        match t.status.as_str() {
            "committed" => e.state = Some("landed"),
            "aborted" => e.state = Some("dropped"),
            _ => {
                // Its workspace's HEAD now (read through its kind), else the newest one its calls recorded.
                let head = match mascc_stig_git::kinds::content(&t.workspace).and_then(|c| c.head()) {
                    Some(h) => Some(h),
                    None => head_of(db, t.id)?,
                };
                let own = match (&t.base_commit, &head) {
                    (Some(b), Some(h)) if b != h => memo.subject(ctx, &format!("{h} ^{b}")),
                    _ => None,
                };
                e.state = Some(if own.is_some() { "committed" } else { "uncommitted" });
                e.commit_message = own;
                let seen: Option<(Option<i64>, Option<i64>)> = match &n.source_session {
                    Some(s) => db.conn().prepare_cached("SELECT ended_at, last_seen_at FROM session WHERE id = ?")?.query_row([s], |r| Ok((r.get(0)?, r.get(1)?))).optional()?,
                    None => None,
                };
                e.active = seen.map(|(ended, last)| ended.is_none() && last.unwrap_or(0) > now - ACTIVE_MS);
                let (idle_after, dormant_after) = memo.idle_after(ctx);
                if let Some(since) = mascc_stig_store::lease::liveness(db, t, now, idle_after, dormant_after)?.since() {
                    e.idle_since = Some(since);
                    e.at = Some(now);
                    e.active = Some(false);
                }
                if let Some(h) = mascc_stig_store::lease::held(db, t.id, now)? {
                    e.paused = Some((format!("{} {}", mascc_stig_store::lease::work_name(db, t.id)?, h.words()), h));
                }
            }
        }
    } else if landed_commit.is_some() || d.get("landed").and_then(Value::as_bool) == Some(true) {
        e.state = Some("landed");
    }
    // A finding of the landing check without a source work names the target's tip, not a work's commit.
    let finding = d.get("kind").is_some_and(Value::is_string) && d.get("severity").is_some();
    if e.state == Some("landed") && !(finding && n.source_txn.is_none()) {
        if let Some(c) = &landed_commit {
            // A landing's merge commit: the newest commit of the work it merged (its second parent's history, not the
            // target's); a fast-forward or a rebase: the commit itself.
            e.commit_message = memo.subject(ctx, &format!("{c}^2 ^{c}^1")).or_else(|| memo.subject(ctx, c));
        }
    }
    // Why you.
    let path = n.path.clone().unwrap_or_default();
    if let Some(ws) = d.get("why").and_then(Value::as_array) {
        for w in ws {
            e.why_you.push(Touch {
                path: w.get("path").and_then(Value::as_str).unwrap_or(&path).to_string(),
                lines: range_of(w.get("lines")),
                how: w.get("how").and_then(Value::as_str).unwrap_or("read").to_string(),
                word: w.get("word").and_then(Value::as_str).map(str::to_string),
            });
        }
    } else if let Some(u) = d.get("use").filter(|u| u.get("path").is_some_and(Value::is_string)) {
        let symbol = d.get("changes").and_then(Value::as_array).and_then(|a| a.first()).and_then(|c| c.get("symbol")).and_then(Value::as_str).map(str::to_string);
        e.why_you.push(Touch { path: u["path"].as_str().unwrap_or_default().to_string(), lines: range_of(u.get("range")), how: "calls".into(), word: symbol });
    } else if !path.is_empty() {
        let mine = range_of(d.get("mine")).or_else(|| range_of(d.get("lines")));
        let wrote = n.kind == "ww" || (n.kind == "write_skew" && d.get("direction").and_then(Value::as_str) == Some("outgoing"));
        if let Some(t) = n.recipient_txn {
            let (r, w) = revs(db, t, &path)?;
            let how = if wrote || (r.is_none() && w.is_some()) { "wrote" } else { "read" };
            if r.is_some() || w.is_some() {
                e.why_you.push(Touch { path: path.clone(), lines: mine, how: how.into(), word: None });
            }
        }
    }
    // Order (not for a duplicate: which of the two wrote it first changes nothing about it).
    if let (Some(t), false) = (n.recipient_txn, n.kind == "duplicate") {
        let change = match n.source_call {
            Some(c) => db.one::<Option<i64>>("SELECT COALESCE(rev_post, rev_pre) FROM call WHERE id = ?", [c])?.flatten(),
            None => None,
        }
        .or(n.created_rev);
        let (mut read, mut write) = (None, None);
        let mut files: Vec<&str> = e.why_you.iter().map(|w| w.path.as_str()).collect();
        if files.is_empty() && !path.is_empty() {
            files.push(&path);
        }
        files.dedup();
        for f in files {
            let (r, w) = revs(db, t, f)?;
            read = read.max(r);
            write = write.max(w);
        }
        let relation = match (change, write, read) {
            (Some(c), Some(w), _) if c > w => "after-write",
            (Some(_), Some(_), _) => "before-write",
            (Some(c), None, Some(r)) if c > r => "after-read",
            (Some(_), None, Some(_)) => "before-read",
            _ => "none",
        };
        e.order = Some(Order { change, read, write, relation });
    }
    // Where it stands.
    if e.state == Some("landed") {
        let head = match n.recipient_txn.and_then(|t| db.get_txn(t).ok().flatten()) {
            Some(t) => match mascc_stig_git::kinds::content(&t.workspace).and_then(|c| c.head()) {
                Some(h) => Some(h),
                None => head_of(db, t.id)?,
            },
            None => None,
        };
        if let (Some(c), Some(h)) = (&landed_commit, &head) {
            e.merged = memo.is_ancestor(ctx, c, h);
        }
        // The landing check's own finding: its level says whether it blocks (until the work is fixed).
        e.blocks_landing = match d.get("level").and_then(Value::as_str) {
            Some("error") => Some(true),
            Some(_) => Some(false),
            None => None,
        };
    } else if matches!(e.state, Some("uncommitted" | "committed")) {
        e.merged = Some(false);
        e.blocks_landing = Some(false);
    }
    // What to do.
    // What to do: the action in plain words, then (optionally) how to look, which the hook takes out where the agent
    // can't run it.
    let wrote = e.order.as_ref().is_some_and(|o| o.write.is_some()) || e.why_you.iter().any(|t| matches!(t.how.as_str(), "wrote" | "uses" | "calls"));
    let touched = e.why_you.iter().find(|t| t.path == path).or(e.why_you.first()).map(|t| lines_text(&t.path, t.lines));
    e.todo = match e.state {
        Some("uncommitted" | "committed") if !path.is_empty() => {
            let act = if wrote {
                format!("account for their change before you change {} again", touched.as_deref().unwrap_or(&path))
            } else {
                format!("account for their change before you rely on what you read in {}", touched.as_deref().unwrap_or(&path))
            };
            Some(format!("{act}. See their change: `mascc diff --uncommitted {path}`."))
        }
        Some("landed") => {
            let act = match (e.merged, &touched) {
                (Some(true), Some(t)) => format!("read {t} again before you change it"),
                (Some(true), None) => "read what changed again before you change it".to_string(),
                _ => "make your change fit it: your landing will be checked against it".to_string(),
            };
            Some(format!("{act}. `mascc check` says whether your work still conflicts with it."))
        }
        _ => None,
    };
    Ok(Some(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_is_short_and_says_only_what_is_known() {
        let e = Envelope {
            agent: Some("bob".into()),
            user: Some("ann".into()),
            task: Some("docs".into()),
            commit_message: None,
            state: Some("uncommitted"),
            active: Some(true),
            why_you: vec![Touch { path: "README.md".into(), lines: Some((5, 5)), how: "uses".into(), word: Some("install".into()) }],
            order: Some(Order { change: Some(9), read: None, write: Some(7), relation: "after-write" }),
            merged: Some(false),
            blocks_landing: Some(false),
            todo: Some("account for their change before you change docs/guide.md again. See their change: `mascc diff --uncommitted docs/guide.md`.".into()),
            ..Envelope::default()
        };
        assert_eq!(
            text(&e, "docs/guide.md: bob changed line 5."),
            vec![
                "  Their work: user ann; task \"docs\"; uncommitted, still being worked on.".to_string(),
                "  For you: It may concern you: a name matches, mascc did not check more.".to_string(),
                "  Do: account for their change before you change docs/guide.md again. See their change: `mascc diff --uncommitted docs/guide.md`.".to_string(),
            ]
        );
        assert_eq!(text(&e, "x\n  See their current code: `mascc diff --uncommitted f`").len(), 2, "no second command");
        assert!(text(&Envelope::default(), "x").is_empty());
        // Another host's work: its host and global id are data in `who`, never in the text.
        // Idle (spec/store.md §5.4): how long, instead of whether it is worked on.
        let idle = Envelope { idle_since: Some(0), at: Some(179 * 3_600_000), active: Some(false), ..e.clone() };
        assert_eq!(text(&idle, "x")[0], "  Their work: user ann; task \"docs\"; uncommitted, idle for 7 days.");
        assert_eq!(Envelope::from_json(&idle.to_json()).map(|x| (x.idle_since, x.at)), Some((Some(0), Some(179 * 3_600_000))));
        let foreign = Envelope { host: Some("ha".into()), work: Some("ha:7".into()), ..e.clone() };
        let j = foreign.to_json();
        assert_eq!((j["who"]["host"].as_str(), j["who"]["work"].as_str()), (Some("ha"), Some("ha:7")), "{j}");
        assert_eq!(Envelope::from_json(&j).as_ref(), Some(&foreign));
        assert_eq!(text(&foreign, "x"), text(&e, "x"));
        // Overlapping lines keep the stronger words.
        let lines = Envelope { why_you: vec![Touch { path: "README.md".into(), lines: Some((5, 5)), how: "wrote".into(), word: None }], ..e.clone() };
        // Not landed: in another workspace, so nothing the agent built on changed; the two meet when both land.
        assert_eq!(text(&lines, "x")[1], "  For you: Your change to README.md line 5 and theirs will be combined when both land; check they fit together.");
        // The same lines changed by both (the text says so): they do not simply combine.
        assert_eq!(
            text(&lines, "x: bob changed line 5. Whoever integrates second will have to resolve a conflict there; keep your change minimal, or coordinate.")[1],
            "  For you: Your change to README.md line 5 and theirs overlap: they conflict when the second of you lands."
        );
        let read = Envelope { why_you: vec![Touch { how: "read".into(), ..lines.why_you[0].clone() }], order: Some(Order { relation: "after-read", ..e.order.clone().unwrap() }), ..lines.clone() };
        assert_eq!(text(&read, "x")[1], "  For you: What you read in README.md line 5 does not have their change: they have not landed it.");
        let none = Envelope { order: None, why_you: vec![], ..e.clone() };
        assert_eq!(text(&none, "x")[1], "  For you: Nothing is decided until one of you lands.");
        // Landed: visible to the agent, so what it built is stale.
        let landed = Envelope { state: Some("landed"), merged: Some(false), blocks_landing: Some(false), active: None, ..lines.clone() };
        assert_eq!(
            text(&landed, "x")[1],
            "  For you: It came after your write of README.md line 5: what you built is stale. Your workspace does not have it yet. It doesn't block your landing."
        );
        let after = Envelope { merged: Some(true), order: Some(Order { relation: "before-write", ..e.order.clone().unwrap() }), ..landed };
        assert_eq!(text(&after, "x")[1], "  For you: Your write of README.md line 5 came after it. Your workspace has it. It doesn't block your landing.");
    }
}
