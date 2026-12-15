//! Conformance: `mascc sync` over git refs (spec/distributed.md §5 "The sync"). Two hosts here are two state
//! directories (`MASCC_HOME`) with their own `MASCC_MACHINE`, each with its own bare repository cloned from one bare
//! remote (as a host keeps one per base), and an attached work on each: `mascc sync --once` pushes a host's log batch
//! and work-in-progress commits under `refs/mascc/` of the remote, fetches the other's and applies it, so each agent is
//! warned of the other's work at its next step, mid-turn, with the same warning id on both hosts.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use serde_json::Value;

const NOTES: &str = "rates\nthe rate is 100\nrefunds are negative\n";
const FILES: &[(&str, &str)] = &[("docs/notes.txt", NOTES), ("README.md", "# demo\n"), ("src/app.py", "def foo(a):\n    return a * 2\n")];

/// The sandbox's repository, and a bare remote cloned from it.
fn world() -> (Sandbox, PathBuf, String) {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).no_setup());
    let remote = sb.base.join("remote.git");
    git(&sb.base, &["clone", "-q", "--bare", sb.main.s(), remote.s()]);
    let base = git(&remote, &["rev-parse", "main"]);
    (sb, remote, base)
}

/// A host: its state directory and machine, a bare repository of its own cloned from the remote.
struct Host<'a> {
    sb: &'a Sandbox,
    name: &'static str,
    home: PathBuf,
    repo: PathBuf,
    extra: Vec<(String, String)>,
}

impl<'a> Host<'a> {
    fn new(sb: &'a Sandbox, remote: &Path, name: &'static str) -> Host<'a> {
        let home = sb.base.join(format!("host-{name}")).join(".mascc");
        fs::create_dir_all(&home).unwrap();
        let repo = sb.base.join(format!("host-{name}")).join("repo.git");
        git(&sb.base, &["clone", "-q", "--bare", remote.s(), repo.s()]);
        let h = Host { sb, name, home, repo, extra: vec![] };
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

    /// `mascc sync --once --json`, which must succeed; its report.
    fn sync(&self, extra: &[&str]) -> Value {
        let mut args = vec!["sync", "--once", "--json"];
        args.extend(extra);
        let r = self.mascc(&args);
        assert_eq!(r.code, 0, "sync on {}: {}{}", self.name, r.stdout, r.stderr);
        serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("sync --json ({e}): {}", r.stdout))
    }

    /// A host's checkout of `base` attached for `task`: its workspace id.
    fn attach(&self, dir: &str, base: &str, task: &str) -> (PathBuf, String) {
        let d = self.sb.base.join(format!("host-{}", self.name)).join(dir);
        fs::create_dir_all(&d).unwrap();
        for (f, text) in FILES {
            self.sb.write_file(&d, f, text);
        }
        let r = self.mascc(&["workspace", "attach", d.s(), "--repo", self.repo.s(), "--base", base, "--task", task, "--agent", self.name]);
        assert_eq!(r.code, 0, "attach on {}: {}{}", self.name, r.stdout, r.stderr);
        (d, r.stdout.trim().to_string())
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

    fn last_seq(&self) -> i64 {
        self.sql(&format!("SELECT COALESCE(MAX(seq), 0) AS n FROM event_log WHERE host = '{}'", self.name))[0]["n"].as_i64().unwrap()
    }
}

/// The refs under `refs/mascc/` of a repository, by name.
fn mascc_refs(repo: &Path) -> Vec<(String, String)> {
    git(repo, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/mascc/"]).lines().filter_map(|l| l.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string()))).collect()
}

fn has_ref(repo: &Path, r: &str) -> bool {
    mascc_refs(repo).iter().any(|(n, _)| n == r)
}

/// The warnings a hook answer carries (MASCC_ANSWER=full): their ids.
fn warning_ids(r: &CallResult) -> Vec<String> {
    let mut v: Vec<String> = std::iter::once(&r.pre)
        .chain(r.post.as_ref())
        .filter_map(|h| serde_json::from_str::<Value>(&h.stdout).ok())
        .flat_map(|a| a["mascc"]["warnings"].as_array().cloned().unwrap_or_default())
        .filter_map(|w| w["id"].as_str().map(str::to_string))
        .collect();
    v.sort();
    v.dedup();
    v
}

/// The warning ids of a host's feed (every open work's).
fn feed_ids(h: &Host) -> Vec<String> {
    let r = h.mascc(&["findings", "--all", "--json"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    let mut ids: Vec<String> = v["works"].as_array().unwrap().iter().flat_map(|w| w["warnings"].as_array().unwrap().iter().filter_map(|x| x["id"].as_str().map(str::to_string))).collect();
    ids.sort();
    ids
}

/// Two hosts, one bare remote, an attached work on each changing the same line. Each `sync --once` pushes its host's
/// log batch and work in progress, fetches the other's and applies it; each agent is told at its next step, mid-turn;
/// and the warning has the same id on both hosts.
#[test]
fn two_hosts_sync_through_one_remote_and_each_agent_is_warned_mid_turn_with_the_same_id() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let (db_, idb) = hb.attach("attempt-b", &base, "t/bob");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    let bob = hb.agent("s-bob", &db_, &idb, "t/bob");

    // Alice, on ha, changes a line; ha syncs: its log batch and her work in progress are on the remote.
    alice.start();
    alice.read("docs/notes.txt");
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    let r = ha.sync(&[]);
    assert_eq!(r["push"], "pushed", "{r:#}");
    assert_eq!(r["batch"]["to"].as_i64(), Some(ha.last_seq()), "the whole log so far: {r:#}");
    assert!(has_ref(&remote, "refs/mascc/hosts/ha/log"), "{:?}", mascc_refs(&remote));
    assert!(has_ref(&remote, &format!("refs/mascc/wip/{ida}")), "Alice's work in progress: {:?}", mascc_refs(&remote));
    assert!(mascc_refs(&ha.repo).is_empty(), "nothing in the host's repository: the store has its own object database");

    // Bob, on hb, works; hb syncs: it applies ha's log, and pushes its own.
    bob.start();
    bob.read("README.md");
    let r = hb.sync(&[]);
    assert_eq!(r["applied"][0]["host"], "ha", "{r:#}");
    assert_eq!(r["applied"][0]["last"].as_i64(), Some(ha.last_seq()), "{r:#}");
    // Bob changes Alice's line, mid-turn: told at once (hb knows her work now).
    let told_b = bob.edit("docs/notes.txt", "the rate is 100", "the rate is 102");
    let ids_b = warning_ids(&told_b);
    assert!(!ids_b.is_empty() && told_b.context.contains("docs/notes.txt"), "Bob is warned of ha's work: {}", told_b.context);
    hb.sync(&[]);

    // ha syncs: Bob's change reaches it. Alice's warning about it waits for her next step, under the same id in both
    // hosts' feeds; her next step (mid-turn: no prompt, no stop) tells her, with that id.
    let r = ha.sync(&[]);
    assert_eq!(r["applied"][0]["host"], "hb", "{r:#}");
    let (fa, fb) = (feed_ids(&ha), feed_ids(&hb));
    assert!(!fa.is_empty(), "Alice has a warning queued on ha");
    assert_eq!(fa, fb, "the same warning, the same id, queued on both hosts; bob was told {ids_b:?}; hb: {}", hb.mascc(&["findings", "--all", "--json"]).stdout);
    let told_a = alice.read("README.md");
    let ids_a = warning_ids(&told_a);
    assert!(told_a.context.contains("docs/notes.txt"), "Alice is warned of hb's work at her next step: {}", told_a.context);
    assert_eq!(ids_a, fa, "what Alice is told is what both feeds had");
    assert_ne!(ids_a, ids_b, "two warnings (one each way)");
    // Her delivery reaches hb: the queues are empty on both hosts.
    ha.sync(&[]);
    hb.sync(&[]);
    assert!(feed_ids(&ha).is_empty() && feed_ids(&hb).is_empty(), "delivered on both: ha {:?}, hb {:?}", feed_ids(&ha), feed_ids(&hb));
}

/// A host whose user git knows no identity of (a worker with a bare account and no `~/.gitconfig`): its log batches
/// and its work in progress are pushed all the same, each a commit by `mascc <mascc@localhost>` (never a machine-local
/// identity), and the other host applies them. spec/distributed.md §5; tests/no_git_identity.rs.
#[test]
fn a_host_with_no_git_identity_syncs_its_log_and_work_in_progress() {
    let (sb, remote, base) = world();
    sb.without_git_identity();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    alice.start();
    alice.read("docs/notes.txt");
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    let r = ha.sync(&[]);
    assert_eq!(r["push"], "pushed", "{r:#}");
    for name in ["refs/mascc/hosts/ha/log".to_string(), format!("refs/mascc/wip/{ida}")] {
        assert!(has_ref(&remote, &name), "{name}: {:?}", mascc_refs(&remote));
        let who = git(&remote, &["log", "-1", "--format=%an <%ae>%n%cn <%ce>", &name]);
        assert_eq!(who, "mascc <mascc@localhost>\nmascc <mascc@localhost>", "{name}");
    }
    let r = hb.sync(&[]);
    assert_eq!(r["applied"][0]["host"], "ha", "{r:#}");
    assert_eq!(r["applied"][0]["last"].as_i64(), Some(ha.last_seq()), "{r:#}");
}

/// Every file under `dir` with its bytes: what would show any write.
fn listing(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.strip_prefix(dir).unwrap().to_string_lossy().into_owned(), fs::read(&p).unwrap_or_default()));
            }
        }
    }
    out.sort();
    out
}

/// One host keeps a bare repository per base of one remote, all on one store (`MASCC_STORE`): they sync as one host,
/// in one push. mascc writes nothing into those repositories. A repository of another remote, or one with no remote
/// and no `--remote-id`, is refused; so is another `MASCC_MACHINE`, until `sync rehost`.
#[test]
fn several_bare_repositories_share_one_store_sync_as_one_host_and_are_never_written() {
    let (sb, remote, base) = world();
    let store = sb.base.join("store");
    let mut h = Host { sb: &sb, name: "hs", home: sb.base.join("host-hs").join(".mascc"), repo: PathBuf::new(), extra: vec![(env::STORE.to_string(), store.s().to_string())] };
    fs::create_dir_all(&h.home).unwrap();
    let (r1, r2) = (sb.base.join("host-hs/base-1.git"), sb.base.join("host-hs/base-2.git"));
    for r in [&r1, &r2] {
        git(&sb.base, &["clone", "-q", "--bare", remote.s(), r.s()]);
    }
    let before = (listing(&r1), listing(&r2));
    h.repo = r1.clone();
    let r = h.mascc(&["setup"]);
    assert_eq!(r.code, 0, "setup: {}{}", r.stdout, r.stderr);
    assert!(r.stdout.contains(&format!("syncs as host hs with the remote {}", remote.canonicalize().unwrap().s().trim_end_matches(".git"))), "{}", r.stdout);
    let (d1, id1) = h.attach("attempt-1", &base, "t/one");
    h.repo = r2.clone();
    let (d2, id2) = h.attach("attempt-2", &base, "t/two");
    let one = h.agent("s1", &d1, &id1, "t/one").env("MASCC_REPO", r1.s());
    let two = h.agent("s2", &d2, &id2, "t/two");
    one.start();
    one.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    two.start();
    let told = two.edit("docs/notes.txt", "the rate is 100", "the rate is 102");
    assert!(told.context.contains("docs/notes.txt"), "one store: the two works see each other: {}", told.context);
    // One sync, from either repository, carries both works.
    let r = h.sync(&[]);
    assert_eq!(r["push"], "pushed", "{r:#}");
    for id in [&id1, &id2] {
        assert!(has_ref(&remote, &format!("refs/mascc/wip/{id}")), "{id}: {:?}", mascc_refs(&remote));
    }
    assert_eq!(mascc_refs(&remote).iter().filter(|(r, _)| r.starts_with("refs/mascc/hosts/")).count(), 1, "one host, one log: {:?}", mascc_refs(&remote));
    // Nothing was written into either repository: no config, hooks, refs or objects.
    assert!(listing(&r1) == before.0 && listing(&r2) == before.1, "the repositories are untouched");

    // A repository of another remote is refused; one with no remote needs --remote-id (and then the store's).
    let other = sb.base.join("other-remote.git");
    git(&sb.base, &["init", "-q", "--bare", other.s()]);
    let r3 = sb.base.join("host-hs/other.git");
    git(&sb.base, &["clone", "-q", "--bare", other.s(), r3.s()]);
    h.repo = r3.clone();
    let r = h.mascc(&["sync", "--once"]);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("syncs with the remote"), "{}", r.stderr);
    let r4 = sb.base.join("host-hs/from-bundle.git");
    git(&sb.base, &["init", "-q", "--bare", r4.s()]);
    git(&r4, &["fetch", "-q", remote.s(), "main:main"]);
    h.repo = r4.clone();
    let r = h.mascc(&["sync", "--once", "--refs-out", sb.base.join("out").s()]);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("--remote-id"), "{}", r.stderr);
    let id = remote.canonicalize().unwrap().s().trim_end_matches(".git").to_string();
    let r = h.mascc(&["sync", "--once", "--refs-out", sb.base.join("out").s(), "--remote-id", &id]);
    assert_eq!(r.code, 0, "an explicit identity, the store's: {}{}", r.stdout, r.stderr);

    // Another MASCC_MACHINE is an error; `sync rehost` refuses a host whose log was published, unless --force.
    h.repo = r1.clone();
    let r = h.sb.mascc_with(&["sync", "--once"], &r1, None, &[(env::HOME, h.home.s()), (env::MACHINE, "other"), (env::STORE, store.s())]);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("MASCC_MACHINE=other") && r.stderr.contains("sync rehost"), "{}", r.stderr);
    let r = h.mascc(&["sync", "rehost", "--to", "hs2"]);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("--force"), "{}", r.stderr);
}

/// `sync.transport: command`: the host's program runs once per fetch and once per push, with the store's object
/// database and the refspecs; no credential helper. The end of a turn pushes at once.
#[test]
fn the_command_transport_runs_the_host_s_program_and_a_turn_end_pushes_at_once() {
    let (sb, remote, base) = world();
    let ha = Host::new(&sb, &remote, "ha");
    let calls = sb.base.join("calls.txt");
    let script = sb.base.join("transport.sh");
    fs::write(&script, format!("#!/bin/sh\necho \"$1\" >> {}\nverb=$1; dir=$2; shift 2\nexec git --git-dir \"$dir\" \"$verb\" -q {} \"$@\"\n", calls.s(), remote.s())).unwrap();
    std::process::Command::new("chmod").args(["+x", script.s()]).status().unwrap();
    let policy = serde_json::json!({"version": 1, "sync": {"transport": "command", "command": script.s()}});
    fs::write(ha.store().parent().unwrap().join("policy.json"), policy.to_string()).unwrap();
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    alice.start();
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    assert!(!calls.exists(), "nothing pushed mid-turn");
    // The end of the turn pushes, through the host's program.
    alice.stop();
    assert_eq!(fs::read_to_string(&calls).unwrap(), "push\n");
    assert!(has_ref(&remote, "refs/mascc/hosts/ha/log") && has_ref(&remote, &format!("refs/mascc/wip/{ida}")), "{:?}", mascc_refs(&remote));
    // An exchange: one fetch, then a push only when there is news (none here, and the heartbeat is recent).
    let r = ha.sync(&[]);
    assert_eq!(r["push"], "none", "{r:#}");
    assert_eq!(fs::read_to_string(&calls).unwrap(), "push\nfetch\n");
}

/// The host moves the refs (`--refs-in`, `--refs-out`): mascc writes a bundle and `refs.json` ({ref, old, new}) and
/// counts nothing as pushed until the host acknowledges it (`--ack`) or a later `--refs-in` shows it; an export before
/// that is built again from the last acknowledged state. The other host reads the remote's refs from a bundle.
#[test]
fn refs_out_and_refs_in_leave_the_network_to_the_host() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    alice.start();
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    let refs = |dir: &Path| -> Vec<Value> { serde_json::from_str::<Value>(&fs::read_to_string(dir.join("refs.json")).unwrap()).unwrap().as_array().unwrap().clone() };
    let log_of = |rs: &[Value]| rs.iter().find(|r| r["ref"] == "refs/mascc/hosts/ha/log").cloned().unwrap();
    let out1 = sb.base.join("out-1");
    let r = ha.sync(&["--refs-out", out1.s()]);
    assert_eq!(r["push"], "written", "{r:#}");
    assert!(out1.join("push.bundle").is_file());
    let l1 = log_of(&refs(&out1));
    assert!(l1["old"].is_null(), "a create: {l1}");
    // Not acknowledged: the next export starts from the same remote state, with the news since.
    alice.read("README.md");
    let out2 = sb.base.join("out-2");
    ha.sync(&["--refs-out", out2.s()]);
    let l2 = log_of(&refs(&out2));
    assert!(l2["old"].is_null() && l2["new"] != l1["new"], "rebuilt from the last acknowledged state: {l2}");
    // The host pushes out-2 (here: into the remote from the bundle), then acknowledges it.
    for u in refs(&out2) {
        git(&remote, &["fetch", "-q", out2.join("push.bundle").s(), u["ref"].as_str().unwrap()]);
        git(&remote, &["update-ref", u["ref"].as_str().unwrap(), u["new"].as_str().unwrap()]);
    }
    let r = ha.mascc(&["sync", "--once", "--ack", out2.s(), "--json"]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let acked: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(acked["updated"].as_array().map(Vec::len), Some(refs(&out2).len()), "{acked:#}");
    let out3 = sb.base.join("out-3");
    alice.read("src/app.py");
    ha.sync(&["--refs-out", out3.s()]);
    assert_eq!(log_of(&refs(&out3))["old"], l2["new"], "after the acknowledgement, a fast-forward from what the host pushed");

    // The host pushes out-3; ha's next --refs-in shows it: published, and the next export builds on it.
    for u in refs(&out3) {
        git(&remote, &["fetch", "-q", out3.join("push.bundle").s(), u["ref"].as_str().unwrap()]);
        git(&remote, &["update-ref", u["ref"].as_str().unwrap(), u["new"].as_str().unwrap()]);
    }
    let now = sb.base.join("now.bundle");
    git(&remote, &["bundle", "create", "-q", now.s(), "--glob=refs/mascc/*"]);
    alice.read("docs/notes.txt");
    let out4 = sb.base.join("out-4");
    ha.sync(&["--refs-in", now.s(), "--refs-out", out4.s()]);
    assert_eq!(log_of(&refs(&out4))["old"], log_of(&refs(&out3))["new"], "confirmed by --refs-in");

    // hb reads the remote's refs from a bundle the host made, and applies ha's log.
    let inb = sb.base.join("in.bundle");
    git(&remote, &["bundle", "create", "-q", inb.s(), "--glob=refs/mascc/*"]);
    let r = hb.sync(&["--refs-in", inb.s(), "--refs-out", sb.base.join("out-b").s()]);
    assert_eq!(r["applied"][0]["host"], "ha", "{r:#}");
    assert_eq!(r["applied"][0]["last"].as_i64(), Some(l2_to(&log_of(&refs(&out3)), &remote)), "{r:#}");
    // A directory: a bundle and refs.json ({ref, value}).
    let dir = sb.base.join("in-dir");
    fs::create_dir_all(&dir).unwrap();
    fs::copy(&inb, dir.join("remote.bundle")).unwrap();
    let listed: Vec<Value> = mascc_refs(&remote).iter().map(|(r, v)| serde_json::json!({"ref": r, "value": v})).collect();
    fs::write(dir.join("refs.json"), Value::Array(listed).to_string()).unwrap();
    let r = hb.sync(&["--refs-in", dir.s()]);
    assert_eq!(r["push"], "none", "no --refs-out: nothing written: {r:#}");
}

/// The last sequence number of the batch a log commit carries (its subject: `mascc log <host> to <seq> (…)`).
fn l2_to(l: &Value, remote: &Path) -> i64 {
    let s = git(remote, &["log", "-1", "--format=%s", l["new"].as_str().unwrap()]);
    s.split(" to ").nth(1).and_then(|x| x.split_whitespace().next()).and_then(|x| x.parse().ok()).unwrap()
}

/// A second sync of a store while one runs exits at once with 75 (busy).
#[test]
fn a_second_sync_of_one_store_is_busy() {
    let (sb, remote, _) = world();
    let ha = Host::new(&sb, &remote, "ha");
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(ha.store().parent().unwrap().join("sync.lock")).unwrap();
    lock.try_lock().unwrap();
    let r = ha.mascc(&["sync", "--once"]);
    assert_eq!(r.code, 75, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("another sync of this store is running"), "{}", r.stderr);
    drop(lock);
    // A process another test's thread spawned while the lock was open may hold its descriptor (inherited before it
    // was marked close-on-exec) for as long as it runs: the lock is free once that one ends.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut r = ha.mascc(&["sync", "--once"]);
    while r.code == 75 && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(200));
        r = ha.mascc(&["sync", "--once"]);
    }
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
}

/// Without `--once`, `mascc sync` is the daemon: an exchange per `sync.interval`, until it is stopped.
#[test]
fn the_daemon_exchanges_every_interval() {
    let (sb, remote, base) = world();
    let ha = Host::new(&sb, &remote, "ha");
    let policy = serde_json::json!({"version": 1, "sync": {"interval": "100ms", "idle_interval": "300ms"}});
    fs::write(ha.store().parent().unwrap().join("policy.json"), policy.to_string()).unwrap();
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    alice.start();
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    let mut cmd = std::process::Command::new(&sb.bin[0]);
    cmd.args(&sb.bin[1..]).args(["sync"]).current_dir(&ha.repo).env_clear().envs(sb.process_env(&ha.env())).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !has_ref(&remote, &format!("refs/mascc/wip/{ida}")) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let pushed = has_ref(&remote, "refs/mascc/hosts/ha/log");
    // Idle: the heartbeat (an empty batch) every idle interval, never more often than the interval.
    let first = git(&remote, &["rev-parse", "refs/mascc/hosts/ha/log"]);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let later = git(&remote, &["rev-parse", "refs/mascc/hosts/ha/log"]);
    let _ = child.kill();
    let _ = child.wait();
    assert!(pushed, "the daemon pushed: {:?}", mascc_refs(&remote));
    assert_ne!(first, later, "the heartbeat moved the log");
    let n: usize = git(&remote, &["rev-list", "--count", &format!("{first}..{later}")]).parse().unwrap();
    assert!((1..=6).contains(&n), "about one heartbeat per idle interval: {n}");
}

#[test]
fn compact_preserves_export_and_catches_up_offline_and_fresh_hosts() {
    let (sb, remote, base) = world();
    let a = Host::new(&sb, &remote, "ha");
    let b = Host::new(&sb, &remote, "hb");
    let (dir, id) = a.attach("work", &base, "task");
    let agent = a.agent("session", &dir, &id, "task");
    agent.start();
    agent.read("README.md");
    a.sync(&[]);
    b.sync(&[]);
    for file in ["src/app.py", "docs/notes.txt"] {
        agent.read(file);
        a.sync(&[]);
    }
    let log = "refs/mascc/hosts/ha/log";
    let count = || git(&remote, &["rev-list", "--count", log]);
    let export = || {
        let r = a.mascc(&["sync", "export"]);
        assert_eq!(r.code, 0, "{}", r.stderr);
        r.stdout
    };
    let before = export();
    let local = a.mascc(&["sync", "compact", "--json"]);
    assert_eq!(local.code, 0, "{}", local.stderr);
    assert!(serde_json::from_str::<Value>(&local.stdout).unwrap()["packed"].as_i64().unwrap() > 0);
    assert_eq!(count(), "3");
    assert_eq!(export(), before);
    // A remote that forbids replacing history must keep the original chain.
    git(&remote, &["config", "receive.hideRefs", log]);
    let refused = a.mascc(&["sync", "compact", "--remote", "origin"]);
    assert_ne!(refused.code, 0);
    assert_eq!(count(), "3");
    git(&remote, &["config", "--unset", "receive.hideRefs"]);
    for _ in 0..2 {
        let r = a.mascc(&["sync", "compact", "--remote", "origin", "--json"]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        assert_eq!(count(), "1");
    }
    let fresh = Host::new(&sb, &remote, "hc");
    for _ in 0..2 {
        for peer in [&b, &fresh] {
            peer.sync(&[]);
            assert_eq!(peer.sql("SELECT COUNT(*) AS n FROM event_log WHERE host='ha'")[0]["n"], a.last_seq());
        }
        agent.read("README.md");
        a.sync(&[]);
    }
    let again = a.mascc(&["sync", "compact", "--remote", "origin"]);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_eq!(count(), "2", "previous checkpoint plus the new one");
    let late = Host::new(&sb, &remote, "hd");
    late.sync(&[]);
    assert_eq!(late.sql("SELECT COUNT(*) AS n FROM event_log WHERE host='ha'")[0]["n"], a.last_seq());
}
