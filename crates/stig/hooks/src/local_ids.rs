//! Machine-local identifiers (spec/distributed.md §7 "Machine-local identifiers"): what an exported entry never
//! carries, whatever its content policy. A host's log may be read by anyone who can fetch `refs/mascc/*` (a public
//! repository): it names files, lines and symbols, never where they are on its host's disk, who is logged in there, or
//! which process did it.
//!
//! At export ([`Locals::scrub`], after the content policy's reduction, by every transport and `mascc sync export`):
//!
//! - a path the log names as a path (a hook payload's `cwd` and `worktree_path`, a tool input's `file_path`, `path`,
//!   `paths` and `notebook_path`, a pre-state's files, texts and watched files, an access's resource, a work event's
//!   detail) is made relative to the work's root (its workspace's directory, else the repository's root); one outside
//!   that root is not published (the field, the file or the access is dropped);
//! - the hook payload's `transcript_path` (and any `*transcript_path`) is dropped; an access's `detail.pid` and a work
//!   event's `detail.dir` are dropped;
//! - a workspace's `locator` (its directory on its host) is not exported: other hosts know the workspace by its id,
//!   kind, machine and name;
//! - every other string (a command, a tool's output, a message: what `full` publishes) has this host's directories
//!   replaced where they appear: the work's root by the relative path, another workspace of this host by `<ws-…>`, the
//!   repository's root by `<repo>`, its git directory by `<git-dir>`, the store by `<store>`, mascc's home by
//!   `<mascc-home>`, the home directory by `~` (each also in its resolved form: `/var` and `/private/var` are one
//!   directory).
//!
//! The store keeps what it recorded: this host's own analyses need it.

use crate::context::RepoContext;
use mascc_stig_store::log::{Entry, KIND_HOOK, KIND_STATE, KIND_TXN};
use mascc_stig_store::{SqliteStore, Store};
use serde_json::{Map, Value};
use std::path::Path;

/// What stands in for a directory of this host in an exported string.
#[derive(Debug, Clone, Default)]
pub struct Locals {
    /// `(directory, replacement)`, longest first.
    swaps: Vec<(String, String)>,
    /// The repository's root (each of its forms): the root of an entry whose work has no directory.
    repo_root: Vec<String>,
}

/// The work-event detail fields never exported (a directory of this host).
const TXN_DETAIL_DROPPED: &[&str] = &["dir"];
/// The access detail fields never exported (a process id of this host).
const ACCESS_DETAIL_DROPPED: &[&str] = &["pid"];
/// The hook payload's fields that are a path, published relative to the work's root.
const PAYLOAD_PATHS: &[&str] = &["cwd", "worktree_path"];
/// A tool input's fields that are a path (`paths`: a list of them).
const TOOL_INPUT_PATHS: &[&str] = &["file_path", "path", "notebook_path"];

impl Locals {
    /// This host's directories, as the repository `ctx` and its store `db` know them.
    pub fn of(ctx: &RepoContext, db: &SqliteStore) -> Locals {
        let mut swaps: Vec<(String, String)> = vec![];
        let add = |p: &Path, to: String, swaps: &mut Vec<(String, String)>| {
            for f in forms(&p.to_string_lossy()) {
                swaps.push((f, to.clone()));
            }
        };
        let me = mascc_stig_core::this_machine();
        for w in db.all_workspaces().unwrap_or_default() {
            if w.workspace.machine == me && is_absolute(&w.workspace.locator) {
                add(Path::new(&w.workspace.locator), format!("<{}>", w.workspace.id), &mut swaps);
            }
        }
        for a in &ctx.attached {
            add(&a.0, format!("<{}>", a.1.id), &mut swaps);
        }
        add(&ctx.repo.workspace_root, "<repo>".into(), &mut swaps);
        add(&ctx.repo.common_dir, "<git-dir>".into(), &mut swaps);
        add(&ctx.data_dir, "<store>".into(), &mut swaps);
        if let Some(s) = mascc_stig_core::home::shared_store() {
            add(&s, "<store>".into(), &mut swaps);
        }
        add(&mascc_stig_core::home::mascc_home(), "<mascc-home>".into(), &mut swaps);
        if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            add(Path::new(&h), "~".into(), &mut swaps);
        }
        Locals::new(swaps, forms(&ctx.repo.workspace_root.to_string_lossy()))
    }

    fn new(mut swaps: Vec<(String, String)>, repo_root: Vec<String>) -> Locals {
        // A directory too short to be one host's (`/`) is never replaced; the first replacement given for one wins.
        swaps.retain(|(d, _)| d.trim_end_matches('/').len() > 1);
        let mut seen = std::collections::HashSet::new();
        swaps.retain(|(d, _)| seen.insert(d.clone()));
        swaps.sort_by_key(|(d, _)| std::cmp::Reverse(d.len()));
        Locals { swaps, repo_root }
    }

    /// The entry as it may leave this host: no absolute path of it, no transcript, no workspace directory, no pid.
    pub fn scrub(&self, mut e: Entry) -> Entry {
        let root = self.root_of(&e);
        let Value::Object(body) = &mut e.body else { return e };
        match e.kind.as_str() {
            KIND_HOOK => {
                if let Some(Value::String(input)) = body.get("input") {
                    if let Ok(mut p) = serde_json::from_str::<Value>(input) {
                        scrub_payload(&mut p, &root);
                        body.insert("input".into(), Value::String(mascc_stig_core::json::stringify(&p)));
                    }
                }
                if let Some(Value::Object(c)) = body.get_mut("capture") {
                    if let Some(Value::Object(p)) = c.get_mut("preState") {
                        scrub_pre_state(p, &root);
                    }
                    if let Some(Value::Array(a)) = c.get_mut("accesses") {
                        scrub_accesses(a, &root);
                    }
                }
            }
            KIND_TXN => {
                if let Some(Value::Object(d)) = body.get_mut("detail") {
                    d.retain(|k, _| !TXN_DETAIL_DROPPED.contains(&k.as_str()));
                    // A path the event names (a previous directory, `from`): relative to the work's root, else not
                    // published.
                    let keys: Vec<String> = d.iter().filter(|(_, v)| v.as_str().is_some_and(is_absolute)).map(|(k, _)| k.clone()).collect();
                    for k in keys {
                        match d.get(&k).and_then(Value::as_str).and_then(|p| relative(p, &root)) {
                            Some(r) => d.insert(k, Value::String(r)),
                            None => d.shift_remove(&k),
                        };
                    }
                }
            }
            KIND_STATE => {}
            _ => {}
        }
        if let Some(Value::Object(w)) = body.get_mut("workspace") {
            w.shift_remove("locator");
        }
        if let Some(Value::Object(w)) = body.get_mut("work").and_then(|w| w.get_mut("workspace")) {
            w.shift_remove("locator");
        }
        // Whatever else names a directory of this host.
        for v in body.values_mut() {
            self.scrub_strings(v, &root);
        }
        e
    }

    /// The forms of the entry's work's root: its workspace's directory, else the repository's root.
    fn root_of(&self, e: &Entry) -> Vec<String> {
        let b = &e.body;
        let w = b.get("workspace").or_else(|| b.get("work").and_then(|w| w.get("workspace")));
        match w.and_then(|w| w.get("locator")).and_then(Value::as_str).filter(|l| is_absolute(l)) {
            Some(l) => forms(l),
            None => self.repo_root.clone(),
        }
    }

    /// Every string in `v` with this host's directories replaced (the work's root by the relative path).
    fn scrub_strings(&self, v: &mut Value, root: &[String]) {
        match v {
            Value::String(s) => {
                if let Some(t) = self.scrub_str(s, root) {
                    *s = t;
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|x| self.scrub_strings(x, root)),
            Value::Object(o) => o.values_mut().for_each(|x| self.scrub_strings(x, root)),
            _ => {}
        }
    }

    /// `s` with this host's directories replaced; None: none was there.
    pub fn scrub_str(&self, s: &str, root: &[String]) -> Option<String> {
        if !s.contains(['/', '\\']) {
            return None;
        }
        let mut out = s.to_string();
        let mut changed = false;
        // The work's root first, longest form first: `<root>/a` becomes `a`, the root itself `.`.
        let mut roots: Vec<&String> = root.iter().collect();
        roots.sort_by_key(|r| std::cmp::Reverse(r.len()));
        for r in roots {
            let inner = format!("{}/", r.trim_end_matches('/'));
            if let Some(t) = replace_dir(&out, &inner, "", true) {
                out = t;
                changed = true;
            }
            if let Some(t) = replace_dir(&out, r.trim_end_matches('/'), ".", false) {
                out = t;
                changed = true;
            }
        }
        for (d, to) in &self.swaps {
            if let Some(t) = replace_dir(&out, d.trim_end_matches('/'), to, false) {
                out = t;
                changed = true;
            }
        }
        changed.then_some(out)
    }
}

/// `p` and its resolved form (a symbolic link on the way: `/var` and `/private/var` on macOS), without a trailing `/`.
fn forms(p: &str) -> Vec<String> {
    let p = p.trim_end_matches('/');
    if p.is_empty() {
        return vec![];
    }
    let mut out = vec![p.to_string()];
    if let Ok(r) = std::fs::canonicalize(p) {
        let r = r.to_string_lossy().trim_end_matches('/').to_string();
        if r != p && !r.is_empty() {
            out.push(r);
        }
    }
    out
}

/// Is `p` an absolute path (`/…`, `\…`, `C:\…`, `C:/…`)?
pub fn is_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with('/') || p.starts_with('\\') || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
}

/// `p` relative to the root (one of its forms): `.` for the root itself; a relative `p` as it is. None: an absolute
/// path outside the root.
pub fn relative(p: &str, root: &[String]) -> Option<String> {
    if !is_absolute(p) {
        return Some(p.to_string());
    }
    let p = p.trim_end_matches('/');
    for r in root {
        if p == r {
            return Some(".".into());
        }
        if let Some(rest) = p.strip_prefix(r.as_str()).and_then(|x| x.strip_prefix('/')) {
            return Some(rest.to_string());
        }
    }
    None
}

/// `s` with each occurrence of the directory `d` replaced by `to`, where it is a whole directory: what follows it is
/// not more of a name (a letter, digit, `_` or `-`). `inner`: `d` ends in `/`, anything may follow.
fn replace_dir(s: &str, d: &str, to: &str, inner: bool) -> Option<String> {
    if d.is_empty() || !s.contains(d) {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    let mut changed = false;
    while let Some(i) = rest.find(d) {
        let after = &rest[i + d.len()..];
        let whole = inner || !after.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-');
        out.push_str(&rest[..i]);
        if whole {
            out.push_str(to);
            changed = true;
        } else {
            out.push_str(d);
        }
        rest = after;
    }
    out.push_str(rest);
    changed.then_some(out)
}

/// A hook payload: its paths relative to the root (one outside it dropped), its transcript dropped.
fn scrub_payload(p: &mut Value, root: &[String]) {
    let Value::Object(o) = p else { return };
    o.retain(|k, _| !k.ends_with("transcript_path"));
    relative_fields(o, PAYLOAD_PATHS, root);
    if let Some(Value::Object(i)) = o.get_mut("tool_input") {
        scrub_tool_input(i, root);
    }
    if let Some(Value::Array(calls)) = o.get_mut("tool_calls") {
        for c in calls.iter_mut() {
            if let Some(Value::Object(i)) = c.get_mut("tool_input") {
                scrub_tool_input(i, root);
            }
        }
    }
}

fn scrub_tool_input(i: &mut Map<String, Value>, root: &[String]) {
    relative_fields(i, TOOL_INPUT_PATHS, root);
    if let Some(Value::Array(ps)) = i.get_mut("paths") {
        let kept: Vec<Value> = ps.iter().filter_map(|x| match x {
            Value::String(s) => relative(s, root).map(Value::String),
            other => Some(other.clone()),
        }).collect();
        *ps = kept;
    }
}

/// The string fields `keys` of `o` relative to the root; one outside it removed.
fn relative_fields(o: &mut Map<String, Value>, keys: &[&str], root: &[String]) {
    for k in keys {
        let Some(Value::String(s)) = o.get(*k) else { continue };
        match relative(s, root) {
            Some(r) => {
                o.insert((*k).to_string(), Value::String(r));
            }
            None => {
                o.shift_remove(*k);
            }
        }
    }
}

/// A pre-state: its files, texts and watched files relative to the root (one outside it dropped).
fn scrub_pre_state(p: &mut Map<String, Value>, root: &[String]) {
    if let Some(Value::Array(files)) = p.get_mut("files") {
        files.retain_mut(|f| match f.get("abs").and_then(Value::as_str).map(|a| relative(a, root)) {
            Some(Some(r)) => {
                f["abs"] = Value::String(r);
                true
            }
            Some(None) => false,
            None => true,
        });
    }
    if let Some(Value::Object(texts)) = p.get_mut("texts") {
        let kept: Map<String, Value> = std::mem::take(texts).into_iter().filter_map(|(k, v)| relative(&k, root).map(|r| (r, v))).collect();
        *texts = kept;
    }
    if let Some(Value::Array(w)) = p.get_mut("watched") {
        let kept: Vec<Value> = w.iter().filter_map(|x| x.as_str().and_then(|s| relative(s, root)).map(Value::String)).collect();
        *w = kept;
    }
}

/// Accesses: one to a file outside the root (an `external` resource, an absolute path) is not published; a detail's
/// pid is dropped.
fn scrub_accesses(a: &mut Vec<Value>, root: &[String]) {
    a.retain_mut(|x| {
        if let Some(r) = x.get_mut("resource").filter(|r| r.is_object()) {
            if r.get("scope").and_then(Value::as_str) == Some("external") {
                return false;
            }
            if let Some(p) = r.get("path").and_then(Value::as_str).filter(|p| is_absolute(p)) {
                match relative(p, root) {
                    Some(rel) => r["path"] = Value::String(rel),
                    None => return false,
                }
            }
        }
        if let Some(Value::Object(d)) = x.get_mut("detail") {
            d.retain(|k, _| !ACCESS_DETAIL_DROPPED.contains(&k.as_str()));
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn locals() -> Locals {
        Locals::new(
            vec![
                ("/h/zq7/wt-b".into(), "<ws-b>".into()),
                ("/h/zq7/repo".into(), "<repo>".into()),
                ("/h/zq7/repo/.git".into(), "<git-dir>".into()),
                ("/h/zq7/.mascc/repos/k".into(), "<store>".into()),
                ("/h/zq7/.mascc".into(), "<mascc-home>".into()),
                ("/h/zq7".into(), "~".into()),
                ("/".into(), "never".into()),
            ],
            vec!["/h/zq7/repo".into()],
        )
    }

    fn entry(kind: &str, body: Value) -> Entry {
        Entry { host: "ha".into(), seq: 1, hlc: 1, ts: 1, kind: kind.into(), work: None, body }
    }

    #[test]
    fn a_hook_entry_names_paths_relative_to_its_workspace_and_no_transcript_locator_or_pid() {
        let input = json!({
            "hook_event_name": "PostToolUse", "cwd": "/h/zq7/wt-a/src", "transcript_path": "/h/zq7/.claude/projects/-h-zq7-wt-a/s.jsonl",
            "agent_transcript_path": "/h/zq7/.claude/x.jsonl", "worktree_path": "/h/zq7/wt-a",
            "tool_input": {"file_path": "/h/zq7/wt-a/src/a.py", "paths": ["/h/zq7/wt-a/b.py", "/etc/hosts", "c.py"], "command": "cat /h/zq7/wt-a/src/a.py ~/x /h/zq7/notes /h/zq7-other"},
            "tool_calls": [{"tool_input": {"path": "/etc"}}],
            "tool_response": {"filePath": "/h/zq7/wt-a/src/a.py", "stdout": "in /h/zq7/wt-b/z and /h/zq7/.mascc/repos/k/state.db"},
        });
        let capture = json!({
            "preState": {"files": [{"abs": "/h/zq7/wt-a/src/a.py", "exists": true}, {"abs": "/etc/hosts", "exists": true}], "texts": {"/h/zq7/wt-a/src/a.py": "x", "/tmp/y": "y"}, "watched": ["/h/zq7/wt-a/w.py", "/tmp/w"]},
            "accesses": [
                {"mode": "read", "resource": {"kind": "file", "scope": "repo", "path": "src/a.py"}, "detail": {"pid": 4242, "traced": true}},
                {"mode": "read", "resource": {"kind": "file", "scope": "external", "path": "/etc/hosts"}},
                {"mode": "exec", "detail": {"command": "ls /h/zq7/wt-a", "pid": 1}},
            ],
        });
        let body = json!({"input": mascc_stig_core::json::stringify(&input), "capture": capture, "workspace": {"id": "ws-a", "kind": "attached", "machine": "ha", "locator": "/h/zq7/wt-a"}});
        let e = locals().scrub(entry(KIND_HOOK, body));
        let p: Value = serde_json::from_str(e.body["input"].as_str().unwrap()).unwrap();
        assert_eq!(p["cwd"], "src");
        assert_eq!(p["worktree_path"], ".");
        assert!(p.get("transcript_path").is_none() && p.get("agent_transcript_path").is_none(), "{p:#}");
        assert_eq!(p["tool_input"]["file_path"], "src/a.py");
        assert_eq!(p["tool_input"]["paths"], json!(["b.py", "c.py"]));
        assert_eq!(p["tool_input"]["command"], "cat src/a.py ~/x ~/notes /h/zq7-other");
        assert_eq!(p["tool_calls"][0]["tool_input"], json!({}), "a path outside the root is not published");
        assert_eq!(p["tool_response"]["filePath"], "src/a.py");
        assert_eq!(p["tool_response"]["stdout"], "in <ws-b>/z and <store>/state.db");
        let c = &e.body["capture"];
        assert_eq!(c["preState"]["files"], json!([{"abs": "src/a.py", "exists": true}]));
        assert_eq!(c["preState"]["texts"], json!({"src/a.py": "x"}));
        assert_eq!(c["preState"]["watched"], json!(["w.py"]));
        assert_eq!(c["accesses"].as_array().unwrap().len(), 2, "the external read is dropped: {c:#}");
        assert_eq!(c["accesses"][0]["detail"], json!({"traced": true}));
        assert_eq!(c["accesses"][1]["detail"], json!({"command": "ls ."}));
        assert_eq!(e.body["workspace"], json!({"id": "ws-a", "kind": "attached", "machine": "ha"}));
    }

    #[test]
    fn a_work_entry_has_no_locator_no_dir_and_no_path_outside_its_root() {
        let body = json!({"event": "attach", "detail": {"dir": "/h/zq7/wt-a", "from": "/h/zq7/old", "base": "abc", "note": "moved from /h/zq7/wt-a/x"},
            "work": {"id": "ha:1", "workspace": {"id": "ws-a", "locator": "/h/zq7/wt-a", "user": null, "name": "wt-a"}}});
        let e = locals().scrub(entry(KIND_TXN, body));
        assert_eq!(e.body["detail"], json!({"base": "abc", "note": "moved from x"}));
        assert_eq!(e.body["work"]["workspace"], json!({"id": "ws-a", "user": null, "name": "wt-a"}));
    }

    #[test]
    fn an_entry_with_no_directory_is_relative_to_the_repository_and_a_state_entry_loses_its_locator() {
        let body = json!({"event": "commit", "detail": {"from": "/h/zq7/repo/sub"}, "work": {"id": "ha:1", "workspace": {"id": "ws-a", "locator": ""}}});
        let e = locals().scrub(entry(KIND_TXN, body));
        assert_eq!(e.body["detail"], json!({"from": "sub"}));
        let e = locals().scrub(entry(KIND_STATE, json!({"workspace": {"id": "ws-a", "locator": "/h/zq7/wt-a"}, "files": [{"path": "a.py"}]})));
        assert_eq!(e.body, json!({"workspace": {"id": "ws-a"}, "files": [{"path": "a.py"}]}));
    }

    #[test]
    fn a_directory_is_replaced_only_whole() {
        assert_eq!(replace_dir("/a/b /a/bc /a/b/c /a/b.d /a/b-e", "/a/b", "X", false).unwrap(), "X /a/bc X/c X.d /a/b-e");
        assert_eq!(relative("/a/b", &["/a/b".into()]), Some(".".into()));
        assert_eq!(relative("/a/bc", &["/a/b".into()]), None);
        assert_eq!(relative("rel/x", &["/a/b".into()]), Some("rel/x".into()));
        assert!(is_absolute("C:\\x") && is_absolute("\\\\srv\\x") && !is_absolute("x/y"));
    }
}
