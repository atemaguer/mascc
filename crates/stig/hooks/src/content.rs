//! The content policy (spec/distributed.md §7 "Content policy"): what of a work leaves its host.
//!
//! - `full`, the default: the log as recorded, and the work-in-progress commits (`refs/mascc/wip/<id>`), so other hosts
//!   judge the work from its text.
//! - `metadata`: **no file content leaves the host** (review R1). The log carries paths, line ranges, blob ids and the
//!   symbol lists this host computes from the text it has; no work-in-progress commit is pushed. Other hosts judge the
//!   work by its lines (as a work with no directory) and by those lists, and their findings say so (`precision`).
//!
//! **The host decides, per work** (review R2). A work's policy is recorded when it is made (`--content` of `workspace
//! attach`, else `MASCC_SYNC_CONTENT` of the process that made it: `txn.content`). An export applies the strictest of
//! the work's, the exporting process's (`mascc sync --content`, `MASCC_SYNC_CONTENT`) and the repository's policy
//! (`sync.content`). Nothing loosens a `metadata`: a policy file can only tighten what the host chose.
//!
//! The reduction is done at export ([`for_export`]): the store keeps what it recorded (this host's own analyses need
//! it), and every batch that leaves it, by any transport, is reduced.

use crate::context::RepoContext;
use mascc_stig_core::policy::{stricter_content, CONTENT_FULL, CONTENT_METADATA};
use mascc_stig_git::hoststate::{self, FileState, FileSymbols, ReportedChange, ReportedSymbol};
use mascc_stig_store::log::{self as slog, Entry, KIND_HOOK, KIND_STATE, KIND_TXN};
use mascc_stig_store::{SqliteStore, Store};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

/// The payload's top-level fields a `metadata` export keeps: what another host needs to record the event (who, which
/// tool, which call, where), never what the tool read, wrote, ran or said.
const PAYLOAD_KEYS: &[&str] = &[
    "hook_event_name",
    "session_id",
    "agent_id",
    "agent_type",
    "tool_name",
    "tool_use_id",
    "tool_input",
    "tool_calls",
    "cwd",
    "model",
    "duration_ms",
    "worktree_path",
    "turn_id",
    "prompt_id",
    "source",
    "permission_mode",
    "stop_hook_active",
    "error",
    crate::generic::HARNESS_FIELD,
    crate::generic::STATE_FIELD,
    crate::generic::VERSION_FIELD,
];

/// The fields of a tool's input a `metadata` export keeps: which files and lines, never text, patterns or commands.
const TOOL_INPUT_KEYS: &[&str] = &["file_path", "path", "paths", "notebook_path", "offset", "limit", "cell_id", "edit_mode", "replace_all", "run_in_background", "mascc_unseen"];

/// The fields of an access's `detail` a `metadata` export keeps (scalars only): how the access was seen, never the
/// text written, the lines a search matched or the command run.
const ACCESS_DETAIL_KEYS: &[&str] = &["via", "created", "binary", "ranges", "source", "approx", "opaque", "traced", "background", "kind", "op", "cell_id", "edit_mode", "deleted", "precision"];

/// The fields of a work event's `detail` a `metadata` export keeps (scalars only).
const TXN_DETAIL_KEYS: &[&str] = &[
    "target", "landed", "base", "head", "base_commit", "from", "to", "via", "explicit", "until", "lease_expires_at", "idle_ms", "after_ms", "auto", "by", "origin", "fromBase",
    "branch", "commit", "callId", "reason",
];

/// What a `metadata` export puts for a withheld text (a failed call's error).
const WITHHELD: &str = "withheld (sync.content: metadata)";

/// The repository's `sync.content` (its policy files; only ever tightened across them). An unreadable policy is an
/// error: a sync can't know whether it may send content.
pub fn repo_content(ctx: &RepoContext) -> Result<&'static str, String> {
    mascc_stig_core::load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir)
        .map(|p| p.sync.content)
        .map_err(|e| format!("reading the repository's policy (its sync.content decides what may leave this host): {e}"))
}

/// The content policy every entry of an export gets at least: the process's (`--content`, `MASCC_SYNC_CONTENT`)
/// tightened by the repository's.
pub fn floor(ctx: &RepoContext, process: Option<&'static str>) -> Result<&'static str, String> {
    Ok(stricter_content(process.unwrap_or(CONTENT_FULL), repo_content(ctx)?))
}

/// The content policy of the work `txn_id` as an export applies it: its own, tightened by `floor`.
pub fn work_policy(db: &SqliteStore, txn_id: i64, floor: &'static str) -> &'static str {
    stricter_content(floor, slog::work_content(db, txn_id).unwrap_or(CONTENT_FULL))
}

/// The workspace an entry is about (its body's `workspace`, or its work's).
fn entry_workspace(e: &Entry) -> Option<&str> {
    let b = &e.body;
    b.get("workspace").or_else(|| b.get("work").and_then(|w| w.get("workspace"))).and_then(|w| w.get("id")).and_then(Value::as_str)
}

/// The content policy of an entry: its work's (by its global id), else the strictest of its workspace's works', each
/// tightened by `floor`.
pub fn entry_policy(db: &SqliteStore, e: &Entry, floor: &'static str) -> &'static str {
    if floor == CONTENT_METADATA || e.body.get("content").and_then(Value::as_str) == Some(CONTENT_METADATA) {
        return CONTENT_METADATA;
    }
    if let Some(t) = e.work.as_deref().and_then(|w| slog::txn_of_global(db, w).ok().flatten()) {
        return work_policy(db, t, floor);
    }
    let Some(ws) = entry_workspace(e) else { return floor };
    let any: Option<i64> = db.one("SELECT 1 FROM txn WHERE workspace_id = ? AND content = 'metadata' LIMIT 1", [ws]).ok().flatten();
    if any.is_some() || slog::workspace_content(db, ws).ok() == Some(CONTENT_METADATA) {
        CONTENT_METADATA
    } else {
        floor
    }
}

/// The entry as an export sends it under `floor`: as recorded (`full`), or reduced to what may leave the host
/// (`metadata`: [`metadata_only`]); under either, without this host's machine-local identifiers (`locals`:
/// [`crate::local_ids`]).
pub fn for_export(db: &SqliteStore, e: Entry, floor: &'static str, locals: &crate::local_ids::Locals) -> Entry {
    let e = if entry_policy(db, &e, floor) == CONTENT_METADATA { metadata_only(e) } else { e };
    locals.scrub(e)
}

/// The entry with no file content (review R1): a hook entry's payload reduced to who, which tool, which call and which
/// files (no `tool_response`, command, prompt, message or text written), its pre-state to paths, line counts, edit
/// ranges and blob ids, its accesses to modes, resources, ranges and blob ids (a search's pattern and matches are not
/// sent: its access is dropped); a work entry's detail to its scalars of known meaning. A `state` entry is made only
/// under `metadata` and carries no text. The body is marked `"content": "metadata"`.
pub fn metadata_only(mut e: Entry) -> Entry {
    let Value::Object(body) = &mut e.body else { return e };
    match e.kind.as_str() {
        KIND_HOOK => {
            if let Some(Value::String(input)) = body.get("input") {
                let reduced = reduce_payload(serde_json::from_str(input).unwrap_or(Value::Null));
                body.insert("input".into(), json!(mascc_stig_core::json::stringify(&reduced)));
            }
            if let Some(Value::Object(c)) = body.get_mut("capture") {
                if let Some(Value::Object(p)) = c.get_mut("preState") {
                    p.remove("texts");
                }
                if let Some(Value::Array(a)) = c.get_mut("accesses") {
                    a.retain(|x| x.get("mode").and_then(Value::as_str) != Some("predicate"));
                    for x in a.iter_mut() {
                        if let Some(Value::Object(d)) = x.get_mut("detail") {
                            keep_scalars(d, ACCESS_DETAIL_KEYS);
                        }
                    }
                }
            }
        }
        KIND_TXN => {
            if let Some(Value::Object(d)) = body.get_mut("detail") {
                keep_scalars(d, TXN_DETAIL_KEYS);
            } else if body.get("detail").is_some_and(|d| !d.is_null()) {
                body.insert("detail".into(), Value::Null);
            }
        }
        _ => {}
    }
    body.insert("content".into(), json!(CONTENT_METADATA));
    e
}

/// Keep only the fields `keys` of `m` whose values are scalars (a string, number, boolean or null).
fn keep_scalars(m: &mut Map<String, Value>, keys: &[&str]) {
    m.retain(|k, v| keys.contains(&k.as_str()) && !v.is_object() && !v.is_array());
}

/// A hook payload reduced to [`PAYLOAD_KEYS`], its tool input to [`TOOL_INPUT_KEYS`] (each call's of a batch too), a
/// failed call's error withheld.
fn reduce_payload(p: Value) -> Value {
    let Value::Object(mut o) = p else { return json!({}) };
    o.retain(|k, _| PAYLOAD_KEYS.contains(&k.as_str()));
    if let Some(i) = o.get_mut("tool_input") {
        reduce_tool_input(i);
    }
    if let Some(Value::Array(calls)) = o.get_mut("tool_calls") {
        for c in calls.iter_mut() {
            if let Value::Object(m) = c {
                m.retain(|k, _| ["tool_use_id", "tool_name", "tool_input"].contains(&k.as_str()));
                if let Some(i) = m.get_mut("tool_input") {
                    reduce_tool_input(i);
                }
            }
        }
    }
    if o.get("error").is_some_and(|e| !e.is_null()) {
        o.insert("error".into(), json!(WITHHELD));
    }
    Value::Object(o)
}

fn reduce_tool_input(i: &mut Value) {
    match i {
        Value::Object(m) => m.retain(|k, v| TOOL_INPUT_KEYS.contains(&k.as_str()) && (k != "paths" || v.as_array().is_some_and(|a| a.iter().all(Value::is_string)))),
        _ => *i = json!({}),
    }
}

// ---------------------------------------------------------------- the state of a metadata work

/// The meta key holding the last published state of an attached work this host reported (`state` entry).
const STATE_SENT: &str = "content-state:";

/// Log a `state` entry for each open work of this host in an attached workspace (with a directory) whose policy under
/// `floor` is `metadata` and whose published state changed since its last report: its files against its base (blob
/// ids and hunks, [`hoststate::of_commits`]) and the symbols this host computes from their text ([`file_symbols`]).
/// That is what other hosts judge it by, instead of its work-in-progress commit. Returns how many were logged.
pub fn report_states(ctx: &RepoContext, db: &SqliteStore, floor: &'static str) -> Result<usize, String> {
    let mut n = 0;
    for a in mascc_stig_git::attached::list(&ctx.data_dir) {
        if a.no_dir {
            continue; // its host reports its state with its events already
        }
        let open: Option<i64> = db
            .one("SELECT id FROM txn WHERE workspace_id = ? AND status = 'open' AND COALESCE(current_host, host) IS (SELECT value FROM meta WHERE key = 'host') ORDER BY id DESC LIMIT 1", [a.id.as_str()])
            .map_err(|e| e.to_string())?;
        let Some(txn) = open else { continue };
        if work_policy(db, txn, floor) != CONTENT_METADATA {
            continue;
        }
        let Some(p) = mascc_stig_git::attached::published_commit(&a) else { continue };
        let key = format!("{STATE_SENT}{}", a.id);
        if db.get_meta(&key).map_err(|e| e.to_string())?.as_deref() == Some(p.as_str()) {
            continue;
        }
        let cwd = a.common_dir.clone();
        let base = mascc_stig_git::git::git_maybe(&cwd, &["rev-parse", "--verify", "--quiet", &format!("{p}^1")]).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| a.base.clone());
        let Some(mut files) = hoststate::of_commits(&cwd, &base, &p) else {
            crate::context::log_error(Some(&ctx.data_dir), &format!("reporting the state of {}: git could not diff {base}..{p} in {cwd}", a.id));
            continue;
        };
        for f in files.iter_mut() {
            f.symbols = file_symbols(&cwd, f);
        }
        let gid = slog::global_id(db, txn).map_err(|e| e.to_string())?;
        let ws = a.workspace();
        let body = json!({
            "workspace": { "id": ws.id, "kind": ws.kind, "machine": ws.machine, "locator": ws.locator },
            "base": base,
            "files": serde_json::to_value(&files).unwrap_or(Value::Null),
            "content": CONTENT_METADATA,
            // A state is kept and read apart from the log (`host-state/<id>.json`): it says its format itself.
            "format": crate::log::log_format(),
        });
        let now = mascc_stig_core::clock::now_ms();
        db.with_tx(|db| {
            slog::append(db, KIND_STATE, gid.as_deref(), now, &body)?;
            db.set_meta(&key, Some(&p))
        })
        .map_err(|e| e.to_string())?;
        n += 1;
    }
    Ok(n)
}

/// The symbols of a changed file, computed from its two texts (here, in `cwd`): the base's definitions whose signature
/// it changed or that it removed, the definitions of its version that its changed lines touch, and the names its
/// changed lines call. None: not a language mascc parses, or a text it can't read.
pub fn file_symbols(cwd: &str, f: &FileState) -> Option<FileSymbols> {
    use mascc_stig_lang::parse::{can_parse_source, lang_for};
    use mascc_stig_lang::symbols::{extract_symbols, signature_changes, symbols_touching, Facet, SignatureChangeKind};
    let lang = lang_for(&f.path)?;
    let text = |oid: &Option<String>| -> Option<String> {
        match oid {
            None => Some(String::new()),
            Some(o) => mascc_stig_git::git::git_bytes(cwd, &["cat-file", "blob", o.as_str()], &[]).ok().map(|b| String::from_utf8_lossy(&b).into_owned()),
        }
    };
    let (before, after) = (text(&f.base)?, text(&f.blob)?);
    if !can_parse_source(&before, lang) || !can_parse_source(&after, lang) {
        return None;
    }
    let mut out = FileSymbols::default();
    if f.base.is_some() {
        for c in signature_changes(&before, &after, lang) {
            out.changed.push(ReportedChange {
                qualname: c.qualname,
                name: c.name,
                kind: c.kind.as_str().to_string(),
                change: if c.change == SignatureChangeKind::Removed { "removed" } else { "changed" }.to_string(),
                lines: [c.old_range[0] as i64, c.old_range[1] as i64],
            });
        }
    }
    let ranges: Vec<[usize; 2]> = match (&f.base, f.hunks()) {
        (None, _) => vec![[1, after.split('\n').count().max(1)]],
        (Some(_), Some(hs)) => hs.iter().filter(|h| h.new.1 >= h.new.0).map(|h| [h.new.0.max(1) as usize, h.new.1.max(1) as usize]).collect(),
        (Some(_), None) => vec![],
    };
    if f.blob.is_some() {
        let symbols = extract_symbols(&after, lang);
        let mut seen = BTreeSet::new();
        for r in &ranges {
            for t in symbols_touching(&symbols, *r) {
                if !seen.insert(t.symbol.qualname.clone()) {
                    continue;
                }
                out.touched.push(ReportedSymbol {
                    qualname: t.symbol.qualname.clone(),
                    kind: t.symbol.kind.as_str().to_string(),
                    lines: [t.symbol.range[0] as i64, t.symbol.range[1] as i64],
                    facets: t.facets.iter().map(|x| if *x == Facet::Signature { "signature" } else { "body" }.to_string()).collect(),
                });
            }
        }
        let lines: Vec<&str> = after.split('\n').collect();
        let mut uses = BTreeSet::new();
        for r in &ranges {
            for l in r[0]..=r[1].min(lines.len()) {
                if l >= 1 {
                    called_names(lines[l - 1], &mut uses);
                }
            }
        }
        out.uses = uses.into_iter().collect();
    }
    Some(out)
}

/// The names a line calls: each identifier followed by `(` that is not a keyword or a definition's own name.
fn called_names(line: &str, out: &mut BTreeSet<String>) {
    const NOT_CALLS: &[&str] = &[
        "if", "for", "while", "switch", "return", "catch", "function", "def", "class", "fn", "match", "elif", "and", "or", "not", "in", "is", "print", "lambda", "with", "assert", "await",
        "yield", "typeof", "new", "super", "async", "else", "try", "except", "raise", "del", "import", "from", "as", "pass", "let", "const", "var",
    ];
    let b = line.as_bytes();
    let mut i = 0;
    let mut prev_word = "";
    while i < b.len() {
        if b[i].is_ascii_alphabetic() || b[i] == b'_' || b[i] == b'$' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$') {
                i += 1;
            }
            let word = &line[start..i];
            let mut j = i;
            while j < b.len() && b[j] == b' ' {
                j += 1;
            }
            let defines = ["def", "function", "class", "fn"].contains(&prev_word);
            if j < b.len() && b[j] == b'(' && !defines && !NOT_CALLS.contains(&word) {
                out.insert(word.to_string());
            }
            prev_word = word;
        } else {
            if !b[i].is_ascii_whitespace() {
                prev_word = "";
            }
            i += 1;
        }
    }
}

/// Apply another host's `state` entry: its work's files, as its host reports them, kept as that work's state here
/// (`host-state/<workspace id>.json`), so this store judges it by its lines, blob ids and symbol lists.
pub fn apply_state(ctx: &RepoContext, db: &SqliteStore, e: &Entry) -> Result<(), String> {
    // The state of a work another host continues now, reported after the handoff by the host that gave it up.
    if slog::stale(db, e).map_err(|e| e.to_string())? {
        return db.with_tx(|db| slog::record_applied(db, e)).map_err(|e| e.to_string());
    }
    let b = &e.body;
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let w = b.get("workspace").filter(|w| w.is_object()).ok_or("no `workspace`")?;
    let ws = mascc_stig_core::Workspace {
        id: s(w, "id").ok_or("the workspace has no id")?,
        repository: mascc_stig_store::repository_of(db.path()),
        kind: s(w, "kind").unwrap_or_else(|| mascc_stig_core::workspace::ATTACHED.to_string()),
        machine: s(w, "machine").unwrap_or_else(|| e.host.clone()),
        locator: s(w, "locator").unwrap_or_default(),
    };
    let base = s(b, "base").ok_or("no `base`")?;
    let given = b.get("files").cloned().unwrap_or(Value::Null);
    let mut files = hoststate::parse(&given).map_err(|m| format!("`files`: {m}"))?;
    if let Value::Array(items) = &given {
        for (f, it) in files.iter_mut().zip(items) {
            f.symbols = it.get("symbols").and_then(|x| serde_json::from_value(x.clone()).ok());
        }
    }
    // Kept before the entry counts as applied: a crash between the two applies it again, which changes nothing.
    hoststate::save(&ws, &hoststate::WorkState { base, coordinator: ctx.cwd(), files, at: e.ts }).map_err(|err| format!("keeping the state of {}: {err}", ws.id))?;
    db.with_tx(|db| slog::record_applied(db, e)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook(input: Value, capture: Value) -> Entry {
        Entry {
            host: "ha".into(),
            seq: 1,
            hlc: 1,
            ts: 1,
            kind: KIND_HOOK.into(),
            work: None,
            body: json!({ "input": mascc_stig_core::json::stringify(&input), "capture": capture, "workspace": {"id": "w"} }),
        }
    }

    #[test]
    fn a_hook_entry_under_metadata_keeps_who_which_tool_and_which_lines_and_no_text() {
        let input = json!({
            "hook_event_name": "PostToolUse", "session_id": "s", "tool_name": "Edit", "tool_use_id": "t1", "cwd": "/w",
            "tool_input": {"file_path": "/w/a.py", "old_string": "SECRET_OLD", "new_string": "SECRET_NEW"},
            "tool_response": {"filePath": "/w/a.py", "originalFile": "SECRET_FILE"},
            "prompt": "SECRET_PROMPT", "last_assistant_message": "SECRET_MSG", "error": "SECRET_ERR",
        });
        let capture = json!({
            "preState": {"files": [{"abs": "/w/a.py", "exists": true, "oid": "0123456789012345678901234567890123456789", "lines": 3}], "texts": {"/w/a.py": "SECRET_PRE"}},
            "accesses": [
                {"mode": "write", "resource": {"kind": "file", "scope": "repo", "path": "a.py", "symbol": "", "facet": "", "predicate": ""}, "line_start": 2, "line_end": 2, "detail": {"source": "patch", "text": "SECRET_TEXT"}},
                {"mode": "exec", "detail": {"command": "echo SECRET_CMD", "opaque": true}},
                {"mode": "predicate", "resource": {"kind": "predicate", "scope": "repo", "path": "", "symbol": "", "facet": "", "predicate": "{\"pattern\":\"SECRET_PAT\"}"}, "detail": {"matches": ["SECRET_MATCH"]}},
            ],
        });
        let e = metadata_only(hook(input, capture));
        let text = e.to_json().to_string();
        assert!(!text.contains("SECRET"), "{text}");
        let p: Value = serde_json::from_str(e.body["input"].as_str().unwrap()).unwrap();
        assert_eq!(p["tool_input"], json!({"file_path": "/w/a.py"}));
        assert_eq!((p["tool_name"].as_str(), p["tool_use_id"].as_str(), p["error"].as_str()), (Some("Edit"), Some("t1"), Some(WITHHELD)));
        let acc = e.body["capture"]["accesses"].as_array().unwrap();
        assert_eq!(acc.len(), 2, "the search is dropped");
        assert_eq!((acc[0]["line_start"].as_i64(), acc[0]["detail"].clone()), (Some(2), json!({"source": "patch"})));
        assert_eq!(e.body["capture"]["preState"]["files"][0]["lines"], 3);
        assert_eq!(e.body["content"], "metadata");
    }

    #[test]
    fn a_work_entry_under_metadata_keeps_its_detail_s_known_scalars() {
        let e = Entry { host: "ha".into(), seq: 1, hlc: 1, ts: 1, kind: KIND_TXN.into(), work: Some("ha:1".into()), body: json!({"event": "commit", "detail": {"target": "main", "landed": "abc", "findings": [{"message": "SECRET"}], "diff": "SECRET"}, "work": {"id": "ha:1"}}) };
        let e = metadata_only(e);
        assert_eq!(e.body["detail"], json!({"target": "main", "landed": "abc"}));
    }

    #[test]
    fn the_names_a_line_calls() {
        let mut s = BTreeSet::new();
        called_names("    total = compute(a, b) + self.rate(x) if check (y) else def_x", &mut s);
        called_names("def foo(a):", &mut s);
        called_names("if (x) { return bar(1) }", &mut s);
        assert_eq!(s.into_iter().collect::<Vec<_>>(), ["bar", "check", "compute", "rate"]);
    }
}
