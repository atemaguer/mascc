//! Conformance: a same-lines conflict between works of two hosts is what it is on one machine (spec/distributed.md §2
//! "Another host's work in a warning"). Two works of one base both replace lines 10–20 of `src/x.txt` with different
//! text, Bob's first. On one machine Bob is told one `ww` conflict: whoever integrates second will have to resolve a
//! conflict, and the two changes overlap (not "will be combined when both land"). Across hosts (two state directories
//! with their own `MASCC_MACHINE`, each with its own bare repository cloned from one bare remote, `mascc sync --once`
//! between them), Bob's next hook after hb applied ha's log says the same, under `sync.content: full` and `metadata`
//! alike: the same kind, host severity, rank, tier, lines, warning id and verdict; and the warning names Alice's task
//! key (`other.task`), the host that continues her work (`other.host`) and its global id (`other.work`), in the hook's
//! answer and in the findings feed. The same as SuperTag runs it: shared stores (`MASCC_STORE`), the generic hook run
//! from the bare state repository, attached works with a directory and with none.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use serde_json::{json, Value};

const TASK_A: &str = "t/alice-x";
const TASK_B: &str = "t/bob-x";

fn x_text() -> String {
    (1..=30).map(|i| format!("line {i} of x\n")).collect()
}

/// Lines 10–20 of x, the text both works replace.
fn x_10_20() -> String {
    (10..=20).map(|i| format!("line {i} of x\n")).collect()
}

fn replacement(who: &str) -> String {
    (10..=20).map(|i| format!("{who} rewrote line {i}\n")).collect()
}

fn files() -> Vec<(&'static str, String)> {
    vec![("src/x.txt", x_text()), ("README.md", "# demo\n".to_string())]
}

fn world() -> (Sandbox, PathBuf, String) {
    let f = files();
    let refs: Vec<(&str, &str)> = f.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let sb = Sandbox::with(RepoOptions::new().files(&refs).no_setup());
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
}

impl<'a> Host<'a> {
    fn new(sb: &'a Sandbox, remote: &Path, name: &'static str) -> Host<'a> {
        let home = sb.base.join(format!("host-{name}")).join(".mascc");
        fs::create_dir_all(&home).unwrap();
        let repo = sb.base.join(format!("host-{name}")).join("repo.git");
        git(&sb.base, &["clone", "-q", "--bare", remote.s(), repo.s()]);
        let h = Host { sb, name, home, repo };
        let r = h.mascc(&["setup", "--no-hooks"]);
        assert_eq!(r.code, 0, "setup on {name}: {}{}", r.stdout, r.stderr);
        h
    }

    fn mascc(&self, args: &[&str]) -> Run {
        self.sb.mascc_with(args, &self.repo, None, &[(env::HOME, self.home.s()), (env::MACHINE, self.name)])
    }

    fn sync(&self) -> Value {
        let r = self.mascc(&["sync", "--once", "--json"]);
        assert_eq!(r.code, 0, "sync on {}: {}{}", self.name, r.stdout, r.stderr);
        serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("sync --json ({e}): {}", r.stdout))
    }

    /// A checkout of `base` attached for `task` under `content`: its directory and workspace id.
    fn attach(&self, dir: &str, base: &str, task: &str, agent: &str, content: &str) -> (PathBuf, String) {
        let d = self.sb.base.join(format!("host-{}", self.name)).join(dir);
        fs::create_dir_all(&d).unwrap();
        for (f, text) in files() {
            self.sb.write_file(&d, f, &text);
        }
        let r = self.mascc(&["workspace", "attach", d.s(), "--repo", self.repo.s(), "--base", base, "--task", task, "--agent", agent, "--content", content]);
        assert_eq!(r.code, 0, "attach on {}: {}{}", self.name, r.stdout, r.stderr);
        (d, r.stdout.trim().to_string())
    }

    /// The agent of an attached work. `task_env`: its hooks have `MASCC_TASK` (else the work has the attach's key).
    fn agent(&self, session: &str, dir: &Path, id: &str, task: &str, agent: &str, task_env: bool) -> ClaudeAgent<'a> {
        let a = ClaudeAgent::new(self.sb, session, dir)
            .env(env::HOME, self.home.s())
            .env(env::MACHINE, self.name)
            .env("MASCC_REPO", self.repo.s())
            .env("MASCC_WORKSPACE", id)
            .env(env::AGENT, agent)
            .env("MASCC_ANSWER", "full");
        if task_env {
            a.env(env::TASK, task)
        } else {
            a
        }
    }
}

/// What b was told about a's work: its next hook's answer (`MASCC_ANSWER=full`), and the feed, read before it.
#[derive(Debug)]
struct Told {
    /// The answer's warning object.
    warning: Value,
    /// The feed's object (`findings --all --json`).
    feed: Value,
    /// The text the agent read.
    text: String,
}

/// The warning objects a hook answer carries (MASCC_ANSWER=full) about `path`.
fn answer_warnings(r: &CallResult, path: &str) -> Vec<Value> {
    std::iter::once(&r.pre)
        .chain(r.post.as_ref())
        .filter_map(|h| serde_json::from_str::<Value>(&h.stdout).ok())
        .flat_map(|a| a["mascc"]["warnings"].as_array().cloned().unwrap_or_default())
        .filter(|w| w["path"] == path)
        .collect()
}

/// The feed's warning about `path` for b's work (`findings --all --json`).
fn feed_warning(h: &Host, path: &str) -> Value {
    let r = h.mascc(&["findings", "--all", "--json"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    let all: Vec<Value> = v["works"].as_array().unwrap().iter().flat_map(|w| w["warnings"].as_array().cloned().unwrap_or_default()).filter(|w| w["path"] == path && w["other"]["agent"] == "alice").collect();
    assert_eq!(all.len(), 1, "one warning for Bob about {path}: {v:#}");
    all[0].clone()
}

/// Both works read x, then both replace its lines 10–20, Bob first: Alice's change reaches Bob's store after his own.
/// `content`: None for one machine (both works on one store), else two hosts under that content policy, Alice on ha and
/// Bob on hb, ha syncing then hb (which applies ha's log). Then Bob's next hook tells him.
fn scenario(content: Option<&str>, task_env: bool) -> Told {
    let (sb, remote, base) = world();
    let ha = Host::new(&sb, &remote, "ha");
    let hb = match content {
        Some(_) => Host::new(&sb, &remote, "hb"),
        None => Host { sb: &sb, name: "ha", home: ha.home.clone(), repo: ha.repo.clone() },
    };
    let c = content.unwrap_or("full");
    let (da, ida) = ha.attach("attempt-a", &base, TASK_A, "alice", c);
    let (db_, idb) = hb.attach("attempt-b", &base, TASK_B, "bob", c);
    let alice = ha.agent("s-alice", &da, &ida, TASK_A, "alice", task_env);
    let bob = hb.agent("s-bob", &db_, &idb, TASK_B, "bob", task_env);
    alice.start();
    bob.start();
    alice.read("src/x.txt");
    bob.read("src/x.txt");
    let quiet = bob.edit("src/x.txt", &x_10_20(), &replacement("bob"));
    assert!(answer_warnings(&quiet, "src/x.txt").is_empty(), "nothing yet: {}", quiet.context);
    alice.edit("src/x.txt", &x_10_20(), &replacement("alice"));
    if content.is_some() {
        ha.sync();
        let r = hb.sync();
        assert_eq!(r["applied"][0]["host"], "ha", "{r:#}");
    }
    let feed = feed_warning(&hb, "src/x.txt");
    let told = bob.read("README.md");
    let w = answer_warnings(&told, "src/x.txt");
    assert_eq!(w.len(), 1, "one warning about x ({content:?}): {w:#?}\n{}", told.context);
    Told { warning: w[0].clone(), feed, text: told.context.clone() }
}

/// The verdict of the text about x: whether its first line says that whoever integrates second resolves a conflict,
/// and its `For you:` line. (The rest of the first line says what mascc saw: judged by names where the text of the
/// other work is at hand, by lines under `sync.content: metadata`.)
fn x_lines(text: &str) -> (bool, String) {
    let first = text.lines().find(|l| l.starts_with("- ") && l.contains("src/x.txt")).unwrap_or_default();
    let for_you = text.lines().find(|l| l.trim_start().starts_with("For you:")).unwrap_or_default().to_string();
    (first.contains("Whoever integrates second will have to resolve a conflict there"), for_you)
}

/// spec/distributed.md §2 "Another host's work in a warning": both works replace lines 10–20 of one file with different
/// text. On one machine Bob is told one same-lines conflict; across two hosts, under `sync.content: full` and
/// `metadata`, Bob's next hook after hb applied ha's log tells him the same: the same kind, host severity, rank, tier,
/// lines and id, the verdict that whoever integrates second resolves a conflict (not that the changes will be
/// combined), and the other work's task key, host and global id, in the hook's answer and in the feed.
#[test]
fn a_same_lines_replacement_on_two_hosts_is_the_one_machine_conflict_in_full_and_metadata_mode() {
    let one = scenario(None, true);
    let lines1 = x_lines(&one.text);
    assert!(lines1.0, "one machine: {}", one.text);
    assert!(!one.text.contains("will be combined"), "one machine: {}", one.text);
    assert!(lines1.1.contains("overlap: they conflict when the second of you lands"), "one machine: {}", one.text);
    assert_eq!((one.warning["kind"].as_str(), one.warning["severity"].as_str(), one.warning["rank"].as_str()), (Some("ww"), Some("conflict"), Some("high")), "{:#}", one.warning);
    assert_eq!(one.warning["other"]["task"], TASK_A, "{:#}", one.warning);
    assert_eq!(one.warning["other"]["host"], "ha", "{:#}", one.warning);
    let work_a = one.warning["other"]["work"].as_str().unwrap_or_else(|| panic!("other.work: {:#}", one.warning)).to_string();
    assert!(work_a.starts_with("ha:"), "a's global id: {work_a}");
    for content in ["full", "metadata"] {
        let two = scenario(Some(content), true);
        for k in ["id", "kind", "severity", "rank", "tier", "lines"] {
            assert_eq!(two.warning[k], one.warning[k], "{content}: {k}: two hosts {:#}\none machine {:#}", two.warning, one.warning);
        }
        assert_eq!(x_lines(&two.text), lines1, "{content}: the same verdict as on one machine:\n{}\none machine:\n{}", two.text, one.text);
        assert_eq!(two.warning["other"]["task"], TASK_A, "{content}: other.task is a's task key: {:#}", two.warning);
        assert_eq!(two.warning["other"]["host"], "ha", "{content}: other.host: {:#}", two.warning);
        assert!(two.warning["other"]["work"].as_str().is_some_and(|w| w.starts_with("ha:")), "{content}: other.work, a's global id: {:#}", two.warning);
        assert_eq!(two.feed["id"], two.warning["id"], "{content}: the feed's warning is the one delivered: {:#}", two.feed);
        assert_eq!(two.feed["other"], two.warning["other"], "{content}: the feed's other");
    }
}

/// A host that attaches its works with `--task` and does not set `MASCC_TASK` in their hooks: the work has the attach's
/// task key all the same, on its host and on the others, so the warning names it and has the same id everywhere.
#[test]
fn a_work_attached_for_a_task_has_its_key_without_mascc_task_on_every_host() {
    let one = scenario(None, false);
    assert_eq!(one.warning["other"]["task"], TASK_A, "one machine: {:#}", one.warning);
    let with_env = scenario(None, true);
    assert_eq!(one.warning["id"], with_env.warning["id"], "the id is the task's");
    for content in ["full", "metadata"] {
        let two = scenario(Some(content), false);
        assert_eq!(two.warning["id"], one.warning["id"], "{content}: {:#}", two.warning);
        assert_eq!(two.warning["other"]["task"], TASK_A, "{content}: {:#}", two.warning);
    }
}

/// A host as SuperTag runs one: a shared store (`MASCC_STORE`, one `mascc setup` per store, from the bare state
/// repository), works attached with `--repo` from that repository, and the agents' events sent to `mascc hook --agent
/// generic` with `MASCC_TASK` (the attach's task), `MASCC_WORKSPACE`, `MASCC_AGENT`, `MASCC_STORE` and `MASCC_MACHINE`.
struct StoreHost<'a> {
    sb: &'a Sandbox,
    name: &'static str,
    home: PathBuf,
    store: PathBuf,
    repo: PathBuf,
    remote_id: String,
}

impl<'a> StoreHost<'a> {
    fn new(sb: &'a Sandbox, remote: &Path, name: &'static str) -> StoreHost<'a> {
        let dir = sb.base.join(format!("store-host-{name}"));
        let home = dir.join(".mascc");
        fs::create_dir_all(&home).unwrap();
        let repo = dir.join("state.git");
        git(&sb.base, &["clone", "-q", "--bare", remote.s(), repo.s()]);
        let remote_id = remote.canonicalize().unwrap().s().trim_end_matches(".git").to_string();
        let h = StoreHost { sb, name, home, store: dir.join("store"), repo, remote_id };
        let r = h.mascc(&["setup"]);
        assert_eq!(r.code, 0, "setup on {name}: {}{}", r.stdout, r.stderr);
        h
    }

    fn env(&self) -> Vec<(&str, &str)> {
        vec![(env::HOME, self.home.s()), (env::MACHINE, self.name), (env::STORE, self.store.s()), ("MASCC_REMOTE_ID", self.remote_id.as_str())]
    }

    fn mascc(&self, args: &[&str]) -> Run {
        self.sb.mascc_with(args, &self.repo, None, &self.env())
    }

    fn sync(&self) -> Value {
        let r = self.mascc(&["sync", "--once", "--json"]);
        assert_eq!(r.code, 0, "sync on {}: {}{}", self.name, r.stdout, r.stderr);
        serde_json::from_str(&r.stdout).unwrap()
    }

    /// The agent's checkout, attached for `task`: with `no_dir`, a clone of the remote at `base` mascc is never told of
    /// (a remote sandbox), attached with `--no-dir`, whose events carry its state.
    fn attach(&self, remote: &Path, base: &str, task: &str, agent: &str, content: &str, no_dir: bool) -> (PathBuf, String) {
        self.attach_in("checkout", remote, base, task, agent, content, no_dir)
    }

    /// [`StoreHost::attach`] in the checkout `name` (two on one host).
    #[allow(clippy::too_many_arguments)]
    fn attach_in(&self, name: &str, remote: &Path, base: &str, task: &str, agent: &str, content: &str, no_dir: bool) -> (PathBuf, String) {
        let d = self.sb.base.join(format!("store-host-{}", self.name)).join(name);
        if no_dir {
            git(&self.sb.base, &["clone", "-q", remote.s(), d.s()]);
            git(&d, &["checkout", "-q", base]);
        } else {
            fs::create_dir_all(&d).unwrap();
            for (f, text) in files() {
                self.sb.write_file(&d, f, &text);
            }
        }
        let mut args = vec!["workspace", "attach"];
        if no_dir {
            args.push("--no-dir");
        } else {
            args.push(d.s());
        }
        args.extend(["--repo", self.repo.s(), "--base", base, "--task", task, "--agent", agent, "--content", content]);
        let r = self.mascc(&args);
        assert_eq!(r.code, 0, "attach on {}: {}{}", self.name, r.stdout, r.stderr);
        (d, r.stdout.trim().to_string())
    }

    /// One generic event of `session` in `dir` (`no_dir`: a sandbox's, no `cwd`, run from the state repository): its
    /// answer.
    fn event(&self, dir: &Path, no_dir: bool, id: &str, task: &str, agent: &str, ev: Value) -> Value {
        let mut env = self.env();
        env.extend([(env::HOOK_MARKER, "1"), ("MASCC_REPO", self.repo.s()), ("MASCC_WORKSPACE", id), (env::TASK, task), (env::AGENT, agent), ("MASCC_STRICT", "1")]);
        let mut ev = ev;
        let cwd = if no_dir { self.repo.as_path() } else { dir };
        if !no_dir {
            ev["cwd"] = json!(dir.s());
        }
        let r = self.sb.mascc_with(&["hook", "--agent", "generic"], cwd, Some(&ev.to_string()), &env);
        assert_eq!((r.code, r.stderr.as_str()), (0, ""), "{ev}");
        serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}", r.stdout))
    }
}

/// A sandbox's state as its host reports it (spec/hooks.md §12 "A work with no directory"): `git diff -U0 --full-index`
/// against the base, per file its blob ids and hunks.
fn sandbox_state(dir: &Path, base: &str) -> Value {
    let diff = git(dir, &["-c", "core.quotePath=false", "diff", "--no-renames", "--full-index", "-U0", "--no-color", base]);
    let mut files: Vec<serde_json::Map<String, Value>> = vec![];
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/") {
            let mut f = serde_json::Map::new();
            f.insert("path".into(), json!(rest.split(" b/").next().unwrap()));
            f.insert("hunks".into(), json!([]));
            files.push(f);
        } else if let (Some(ids), Some(f)) = (line.strip_prefix("index "), files.last_mut()) {
            let (a, b) = ids.split_whitespace().next().unwrap().split_once("..").unwrap();
            f.insert("base".into(), json!(a));
            f.insert("blob".into(), json!(b));
        } else if let (Some(h), Some(f)) = (line.strip_prefix("@@ -"), files.last_mut()) {
            let nums: Vec<&str> = h.split(" @@").next().unwrap().split(" +").collect();
            let side = |s: &str| {
                let mut it = s.split(',');
                let start: i64 = it.next().unwrap().parse().unwrap();
                (start, it.next().map(|c| c.parse::<i64>().unwrap()).unwrap_or(1))
            };
            let ((os, oc), (ns, nc)) = (side(nums[0]), side(nums[1]));
            f["hunks"].as_array_mut().unwrap().push(json!([os, oc, ns, nc]));
        }
    }
    Value::Array(files.into_iter().map(Value::Object).collect())
}

/// SuperTag's two-host journey: each host's agent reads lines 10–20 of x and replaces them (Bob's first), then stops;
/// ha syncs, hb syncs, and Bob's next event tells him. `content`: the works' policy; `no_dir`: remote sandboxes.
fn generic_two_hosts(content: &str, no_dir: bool, calls: Calls) -> (Value, String) {
    let (sb, remote, base) = world();
    let (ha, hb) = (StoreHost::new(&sb, &remote, "ha"), StoreHost::new(&sb, &remote, "hb"));
    let (sa, sbob) = ("9f2c1d0e7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b7c6d5e4f3a2b1c0d", "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e0f1a2b");
    let (ta, tb) = (format!("alpha/{sa}"), format!("alpha/{sbob}"));
    let (da, ida) = ha.attach(&remote, &base, &ta, "alice", content, no_dir);
    let (db_, idb) = hb.attach(&remote, &base, &tb, "bob", content, no_dir);
    let journey = |h: &StoreHost, d: &Path, id: &str, task: &str, agent: &str, session: &str, who: &str| {
        let ev = |v: Value| h.event(d, no_dir, id, task, agent, v);
        ev(json!({"event": "start", "session": session}));
        let read = json!({"session": session, "call": calls.id(session, 1), "tool": "read", "name": "view", "paths": ["src/x.txt"], "lines": [[10, 20]]});
        ev(json!({"event": "pre"}).as_object().unwrap().clone().into_iter().chain(read.as_object().unwrap().clone()).collect());
        ev(json!({"event": "post"}).as_object().unwrap().clone().into_iter().chain(read.as_object().unwrap().clone()).collect());
        let write = json!({"session": session, "call": calls.id(session, 2), "tool": "write", "name": "edit", "paths": ["src/x.txt"]});
        ev(json!({"event": "pre"}).as_object().unwrap().clone().into_iter().chain(write.as_object().unwrap().clone()).collect());
        let p = d.join("src/x.txt");
        fs::write(&p, fs::read_to_string(&p).unwrap().replace(&x_10_20(), &replacement(who))).unwrap();
        let mut post: serde_json::Map<String, Value> = json!({"event": "post"}).as_object().unwrap().clone().into_iter().chain(write.as_object().unwrap().clone()).collect();
        if no_dir {
            post.insert("state".into(), sandbox_state(d, &base));
        }
        let a = ev(Value::Object(post));
        ev(json!({"event": "stop", "session": session}));
        a
    };
    let quiet = journey(&hb, &db_, &idb, &tb, "bob", sbob, "bob");
    assert_eq!(quiet["warnings"], json!([]), "hb knows nothing of ha yet: {quiet:#}");
    journey(&ha, &da, &ida, &ta, "alice", sa, "alice");
    let ra = ha.sync();
    let r = hb.sync();
    let errors = |h: &StoreHost| fs::read_to_string(h.store.join("errors.log")).unwrap_or_default();
    assert_eq!(r["applied"][0]["host"], "ha", "hb: {r:#}\nha: {ra:#}\nha's works: {}\nha's errors: {}", ha.mascc(&["status", "--all", "--json"]).stdout, errors(&ha));
    let a = hb.event(&db_, no_dir, &idb, &tb, "bob", json!({"event": "prompt", "session": sbob}));
    let w: Vec<Value> = a["warnings"].as_array().cloned().unwrap_or_default().into_iter().filter(|w| w["path"] == "src/x.txt").collect();
    assert_eq!(w.len(), 1, "{content}: one warning about x: {a:#}");
    (w[0].clone(), ta)
}

/// spec/distributed.md §2 "Another host's work in a warning", as SuperTag runs it (generic hook, shared stores): the
/// same-lines conflict, with Alice's task key, host and global id, under `full` and `metadata`, with one id.
#[test]
fn a_same_lines_conflict_through_the_generic_hook_and_shared_stores_names_the_other_task() {
    let mut ids = vec![];
    for (content, no_dir) in [("full", false), ("metadata", false), ("full", true), ("metadata", true)] {
        let (w, ta) = generic_two_hosts(content, no_dir, Calls::PerSession);
        let content = format!("{content}{}", if no_dir { ", no directory" } else { "" });
        assert_eq!((w["kind"].as_str(), w["severity"].as_str(), w["rank"].as_str()), (Some("ww"), Some("conflict"), Some("high")), "{content}: {w:#}");
        let text = w["text"].as_str().unwrap_or_default();
        assert!(text.contains("Whoever integrates second will have to resolve a conflict there"), "{content}: {text}");
        assert!(!text.contains("will be combined"), "{content}: {text}");
        assert_eq!(w["other"]["task"].as_str(), Some(ta.as_str()), "{content}: other.task: {w:#}");
        assert_eq!(w["other"]["host"], "ha", "{content}: {w:#}");
        assert!(w["other"]["work"].as_str().is_some_and(|x| x.starts_with("ha:")), "{content}: {w:#}");
        ids.push(w["id"].clone());
    }
    assert!(ids.iter().all(|i| *i == ids[0]), "one id in every mode: {ids:?}");
}

/// The `call` ids of a host's generic events.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Calls {
    /// Unique to the session (`<session>-1`, …).
    PerSession,
    /// Numbered per session, as SuperTag's are (`c-1`, `c-2`, …): every session has a `c-1`.
    Numbered,
}

impl Calls {
    fn id(self, session: &str, n: u32) -> String {
        match self {
            Calls::PerSession => format!("{session}-{n}"),
            Calls::Numbered => format!("c-{n}"),
        }
    }
}

/// How hb gets ha's log.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Refs {
    /// `mascc sync --once` fetches it.
    Sync,
    /// As SuperTag's host does: Alice's work was delivered (committed on her session's branch and pushed, not landed);
    /// the host fetches the remote's `refs/heads/*` and `refs/mascc/*` into hb's state repository and runs `mascc sync
    /// --once --refs-in` from it, so hb's repository has Alice's commit too.
    Delivered,
}

/// What Bob's agent was told about x when it first touched it, after Alice's change: at its read of lines 10–20 (pre
/// and post), and at its replacement of them.
#[derive(Debug)]
struct Touch {
    read: Vec<Value>,
    write: Vec<Value>,
}

/// The x warnings of a generic hook answer.
fn x_warnings(a: &Value) -> Vec<Value> {
    a["warnings"].as_array().cloned().unwrap_or_default().into_iter().filter(|w| w["path"] == "src/x.txt").collect()
}

/// One generic tool event `e` (`pre`, `post`) of `call`.
fn with(e: &str, call: &Value) -> Value {
    let mut v = call.clone();
    v["event"] = json!(e);
    v
}

/// The other order (spec/distributed.md §2 "Applied before touched"): Alice reads lines 10–20 of x and replaces them,
/// and (`content`: two hosts) ha syncs and hb applies ha's log, all BEFORE Bob's agent reads or writes anything. Then
/// Bob reads lines 10–20 and replaces them differently. `content`: None for one machine (both works on ha's store);
/// `attach_late`: Bob's work is attached after hb applied ha's log (else before, as SuperTag's host does).
fn apply_before_touch(content: Option<&str>, no_dir: bool, attach_late: bool, calls: Calls, refs: Refs) -> (Touch, String) {
    let (sb, remote, base) = world();
    let ha = StoreHost::new(&sb, &remote, "ha");
    let hb = match content {
        Some(_) => StoreHost::new(&sb, &remote, "hb"),
        None => StoreHost { sb: &sb, name: "ha", home: ha.home.clone(), store: ha.store.clone(), repo: ha.repo.clone(), remote_id: ha.remote_id.clone() },
    };
    let c = content.unwrap_or("full");
    let (sa, sbob) = ("9f2c1d0e7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b7c6d5e4f3a2b1c0d", "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e0f1a2b");
    let (ta, tb) = (format!("alpha/{sa}"), format!("beta/{sbob}"));
    let (da, ida) = ha.attach_in("checkout-a", &remote, &base, &ta, "alice", c, no_dir);
    let attach_b = || hb.attach_in("checkout-b", &remote, &base, &tb, "bob", c, no_dir);
    let early = (!attach_late).then(attach_b);
    let read = |session: &str| json!({"session": session, "call": calls.id(session, 1), "tool": "read", "name": "view", "paths": ["src/x.txt"], "lines": [[10, 20]]});
    let write = |session: &str| json!({"session": session, "call": calls.id(session, 2), "tool": "write", "name": "edit", "paths": ["src/x.txt"]});
    let replace = |d: &Path, who: &str| {
        let p = d.join("src/x.txt");
        fs::write(&p, fs::read_to_string(&p).unwrap().replace(&x_10_20(), &replacement(who))).unwrap();
    };
    let post_write = |d: &Path, session: &str| {
        let mut p = with("post", &write(session));
        if no_dir {
            p["state"] = sandbox_state(d, &base);
        }
        p
    };
    let alice = |v: Value| ha.event(&da, no_dir, &ida, &ta, "alice", v);
    alice(json!({"event": "start", "session": sa}));
    alice(with("pre", &read(sa)));
    alice(with("post", &read(sa)));
    alice(with("pre", &write(sa)));
    replace(&da, "alice");
    alice(post_write(&da, sa));
    alice(json!({"event": "stop", "session": sa}));
    if refs == Refs::Delivered {
        let clone = sb.base.join("deliver-a");
        git(&sb.base, &["clone", "-q", remote.s(), clone.s()]);
        git(&clone, &["checkout", "-q", "-b", &ta, &base]);
        replace(&clone, "alice");
        git(&clone, &["-c", "user.name=alice", "-c", "user.email=alice@example.com", "commit", "-q", "-am", "alice's change"]);
        git(&clone, &["push", "-q", "origin", &ta]);
    }
    if content.is_some() {
        ha.sync();
        let r = match refs {
            Refs::Sync => hb.sync(),
            Refs::Delivered => {
                git(&hb.repo, &["fetch", "-q", remote.s(), "+refs/heads/*:refs/heads/*", "+refs/mascc/*:refs/mascc/*"]);
                let out = sb.base.join("hb-refs-out");
                let r = hb.mascc(&["sync", "--once", "--json", "--refs-in", hb.repo.s(), "--refs-out", out.s()]);
                assert_eq!(r.code, 0, "sync --refs-in on hb: {}{}", r.stdout, r.stderr);
                serde_json::from_str(&r.stdout).unwrap()
            }
        };
        assert_eq!(r["applied"][0]["host"], "ha", "hb: {r:#}");
    }
    let (db_, idb) = early.unwrap_or_else(attach_b);
    let bob = |v: Value| hb.event(&db_, no_dir, &idb, &tb, "bob", v);
    bob(json!({"event": "start", "session": sbob}));
    let r = [x_warnings(&bob(with("pre", &read(sbob)))), x_warnings(&bob(with("post", &read(sbob))))].concat();
    let pre = bob(with("pre", &write(sbob)));
    replace(&db_, "bob");
    let w = [x_warnings(&pre), x_warnings(&bob(post_write(&db_, sbob)))].concat();
    (Touch { read: r, write: w }, ta)
}

/// Bob's warnings about x, checked against one machine's: one per touch, the same kind, severity, rank, tier, lines
/// and id; never "You changed" at his read; Alice's task key, host and global id; and his replacement told as the
/// same-lines conflict.
fn assert_as_one_machine(what: &str, two: &Touch, one: &Touch, ta: &str) {
    for (label, got, want) in [("read", &two.read, &one.read), ("write", &two.write, &one.write)] {
        assert_eq!(got.len(), want.len(), "{what}: {label}: two hosts {got:#?}\none machine {want:#?}");
        for (g, w) in got.iter().zip(want) {
            for k in ["id", "kind", "severity", "rank", "tier", "lines"] {
                assert_eq!(g[k], w[k], "{what}: {label}: {k}: two hosts {g:#}\none machine {w:#}");
            }
            assert_eq!(g["other"]["task"].as_str(), Some(ta), "{what}: {label}: other.task: {g:#}");
            assert_eq!(g["other"]["host"], "ha", "{what}: {label}: {g:#}");
            assert!(g["other"]["work"].as_str().is_some_and(|x| x.starts_with("ha:")), "{what}: {label}: {g:#}");
        }
    }
    let read = &two.read[0];
    assert_eq!((read["kind"].as_str(), read["severity"].as_str(), read["lines"].clone()), (Some("stale_read"), Some("awareness"), json!([10, 20])), "{what}: read: {read:#}");
    assert!(!read["text"].as_str().unwrap_or_default().contains("You changed"), "{what}: read: {read:#}");
    let w = &two.write[0];
    assert_eq!((w["kind"].as_str(), w["severity"].as_str(), w["rank"].as_str()), (Some("ww"), Some("conflict"), Some("high")), "{what}: write: {w:#}");
    assert!(w["text"].as_str().unwrap_or_default().contains("Whoever integrates second will have to resolve a conflict there"), "{what}: write: {w:#}");
}

/// The one machine's answers, checked on their own.
fn one_machine(attach_late: bool, calls: Calls) -> (Touch, String) {
    let (one, ta) = apply_before_touch(None, false, attach_late, calls, Refs::Sync);
    assert_eq!(one.read.len(), 1, "one machine ({calls:?}): one warning at the read: {one:#?}");
    assert_eq!(one.write.len(), 1, "one machine ({calls:?}): one warning at the write: {one:#?}");
    assert_eq!(one.read[0]["other"]["task"].as_str(), Some(ta.as_str()), "{one:#?}");
    assert_eq!(one.write[0]["severity"], "conflict", "one machine ({calls:?}): {one:#?}");
    (one, ta)
}

/// spec/distributed.md §2 "Applied before touched", as SuperTag's host runs it: hb applies ha's log (fetched with the
/// remote's branches, Alice's delivered one among them, through `--refs-in`) before Bob's agent reads or writes x, and
/// both agents number their calls `c-1`, `c-2` (spec/hooks.md §2 "A call's id"). Bob's read of the lines Alice changed
/// is told as on one machine (naming Alice's work, not "You changed"), and his replacement of them is the same-lines
/// conflict, with Alice's task key, host and global id, under `full` and `metadata`, with a directory and without.
#[test]
fn a_log_applied_before_the_agent_touches_the_lines_warns_as_on_one_machine() {
    let (one, ta) = one_machine(false, Calls::Numbered);
    for content in ["full", "metadata"] {
        for no_dir in [false, true] {
            let (two, _) = apply_before_touch(Some(content), no_dir, false, Calls::Numbered, Refs::Delivered);
            assert_as_one_machine(&format!("{content}{}", if no_dir { ", no directory" } else { "" }), &two, &one, &ta);
        }
    }
}

/// The same with call ids unique to their sessions, ha's log fetched by `mascc sync`, and Bob's work attached before or
/// after hb applied it.
#[test]
fn a_log_applied_before_the_agent_touches_the_lines_warns_as_on_one_machine_however_it_arrives() {
    for calls in [Calls::PerSession, Calls::Numbered] {
        for attach_late in [false, true] {
            let (one, ta) = one_machine(attach_late, calls);
            for content in ["full", "metadata"] {
                let (two, _) = apply_before_touch(Some(content), false, attach_late, calls, Refs::Sync);
                assert_as_one_machine(&format!("{content}, {calls:?}, attached {}", if attach_late { "after" } else { "before" }), &two, &one, &ta);
            }
        }
    }
}

/// spec/hooks.md §2 "A call's id": the earlier order (Bob replaces the lines, then hb applies ha's log) with both
/// agents numbering their calls `c-1`, `c-2`: Alice's applied calls are hers, not Bob's, and Bob is told the conflict.
#[test]
fn numbered_call_ids_on_two_hosts_are_two_calls() {
    for (content, no_dir) in [("full", false), ("metadata", false), ("full", true)] {
        let (w, ta) = generic_two_hosts(content, no_dir, Calls::Numbered);
        assert_eq!((w["kind"].as_str(), w["severity"].as_str(), w["rank"].as_str()), (Some("ww"), Some("conflict"), Some("high")), "{content}: {w:#}");
        assert_eq!(w["other"]["task"].as_str(), Some(ta.as_str()), "{content}: {w:#}");
    }
}
