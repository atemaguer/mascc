//! Conformance: the content policy (spec/distributed.md §7). Under `sync.content: metadata` no file content leaves the
//! host: the remote gets no work-in-progress commit, and the log carries paths, line ranges, blob ids and the symbol
//! lists the owning host computed, never text. Every object pushed is inspected for it. The other host judges the work
//! by its lines (and its findings say so), and by the reported symbols where it would read the text. The host decides
//! (`--content`, `MASCC_SYNC_CONTENT`); the repository's policy can only tighten it.
//!
//! Two hosts here are two state directories (`MASCC_HOME`) with their own `MASCC_MACHINE`, each with its own bare
//! repository cloned from one bare remote, and an attached work on each (as in distributed_sync.rs).

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use serde_json::{json, Value};

const NOTES: &str = "rates\nthe rate is 100\nrefunds are negative\n";
const APP: &str = "def foo(a):\n    return a * 2\n\n\ndef other():\n    return 1\n";
const FILES: &[(&str, &str)] = &[("docs/notes.txt", NOTES), ("README.md", "# demo\n"), ("src/app.py", APP)];

/// What must never leave ha: every one of these strings is only in ha's files, tool calls or prompts.
const SECRETS: &[&str] = &["SECRET_EDIT_7f3a", "SECRET_FILE_9b2c", "SECRET_CMD_1d4e", "SECRET_OUT_5e6f", "SECRET_PROMPT_8a9b", "SECRET_GREP_2c3d"];

fn world() -> (Sandbox, PathBuf, String) {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).no_setup());
    let remote = sb.base.join("remote.git");
    git(&sb.base, &["clone", "-q", "--bare", sb.main.s(), remote.s()]);
    let base = git(&remote, &["rev-parse", "main"]);
    (sb, remote, base)
}

struct Host<'a> {
    sb: &'a Sandbox,
    name: &'static str,
    home: PathBuf,
    repo: PathBuf,
    extra: Vec<(String, String)>,
}

impl<'a> Host<'a> {
    fn new(sb: &'a Sandbox, remote: &Path, name: &'static str) -> Host<'a> {
        Host::with(sb, remote, name, sb.base.join(format!("host-{name}")).join(".mascc"), vec![])
    }

    /// A host whose state directory is `home` (`MASCC_HOME`), its processes with `extra` in their environment.
    fn with(sb: &'a Sandbox, remote: &Path, name: &'static str, home: PathBuf, extra: Vec<(String, String)>) -> Host<'a> {
        fs::create_dir_all(&home).unwrap();
        let repo = sb.base.join(format!("host-{name}")).join("repo.git");
        git(&sb.base, &["clone", "-q", "--bare", remote.s(), repo.s()]);
        let h = Host { sb, name, home, repo, extra };
        let r = h.mascc(&["setup", "--no-hooks"]);
        assert_eq!(r.code, 0, "setup on {name}: {}{}", r.stdout, r.stderr);
        h
    }

    fn env(&self) -> Vec<(&str, &str)> {
        let mut v = vec![(env::HOME, self.home.s()), (env::MACHINE, self.name)];
        v.extend(self.extra.iter().map(|(k, x)| (k.as_str(), x.as_str())));
        v
    }

    fn mascc(&self, args: &[&str]) -> Run {
        self.sb.mascc_with(args, &self.repo, None, &self.env())
    }

    fn sync(&self, extra: &[&str]) -> Value {
        let mut args = vec!["sync", "--once", "--json"];
        args.extend(extra);
        let r = self.mascc(&args);
        assert_eq!(r.code, 0, "sync on {}: {}{}", self.name, r.stdout, r.stderr);
        serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("sync --json ({e}): {}", r.stdout))
    }

    /// A checkout of `base` attached for `task` (`extra`: more attach options): its directory and the attach's JSON.
    fn attach(&self, dir: &str, base: &str, task: &str, extra: &[&str]) -> (PathBuf, Value) {
        let d = self.sb.base.join(format!("host-{}", self.name)).join(dir);
        fs::create_dir_all(&d).unwrap();
        for (f, text) in FILES {
            self.sb.write_file(&d, f, text);
        }
        let mut args = vec!["workspace", "attach", d.s(), "--repo", self.repo.s(), "--base", base, "--task", task, "--agent", self.name, "--json"];
        args.extend(extra);
        let r = self.mascc(&args);
        assert_eq!(r.code, 0, "attach on {}: {}{}", self.name, r.stdout, r.stderr);
        (d, serde_json::from_str(&r.stdout).unwrap())
    }

    fn agent(&self, session: &str, dir: &Path, id: &str, task: &str) -> ClaudeAgent<'a> {
        let mut a = ClaudeAgent::new(self.sb, session, dir)
            .env(env::HOME, self.home.s())
            .env(env::MACHINE, self.name)
            .env("MASCC_REPO", self.repo.s())
            .env("MASCC_WORKSPACE", id)
            .env(env::AGENT, self.name)
            .env(env::TASK, task)
            .env("MASCC_ANSWER", "full");
        for (k, v) in &self.extra {
            a = a.env(k, v);
        }
        a
    }

    fn store(&self) -> PathBuf {
        let r = self.mascc(&["store", "path"]);
        assert_eq!(r.code, 0, "{}", r.stderr);
        PathBuf::from(r.stdout.trim())
    }

    fn state_dir(&self) -> PathBuf {
        self.store().parent().unwrap().to_path_buf()
    }

    fn sql(&self, query: &str) -> Vec<Value> {
        let db = rusqlite::Connection::open_with_flags(self.store(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut st = db.prepare(query).unwrap_or_else(|e| panic!("{query}: {e}"));
        let n = st.column_count();
        st.query_map([], |r| {
            let mut o = serde_json::Map::new();
            for i in 0..n {
                let v = match r.get_ref(i)? {
                    rusqlite::types::ValueRef::Integer(x) => Value::from(x),
                    rusqlite::types::ValueRef::Text(t) => Value::from(String::from_utf8_lossy(t).into_owned()),
                    _ => Value::Null,
                };
                o.insert(r.as_ref().column_name(i).unwrap().to_string(), v);
            }
            Ok(Value::Object(o))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    }

    fn policy(&self, policy: Value) {
        fs::write(self.state_dir().join("policy.json"), policy.to_string()).unwrap();
    }
}

fn mascc_refs(repo: &Path) -> Vec<String> {
    git(repo, &["for-each-ref", "--format=%(refname)", "refs/mascc/"]).lines().map(str::to_string).collect()
}

/// Every object of a repository (loose and packed, reachable or not), with its type and raw bytes.
fn every_object(repo: &Path) -> Vec<(String, String, Vec<u8>)> {
    let list = git(repo, &["cat-file", "--batch-all-objects", "--batch-check=%(objectname) %(objecttype)"]);
    list.lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(oid, kind)| {
            let out = std::process::Command::new("git").args(["cat-file", kind, oid]).current_dir(repo).output().unwrap();
            assert!(out.status.success(), "cat-file {kind} {oid}");
            (oid.to_string(), kind.to_string(), out.stdout)
        })
        .collect()
}

/// The blob id git gives `text`.
fn blob_id(repo: &Path, text: &str) -> String {
    let mut c = std::process::Command::new("git").args(["hash-object", "--stdin"]).current_dir(repo).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    use std::io::Write;
    c.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
}

/// Every value of `key` anywhere in `v`.
fn find_key(v: &Value, key: &str, out: &mut Vec<Value>) {
    match v {
        Value::Object(o) => {
            if let Some(x) = o.get(key) {
                out.push(x.clone());
            }
            o.values().for_each(|x| find_key(x, key, out));
        }
        Value::Array(a) => a.iter().for_each(|x| find_key(x, key, out)),
        _ => {}
    }
}

/// Every finding (an object with `kind` and `precision`) anywhere in a report.
fn collect_findings(v: &Value, out: &mut Vec<Value>) {
    match v {
        Value::Object(o) if o.contains_key("kind") && o.contains_key("precision") => out.push(v.clone()),
        Value::Object(o) => o.values().for_each(|x| collect_findings(x, out)),
        Value::Array(a) => a.iter().for_each(|x| collect_findings(x, out)),
        _ => {}
    }
}

fn warnings(r: &CallResult) -> Vec<Value> {
    std::iter::once(&r.pre).chain(r.post.as_ref()).filter_map(|h| serde_json::from_str::<Value>(&h.stdout).ok()).flat_map(|a| a["mascc"]["warnings"].as_array().cloned().unwrap_or_default()).collect()
}

/// Alice's work on ha is under `metadata` (attached with `--content metadata`): she edits, writes a new file, runs a
/// command, searches and is prompted, each with text only ha may have. After ha's sync, no object on the remote (every
/// object, of every kind) holds any of it, no new version of her files is there, and there is no work-in-progress ref:
/// the log has paths, ranges and blob ids, and a `state` entry. hb applies it: Bob, changing Alice's line, is warned
/// mid-turn, by lines; hb never had her text, keeps her state as reported, and says how precise its findings are.
#[test]
fn under_metadata_no_file_content_leaves_the_host_and_the_other_host_judges_by_lines() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let (da, a) = ha.attach("attempt-a", &base, "t/alice", &["--content", "metadata"]);
    assert_eq!(a["content"], "metadata", "{a:#}");
    let ida = a["id"].as_str().unwrap().to_string();
    let (db_, b) = hb.attach("attempt-b", &base, "t/bob", &[]);
    assert_eq!(b["content"], "full", "{b:#}");
    let idb = b["id"].as_str().unwrap().to_string();
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    let bob = hb.agent("s-bob", &db_, &idb, "t/bob");

    alice.start();
    alice.event("UserPromptSubmit", json!({"prompt": "please set SECRET_PROMPT_8a9b"}));
    alice.read("docs/notes.txt");
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is SECRET_EDIT_7f3a");
    alice.write("src/new.py", "KEY = 'SECRET_FILE_9b2c'\n");
    alice.edit("src/app.py", "    return a * 2\n", "    return a * scale_rate(2)\n");
    alice.bash("echo SECRET_CMD_1d4e > /dev/null", || "SECRET_OUT_5e6f\n".to_string());
    alice.grep("SECRET_GREP_2c3d");
    alice.read("docs/notes.txt");
    let r = ha.sync(&[]);
    assert_eq!((r["push"].as_str(), r["content"].as_str()), (Some("pushed"), Some("full")), "the process asks nothing; the work is metadata: {r:#}");
    assert!(r["states"].as_i64().unwrap_or(0) >= 1, "Alice's state was logged: {r:#}");
    assert!(r["updates"].as_array().unwrap().iter().all(|u| !u["ref"].as_str().unwrap().starts_with("refs/mascc/wip/")), "no wip under metadata: {r:#}");
    assert!(!mascc_refs(&remote).iter().any(|r| r.starts_with("refs/mascc/wip/")), "{:?}", mascc_refs(&remote));

    // Every object on the remote: no secret, and none of Alice's new file versions.
    let objects = every_object(&remote);
    for (oid, kind, bytes) in &objects {
        let text = String::from_utf8_lossy(bytes);
        for s in SECRETS {
            assert!(!text.contains(s), "{kind} {oid} on the remote holds {s}:\n{text}");
        }
    }
    let new_versions: Vec<String> = ["docs/notes.txt", "src/new.py", "src/app.py"].iter().map(|f| blob_id(&remote, &fs::read_to_string(da.join(f)).unwrap())).collect();
    for v in &new_versions {
        assert!(!objects.iter().any(|(oid, _, _)| oid == v), "a new version of Alice's files ({v}) is on the remote");
    }
    // What it does carry: the edit's lines and blob ids, and the work's state.
    let log = objects.iter().filter(|(_, k, b)| k == "blob" && String::from_utf8_lossy(b).starts_with("{\"format\":\"mascc-log/1\"")).map(|(_, _, b)| String::from_utf8_lossy(b).into_owned()).collect::<Vec<_>>().join("\n");
    assert!(log.contains(&new_versions[0]), "the log names the new version of docs/notes.txt by its blob id");
    assert!(log.contains("\"kind\":\"state\"") && log.contains("\"content\":\"metadata\""), "a state entry, marked: {log}");
    let state: Value = log.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|e| e["kind"] == "state").unwrap();
    let app = state["body"]["files"].as_array().unwrap().iter().find(|f| f["path"] == "src/app.py").cloned().unwrap();
    assert_eq!(app["symbols"]["touched"][0]["qualname"], "foo", "the symbols ha computed: {app:#}");
    // Names are what a symbol list is (by design): the names its changed lines call, not the lines.
    assert_eq!(app["symbols"]["uses"], json!(["scale_rate"]), "{app:#}");

    // Bob, on hb: the warning comes from Alice's lines.
    bob.start();
    let r = hb.sync(&[]);
    assert_eq!(r["applied"][0]["host"], "ha", "{r:#}");
    let told = bob.edit("docs/notes.txt", "the rate is 100", "the rate is 102");
    let ws = warnings(&told);
    assert!(told.context.contains("docs/notes.txt") && !ws.is_empty(), "Bob is warned of Alice's lines: {}", told.context);
    for s in SECRETS {
        assert!(!told.context.contains(s), "Bob is never shown Alice's text: {}", told.context);
    }
    // hb has her state as reported (her text: never), and its findings say how they were judged.
    let kept = fs::read_to_string(hb.state_dir().join("host-state").join(format!("{ida}.json"))).unwrap();
    assert!(kept.contains("docs/notes.txt") && kept.contains(&new_versions[0]) && !SECRETS.iter().any(|s| kept.contains(s)), "{kept}");
    let rows = hb.sql("SELECT body_json FROM event_log WHERE host = 'ha'");
    assert!(!rows.is_empty() && rows.iter().all(|r| !SECRETS.iter().any(|s| r["body_json"].as_str().unwrap().contains(s))), "hb's copy of ha's log has no text");
    let r = hb.mascc(&["check", "--live", "--all", "--target", "main", "--json"]);
    let v: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{e}: {}{}", r.stdout, r.stderr));
    let mut found = vec![];
    collect_findings(&v, &mut found);
    let notes: Vec<&Value> = found.iter().filter(|f| f["path"] == "docs/notes.txt").collect();
    assert!(!notes.is_empty(), "hb's check finds the clash: {v:#}");
    assert!(notes.iter().all(|f| f["precision"] == "lines"), "judged by lines: {notes:#?}");
    assert!(found.iter().all(|f| f["precision"] != "symbol"), "nothing judged from text hb hasn't got: {found:#?}");
    assert!(!SECRETS.iter().any(|s| r.stdout.contains(s)), "{}", r.stdout);
    // ha's own store kept everything (its own analyses need it): the reduction is at export only.
    let own = ha.sql("SELECT body_json FROM event_log WHERE host = 'ha'");
    assert!(own.iter().any(|r| r["body_json"].as_str().unwrap().contains("SECRET_EDIT_7f3a")), "ha's own log is as recorded");
    // Another host's work under metadata can't be landed here.
    let r = hb.mascc(&["land", "--record", &base, "--task", "t/alice", "--target", "main"]);
    assert_ne!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("sync.content: metadata") && r.stderr.contains("its host lands it"), "{}", r.stderr);
}

/// The host decides, and nothing loosens a `metadata`: `MASCC_SYNC_CONTENT=metadata` on the sync makes every entry
/// metadata; a repository policy `sync.content: metadata` does too, whatever the host asks (`--content full`); a work
/// attached with `metadata` stays so after an attach with `full`; a policy layer's `full` doesn't undo another's
/// `metadata`. A value other than full or metadata is an error.
#[test]
fn the_host_decides_the_content_policy_and_a_policy_file_only_tightens_it() {
    let (sb, remote, base) = world();
    let ha = Host::new(&sb, &remote, "ha");
    let (da, a) = ha.attach("attempt-a", &base, "t/alice", &[]);
    let ida = a["id"].as_str().unwrap().to_string();
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    alice.start();
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is SECRET_EDIT_7f3a");

    // Bad values.
    let r = ha.sb.mascc_with(&["sync", "--once"], &ha.repo, None, &[(env::HOME, ha.home.s()), (env::MACHINE, "ha"), ("MASCC_SYNC_CONTENT", "some")]);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("MASCC_SYNC_CONTENT") && r.stderr.contains("full or metadata"), "{}", r.stderr);
    let r = ha.mascc(&["sync", "--once", "--content", "partial"]);
    assert_eq!(r.code, 1, "{}", r.stderr);
    let r = ha.mascc(&["workspace", "attach", da.s(), "--repo", ha.repo.s(), "--base", &base, "--task", "t/alice", "--content", "none"]);
    assert_eq!(r.code, 2, "{}", r.stderr);

    // The host's MASCC_SYNC_CONTENT=metadata on the sync: no wip, nothing of the edit.
    let r = ha.sb.mascc_with(&["sync", "--once", "--json"], &ha.repo, None, &[(env::HOME, ha.home.s()), (env::MACHINE, "ha"), ("MASCC_SYNC_CONTENT", "metadata")]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let rep: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(rep["content"], "metadata", "{rep:#}");
    assert!(!mascc_refs(&remote).iter().any(|r| r.starts_with("refs/mascc/wip/")), "{:?}", mascc_refs(&remote));
    assert!(every_object(&remote).iter().all(|(_, _, b)| !String::from_utf8_lossy(b).contains("SECRET_EDIT_7f3a")));

    // The repository's policy says metadata: `--content full` can't raise it, nor can a local layer's `full`.
    ha.policy(json!({"version": 1, "sync": {"content": "metadata"}}));
    let r = ha.mascc(&["policy", "show", "--json"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let shown: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{e}: {}", r.stdout));
    let mut contents = vec![];
    find_key(&shown, "content", &mut contents);
    assert!(contents.contains(&json!("metadata")), "{}", r.stdout);
    alice.edit("docs/notes.txt", "refunds are negative", "refunds are SECRET_FILE_9b2c");
    let r = ha.sync(&["--content", "full"]);
    assert_eq!(r["content"], "metadata", "{r:#}");
    assert!(!mascc_refs(&remote).iter().any(|r| r.starts_with("refs/mascc/wip/")), "{:?}", mascc_refs(&remote));
    assert!(every_object(&remote).iter().all(|(_, _, b)| !String::from_utf8_lossy(b).contains("SECRET_FILE_9b2c")));
    // `sync export` reduces as well.
    let r = ha.mascc(&["sync", "export"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(!r.stdout.contains("SECRET_") && r.stdout.contains("\"content\":\"metadata\""), "{}", r.stdout);

    // Back to the default policy: the work is full again (it was never recorded metadata), and its wip is pushed.
    ha.policy(json!({"version": 1}));
    alice.read("README.md");
    let r = ha.sync(&[]);
    assert_eq!(r["content"], "full", "{r:#}");
    assert!(mascc_refs(&remote).iter().any(|r| r.starts_with("refs/mascc/wip/")), "{:?}", mascc_refs(&remote));

    // Attached with metadata, then again with full: it stays metadata, and the next sync deletes its wip ref.
    let (_, again) = ha.attach("attempt-a", &base, "t/alice", &["--content", "metadata"]);
    assert_eq!(again["content"], "metadata");
    let (_, again) = ha.attach("attempt-a", &base, "t/alice", &["--content", "full"]);
    assert_eq!(again["content"], "metadata", "never loosened: {again:#}");
    alice.read("README.md");
    let r = ha.sync(&["--content", "full"]);
    assert!(r["updates"].as_array().unwrap().iter().any(|u| u["ref"].as_str().unwrap().starts_with("refs/mascc/wip/") && u["new"].is_null()), "its wip ref is deleted: {r:#}");
    assert!(!mascc_refs(&remote).iter().any(|r| r.starts_with("refs/mascc/wip/")), "{:?}", mascc_refs(&remote));
}

/// The symbol lists stand in for the text: Alice (ha, metadata) changes `foo`'s signature; Bob (hb) adds a call of
/// `foo`. hb has no new text of Alice's file, yet Bob's check names the clash from the list ha reported, and says it
/// was judged from names, not from her code.
#[test]
fn a_reported_symbol_list_tells_another_host_of_a_signature_change() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let (da, a) = ha.attach("attempt-a", &base, "t/alice", &["--content", "metadata"]);
    let ida = a["id"].as_str().unwrap().to_string();
    let (db_, b) = hb.attach("attempt-b", &base, "t/bob", &[]);
    let idb = b["id"].as_str().unwrap().to_string();
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    let bob = hb.agent("s-bob", &db_, &idb, "t/bob");
    alice.start();
    alice.edit("src/app.py", "def foo(a):\n    return a * 2\n", "def foo(a, scale):\n    return a * scale\n");
    let r = ha.sync(&[]);
    assert!(r["states"].as_i64().unwrap_or(0) >= 1, "{r:#}");
    bob.start();
    hb.sync(&[]);
    let kept: Value = serde_json::from_str(&fs::read_to_string(hb.state_dir().join("host-state").join(format!("{ida}.json"))).unwrap()).unwrap();
    let app = kept["files"].as_array().unwrap().iter().find(|f| f["path"] == "src/app.py").cloned().unwrap();
    assert_eq!(app["symbols"]["changed"], json!([{"qualname": "foo", "name": "foo", "kind": "function", "change": "changed", "lines": [1, 2]}]), "{app:#}");
    bob.edit("src/app.py", "def other():\n    return 1\n", "def other():\n    return foo(1)\n");
    let r = hb.mascc(&["check", "--live", "--all", "--target", "main", "--json"]);
    let p: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{e}: {}{}", r.stdout, r.stderr));
    let mut found = vec![];
    collect_findings(&p, &mut found);
    let skew: Vec<&Value> = found.iter().filter(|f| f["kind"] == "write_skew").collect();
    assert!(!skew.is_empty(), "Bob's new call of foo against Alice's reported change: {p:#}");
    assert!(skew.iter().all(|f| f["precision"] == "names"), "judged from the list, and says so: {skew:#?}");
    assert!(skew.iter().any(|f| f["message"].as_str().unwrap_or("").contains("as its host reports it")), "{skew:#?}");
}

/// The login of the host whose log must not name it (spec/distributed.md §7 "Machine-local identifiers").
const LOGIN: &str = "zq7login";

/// What no exported string may contain: every directory of the sandbox (the hosts' home and store directories, their
/// repositories and workspaces are all under it), in each of its forms, and the login.
fn machine_local(sb: &Sandbox) -> Vec<String> {
    let mut v = vec![LOGIN.to_string(), sb.base.s().to_string()];
    if let Ok(c) = fs::canonicalize(&sb.base) {
        v.push(c.to_string_lossy().into_owned());
    }
    v
}

fn assert_clean(what: &str, text: &str, local: &[String]) {
    for l in local {
        assert!(!text.contains(l.as_str()), "{what} names {l:?}:\n{text}");
    }
}

/// Every string a host published: each object on the remote (log batches, commits with their messages and trailers,
/// trees, the work-in-progress commits and their content), the remote's ref names.
fn assert_remote_clean(remote: &Path, local: &[String]) {
    for (oid, kind, bytes) in every_object(remote) {
        assert_clean(&format!("{kind} {oid} on the remote"), &String::from_utf8_lossy(&bytes), local);
    }
    assert_clean("the remote's refs", &mascc_refs(remote).join("\n"), local);
}

/// The log entries on the remote of `host`, newest batch last.
fn remote_log(remote: &Path, host: &str) -> Vec<Value> {
    let tip = format!("refs/mascc/hosts/{host}/log");
    let commits = git(remote, &["rev-list", "--reverse", "--first-parent", &tip]);
    commits.lines().flat_map(|c| git(remote, &["cat-file", "blob", &format!("{c}:events.jsonl")]).lines().skip(1).map(|l| serde_json::from_str::<Value>(l).unwrap()).collect::<Vec<_>>()).collect()
}

/// (kind, path, lines, precision) of each finding of a report, sorted.
fn judged(v: &Value) -> Vec<(String, String, String, String)> {
    let mut found = vec![];
    collect_findings(v, &mut found);
    let mut out: Vec<(String, String, String, String)> = found
        .iter()
        .map(|f| (f["kind"].as_str().unwrap_or_default().to_string(), f["path"].as_str().unwrap_or_default().to_string(), f["lines"].to_string(), f["precision"].as_str().unwrap_or_default().to_string()))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Alice's host (ha) has a distinctive home directory (`HOME`), login (`USER`, `LOGNAME`) and store; her work is under
/// `content`. She reads, changes a line Bob read, writes a file, runs a command naming her workspace and her home by
/// absolute path, reads a file of her home (outside her workspace) and searches her workspace by its absolute path. After
/// ha's sync, nothing it published names the home directory, the login, the store, the workspace's absolute path or
/// any other directory of the sandbox: not a log entry, a commit message or trailer, a ref name, `refs.json`, or `mascc
/// sync export`. The paths it names are relative to her workspace; the read outside it is not published. Bob (hb) is
/// judged as before: warned that the line he read changed, then of the line both changed, by lines (metadata) or with
/// her text quoted (full).
fn no_machine_local_identifier_leaves_the_host(content: &str) {
    let (sb, remote, base) = world();
    let home = sb.base.join(format!("home-{LOGIN}"));
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("private.txt"), "a note of the host's\n").unwrap();
    let extra = vec![("HOME".to_string(), home.s().to_string()), ("USER".to_string(), LOGIN.to_string()), ("LOGNAME".to_string(), LOGIN.to_string())];
    let ha = Host::with(&sb, &remote, "ha", sb.base.join(format!("store-{LOGIN}")), extra);
    let hb = Host::new(&sb, &remote, "hb");
    let (da, a) = ha.attach("attempt-a", &base, "t/alice", &["--content", content]);
    assert_eq!(a["content"], content, "{a:#}");
    let ida = a["id"].as_str().unwrap().to_string();
    let (db_, b) = hb.attach("attempt-b", &base, "t/bob", &[]);
    let idb = b["id"].as_str().unwrap().to_string();
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    let bob = hb.agent("s-bob", &db_, &idb, "t/bob");
    let local = machine_local(&sb);

    // Bob reads the line first.
    bob.start();
    bob.read("docs/notes.txt");
    hb.sync(&[]);

    alice.start();
    alice.read("docs/notes.txt");
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    alice.write("src/new.py", "KEY = 1\n");
    let cmd = format!("ls {}/src {}", da.s(), home.s());
    let out = format!("{}/src/app.py\n{}/private.txt\n", da.s(), home.s());
    alice.bash(&cmd, || out.clone());
    let private = home.join("private.txt");
    alice.call("Read", json!({"file_path": private.s()}), || json!({"type": "text", "file": {"filePath": private.s(), "content": "a note of the host's\n", "numLines": 1, "startLine": 1, "totalLines": 1}}));
    alice.call("Grep", json!({"pattern": "rate", "path": da.s(), "output_mode": "files_with_matches"}), || json!({"mode": "files_with_matches", "filenames": [da.join("docs/notes.txt").s()], "numFiles": 1}));
    let r = ha.sync(&[]);
    assert_eq!(r["push"], "pushed", "{r:#}");
    if content == "full" {
        assert!(mascc_refs(&remote).iter().any(|r| r.starts_with("refs/mascc/wip/")), "full publishes the work in progress: {:?}", mascc_refs(&remote));
    }
    assert_remote_clean(&remote, &local);

    // What the log names instead: paths relative to the workspace, no transcript, no locator, no pid.
    let log = remote_log(&remote, "ha");
    let text: String = log.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    let payloads: Vec<Value> = log.iter().filter(|e| e["kind"] == "hook").map(|e| serde_json::from_str::<Value>(e["body"]["input"].as_str().unwrap()).unwrap()).collect();
    assert!(payloads.iter().any(|p| p["tool_input"]["file_path"] == "docs/notes.txt"), "{payloads:#?}");
    assert!(payloads.iter().all(|p| p.get("transcript_path").is_none()), "{payloads:#?}");
    assert!(payloads.iter().filter_map(|p| p["cwd"].as_str()).all(|c| c == "."), "{payloads:#?}");
    let private_read = payloads.iter().find(|p| p["tool_name"] == "Read" && p["hook_event_name"] == "PostToolUse" && p["tool_input"].get("file_path").is_none());
    assert!(private_read.is_some(), "the read of the home's file is published without its path: {payloads:#?}");
    let mut locators = vec![];
    find_key(&Value::Array(log.clone()), "locator", &mut locators);
    assert!(locators.is_empty(), "no workspace directory: {locators:?}");
    let mut pids = vec![];
    find_key(&Value::Array(log.clone()), "pid", &mut pids);
    assert!(pids.is_empty(), "{pids:?}");
    let mut users = vec![];
    find_key(&Value::Array(log.clone()), "user", &mut users);
    assert!(users.iter().all(Value::is_null), "a workspace's user is exported only when given explicitly: {users:?}");
    if content == "full" {
        let grep = payloads.iter().find(|p| p["tool_name"] == "Grep" && p["hook_event_name"] == "PostToolUse").unwrap();
        assert_eq!((grep["tool_input"]["path"].as_str(), grep["tool_response"]["filenames"][0].as_str()), (Some("."), Some("docs/notes.txt")), "{grep:#}");
        let bash = payloads.iter().find(|p| p["tool_name"] == "Bash" && p["hook_event_name"] == "PostToolUse").unwrap();
        assert_eq!(bash["tool_input"]["command"], "ls src ~", "{bash:#}");
        assert_eq!(bash["tool_response"]["stdout"], "src/app.py\n~/private.txt\n", "{bash:#}");
    } else {
        assert!(text.contains("\"content\":\"metadata\""), "{text}");
    }

    // The host's other ways out: `sync export`, and `--refs-out`'s refs.json.
    let r = ha.mascc(&["sync", "export"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_clean("sync export", &r.stdout, &local);
    alice.read("README.md");
    let out_dir = sb.base.join("refs-out");
    ha.sync(&["--refs-out", out_dir.s()]);
    assert_clean("refs.json", &fs::read_to_string(out_dir.join("refs.json")).unwrap(), &local);

    // Bob is judged as before: the line he read changed, then the line both changed.
    let told = bob.read("README.md");
    assert!(told.context.is_empty(), "nothing yet (hb hasn't applied ha's log): {}", told.context);
    let r = hb.sync(&[]);
    assert_eq!(r["applied"][0]["host"], "ha", "{r:#}");
    let told = bob.read("src/app.py");
    assert!(told.context.contains("docs/notes.txt: ha ") && told.context.contains("line 2") && told.context.contains("lines 1–3"), "Bob is told that the line he read changed: {}", told.context);
    // Alice's workspace is named by her agent: it has no directory on hb.
    assert!(!told.context.contains("(workspace"), "{}", told.context);
    let told = bob.edit("docs/notes.txt", "the rate is 100", "the rate is 102");
    assert!(told.context.contains("docs/notes.txt") && !warnings(&told).is_empty(), "Bob is warned of Alice's line: {}", told.context);
    assert_clean("Bob's warning", &told.context, &local);
    let r = hb.mascc(&["check", "--live", "--all", "--target", "main", "--json"]);
    let v: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{e}: {}{}", r.stdout, r.stderr));
    // As before the identifiers were left out (the same scenario, every string as recorded): one write-write finding,
    // on Alice's line.
    assert_eq!(judged(&v), [("ww".to_string(), "docs/notes.txt".to_string(), "[2,2]".to_string(), "lines".to_string())], "{v:#}");
    hb.sync(&[]);
    assert_remote_clean(&remote, &local);
}

#[test]
fn under_metadata_no_machine_local_identifier_leaves_the_host() {
    no_machine_local_identifier_leaves_the_host("metadata");
}

#[test]
fn under_full_no_machine_local_identifier_leaves_the_host() {
    no_machine_local_identifier_leaves_the_host("full");
}
